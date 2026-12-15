//! A single-use handoff under the server's exclusive data-directory lease.
//! Never cache recovery across opens of independent database instances.
use super::*;

#[derive(Debug, PartialEq, Eq)]
struct FileGeneration {
    metadata: [u64; 7],
    digest: Option<[u8; 32]>,
}

#[derive(Debug, PartialEq, Eq)]
struct Generation(BTreeMap<std::ffi::OsString, FileGeneration>);

#[cfg(unix)]
fn generation(dir: &Path) -> Option<Generation> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let stamp = |m: fs::Metadata| {
        [
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime() as u64,
            m.mtime_nsec() as u64,
            m.ctime() as u64,
            m.ctime_nsec() as u64,
        ]
    };
    let mut entries = BTreeMap::new();
    entries.insert(
        ".".into(),
        FileGeneration {
            metadata: stamp(fs::metadata(dir).ok()?),
            digest: None,
        },
    );
    let mut buffer = [0u8; 16 * 1024];
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let m = entry.metadata().ok()?;
        if !m.is_file() {
            return None;
        }
        // Linux timestamps can share a coarse clock tick across same-size
        // writes. Bind the recovery handoff to contents as well as metadata;
        // otherwise a stale proof can bypass the normal corruption checks.
        let metadata = stamp(m);
        let mut file = fs::File::open(entry.path()).ok()?;
        let mut digest = Sha256::new();
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
        if stamp(file.metadata().ok()?) != metadata {
            return None;
        }
        entries.insert(
            entry.file_name(),
            FileGeneration {
                metadata,
                digest: Some(digest.finalize().into()),
            },
        );
    }
    Some(Generation(entries))
}

#[cfg(not(unix))]
fn generation(_: &Path) -> Option<Generation> {
    None
}

struct Verified {
    manager: BinlogSourceManager,
    logs: Generation,
    wal: Option<Generation>,
}
impl Verified {
    fn new(manager: BinlogSourceManager, data: &Path) -> Option<Self> {
        let logs = generation(&manager.dir)?;
        let wal = generation(&crate::storage::naming::system_wal_dir(data));
        Some(Self { manager, logs, wal })
    }
    fn consume(
        self,
        data: &Path,
        config: &BinlogConfig,
    ) -> Result<Option<BinlogSourceManager>, QueryError> {
        if self.manager.dir != data.join("binlog")
            || &self.manager.config != config
            || generation(&self.manager.dir).as_ref() != Some(&self.logs)
        {
            return Ok(None);
        }
        // Checkpoint can retire WAL after the validated manifest has been
        // synchronized. A changed generation with any surviving references
        // takes the full recovery path; never infer a cutoff from file sizes.
        if (self.wal.is_none()
            || self.wal != generation(&crate::storage::naming::system_wal_dir(data)))
            && !committed_binlog_refs_from_wal(data)?.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(self.manager))
    }
}

thread_local! {
    static SLOT: RefCell<Option<Option<Box<Verified>>>> = const { RefCell::new(None) };
}

/// Only the synchronous storage-open to binlog-init interval on this thread
/// can opt into reuse. Drop clears the proof on early error and unwinding.
#[must_use]
pub struct StartupScope(std::marker::PhantomData<std::rc::Rc<()>>);
pub fn begin_server_open() -> StartupScope {
    SLOT.with(|s| {
        assert!(s.borrow().is_none());
        s.replace(Some(None));
    });
    StartupScope(std::marker::PhantomData)
}
impl Drop for StartupScope {
    fn drop(&mut self) {
        SLOT.with(|s| s.take());
    }
}

pub(super) fn recover(data: &Path, config: BinlogConfig) -> Result<(), QueryError> {
    let start = Instant::now();
    let manager = BinlogSourceManager::open(data.to_path_buf(), config)?;
    SLOT.with(|s| {
        if let Some(slot) = s.borrow_mut().as_mut() {
            *slot = Verified::new(manager, data).map(Box::new);
        }
    });
    crate::util::logging::log_startup_debug(format_args!(
        "binlog: pre_checkpoint_us={}",
        start.elapsed().as_micros()
    ));
    Ok(())
}

pub(super) fn open(data: PathBuf, config: BinlogConfig) -> Result<BinlogSourceManager, QueryError> {
    let token = SLOT.with(|s| s.borrow_mut().as_mut().and_then(Option::take));
    if let Some(token) = token {
        if let Some(manager) = token.consume(&data, &config)? {
            crate::util::logging::log_startup_debug("binlog: reused validated startup history");
            return Ok(manager);
        }
    }
    BinlogSourceManager::open(data, config)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn binlog_startup_reuse_is_scoped_and_detects_same_size_replacement() {
        let d = tempfile::tempdir().unwrap();
        let config = super::super::tests::test_config(d.path());
        let scope = begin_server_open();
        recover(d.path(), config.clone()).unwrap();
        let proof = SLOT.with(|s| s.borrow_mut().as_mut().unwrap().take().unwrap());
        assert!(proof.consume(d.path(), &config).unwrap().is_some());
        recover(d.path(), config.clone()).unwrap();
        let path = d.path().join("binlog/manifest.json");
        let mut data = fs::read(&path).unwrap();
        data[0] = b'!';
        fs::write(&path, data).unwrap();
        assert!(open(d.path().into(), config).is_err());
        drop(scope);
        assert!(SLOT.with(|s| s.borrow().is_none()));
    }
}
