//! Resolve the memory controller in the process mount namespace. Every
//! sample keeps capacity, usage and reclaimability on the same hierarchy.
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Level {
    pub dir: PathBuf,
    pub unified: bool,
}

impl Level {
    pub fn files(&self) -> (PathBuf, PathBuf) {
        let (used, limit) = if self.unified {
            ("memory.current", "memory.max")
        } else {
            ("memory.usage_in_bytes", "memory.limit_in_bytes")
        };
        (self.dir.join(used), self.dir.join(limit))
    }

    pub fn sample(&self) -> (Option<u64>, Option<u64>) {
        let (usage, limit) = self.files();
        (
            read(&usage),
            read(&limit).filter(|&value| self.unified || value < (i64::MAX as u64 - 65535)),
        )
    }

    /// A controller root may not expose a limit file. Where a limit exists,
    /// do not mistake a malformed value or an unreadable usage for headroom.
    pub fn admission_sample(&self) -> Option<(Option<u64>, Option<u64>)> {
        let (usage, limit) = self.files();
        let ceiling = match std::fs::read_to_string(limit) {
            Ok(value) => value,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some((None, None)),
            Err(_) => return None,
        };
        let used = read(&usage)?;
        let limit = match ceiling.trim() {
            "max" if self.unified => None,
            value => {
                let n = value.parse::<u64>().ok()?;
                (self.unified || n < (i64::MAX as u64 - 65535)).then_some(n)
            }
        };
        Some((Some(used), limit))
    }

    pub fn finite_limit(&self) -> Option<u64> {
        read(&self.files().1)
            .filter(|&value| value != 0 && (self.unified || value < (i64::MAX as u64 - 65535)))
    }
}

fn read(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn decode_path(path: &str) -> PathBuf {
    PathBuf::from(
        path.replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\"),
    )
}

pub(super) fn hierarchy(membership: &str, mounts: &str) -> Vec<Level> {
    let mut levels = Vec::new();
    for unified in [true, false] {
        let Some(path) = membership.lines().find_map(|line| {
            let mut fields = line.splitn(3, ':');
            let id = fields.next()?;
            let controllers = fields.next()?;
            let path = fields.next()?;
            let matches = if unified {
                id == "0" && controllers.is_empty()
            } else {
                controllers.split(',').any(|v| v == "memory")
            };
            matches.then_some(Path::new(path))
        }) else {
            continue;
        };
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            continue;
        }
        let mut matched = false;
        for line in mounts.lines() {
            let Some((mount, fs)) = line.split_once(" - ") else {
                continue;
            };
            let mut fields = fs.split_whitespace();
            let kind = fields.next();
            let _source = fields.next();
            let options = fields.next().unwrap_or("");
            if if unified {
                kind != Some("cgroup2")
            } else {
                kind != Some("cgroup") || !options.split(',').any(|v| v == "memory")
            } {
                continue;
            }
            let mut fields = mount.split_whitespace().skip(3);
            let (Some(root), Some(point)) = (fields.next(), fields.next()) else {
                continue;
            };
            let (root, point) = (decode_path(root), decode_path(point));
            if !point.is_absolute() || !root.is_absolute() {
                continue;
            }
            // cgroup namespaces may already have stripped the mount root.
            let Ok(relative) = path.strip_prefix(&root).or_else(|_| path.strip_prefix("/")) else {
                continue;
            };
            add_levels(&mut levels, &point, relative, unified);
            matched = true;
        }
        if !matched {
            let base = if unified {
                "/sys/fs/cgroup"
            } else {
                "/sys/fs/cgroup/memory"
            };
            if let Ok(relative) = path.strip_prefix("/") {
                add_levels(&mut levels, Path::new(base), relative, unified);
            }
        }
    }
    levels
}

fn add_levels(levels: &mut Vec<Level>, base: &Path, relative: &Path, unified: bool) {
    for dir in base.join(relative).ancestors() {
        if !dir.starts_with(base) {
            break;
        }
        let candidate = Level {
            dir: dir.to_owned(),
            unified,
        };
        if !levels.contains(&candidate) {
            levels.push(candidate);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn current() -> std::sync::Arc<[Level]> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    struct Topology {
        membership: String,
        loaded: Instant,
        levels: Arc<[Level]>,
    }
    static TOPOLOGY: parking_lot::Mutex<Option<Topology>> = parking_lot::Mutex::new(None);
    let Ok(membership) = std::fs::read_to_string("/proc/self/cgroup") else {
        return Arc::from([]);
    };
    if let Some(cache) = TOPOLOGY.lock().as_ref() {
        if membership == cache.membership && cache.loaded.elapsed() < Duration::from_secs(1) {
            return Arc::clone(&cache.levels);
        }
    }
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let levels: Arc<[Level]> = hierarchy(&membership, &mounts).into();
    *TOPOLOGY.lock() = Some(Topology {
        membership,
        loaded: Instant::now(),
        levels: Arc::clone(&levels),
    });
    levels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestor_quota_and_unified_usage_share_one_mount() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("tenant group");
        let leaf = base.join("leaf");
        std::fs::create_dir_all(&leaf).unwrap();
        let mount = format!(
            "1 0 0:1 /account {} rw - cgroup2 cgroup rw",
            base.display().to_string().replace(' ', "\\040")
        );
        std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
        std::fs::write(leaf.join("memory.current"), "30").unwrap();
        std::fs::write(base.join("memory.max"), "200").unwrap();
        std::fs::write(base.join("memory.current"), "180").unwrap();
        let groups = hierarchy("0::/account/leaf", &mount);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].sample(), (Some(30), None));
        assert_eq!(groups[1].sample(), (Some(180), Some(200)));
        assert_eq!(
            groups.iter().filter_map(Level::finite_limit).min(),
            Some(200)
        );
        std::fs::write(leaf.join("memory.max"), "100").unwrap();
        assert_eq!(
            groups.iter().filter_map(Level::finite_limit).min(),
            Some(100)
        );
        assert!(hierarchy("0::/../escape", &mount).is_empty());
    }

    #[test]
    fn v1_mount_root_stops_ancestor_walk() {
        let text = "1 0 0:1 /account /mnt/mem rw - cgroup cgroup rw,memory,cpu";
        let groups = hierarchy("2:cpu,memory:/account/a/b", text);
        assert_eq!(groups.len(), 3);
        assert_eq!(
            groups[0].files().1,
            Path::new("/mnt/mem/a/b/memory.limit_in_bytes")
        );
        assert_eq!(groups[2].dir, Path::new("/mnt/mem"));
    }
}
