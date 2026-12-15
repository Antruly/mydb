//! Transaction-aligned relay extents. The channel's atomic, checksummed
//! metadata is the only selector. Starts are absolute and strictly increasing.
//! The visible relay cursor is relative to the first retained extent.
use super::*;
use std::io::{self, Read};
pub(super) type Layout = Arc<Vec<u64>>;
pub(super) const DEFAULT_BYTES: u64 = 32 << 20;
// At the directory limit grow the active extent until SQL can reclaim.
const MAX_SEGMENTS: usize = 16384;

fn invalid(reason: &str) -> QueryError {
    crate::error::catalog::ER_GET_ERRNO.error(format!("invalid relay segment directory: {reason}"))
}
pub(super) fn validate(starts: &[u64]) -> Result<(), QueryError> {
    if starts.is_empty() || starts.len() > MAX_SEGMENTS || starts.windows(2).any(|p| p[0] >= p[1]) {
        return Err(invalid("empty, oversized or out of order"));
    }
    Ok(())
}
pub(super) fn path(base: &Path, first: u64) -> PathBuf {
    if first == 0 {
        base.to_owned()
    } else {
        base.with_extension(format!("seg-{first:016x}"))
    }
}
pub(super) fn active(starts: &[u64]) -> u64 {
    starts[starts.len() - 1] - starts[0]
}
pub(super) fn size(base: &Path, starts: &[u64]) -> Result<u64, QueryError> {
    validate(starts)?;
    let len = match fs::metadata(path(base, *starts.last().unwrap())) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound && starts == [0] => 0,
        Err(e) => return Err(io_error("stat active relay segment", e)),
    };
    active(starts)
        .checked_add(len)
        .ok_or_else(|| invalid("length overflow"))
}

// If a crash followed publication but preceded unlink, only files whose
// exact channel name and absolute end precede the first live segment are
// retired. Never infer a live layout from a directory listing.
fn remove_retired(base: &Path, first: u64) -> Result<(), QueryError> {
    if first == 0 {
        return Ok(());
    }
    let dir = base.parent().ok_or_else(|| invalid("missing parent"))?;
    let prefix = format!(
        "{}.seg-",
        base.file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid("invalid relay name"))?
    );
    let mut removed = false;
    for entry in fs::read_dir(dir).map_err(|e| io_error("list retired relay segments", e))? {
        let entry = entry.map_err(|e| io_error("read retired relay name", e))?;
        let name = entry.file_name();
        let start = if entry.path() == base {
            0
        } else {
            let Some(hex) = name.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
                continue;
            };
            if hex.len() != 16 {
                continue;
            }
            let Ok(n) = u64::from_str_radix(hex, 16) else {
                continue;
            };
            n
        };
        if start >= first || path(base, start) != entry.path() {
            continue;
        }
        let meta = entry
            .metadata()
            .map_err(|e| io_error("stat retired relay segment", e))?;
        if meta.is_file() && meta.len() <= first - start {
            fs::remove_file(entry.path())
                .map_err(|e| io_error("unlink retired relay segment", e))?;
            removed = true;
        }
    }
    if removed {
        crate::platform::fs::sync_path(dir)
            .map_err(|e| io_error("sync retired relay directory", e))?;
    }
    Ok(())
}

pub(super) fn remove_reset(data: &Path, channel: &str, retired: &[u64]) -> Result<(), QueryError> {
    validate(retired)?;
    let base = relay_log_path(data, channel);
    remove_retired(&base, retired[0])?;
    for &first in retired {
        match fs::remove_file(path(&base, first)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("remove reset relay segment", e)),
        }
    }
    sync_replication_directory(data)
}

pub(super) fn recover(
    base: &Path,
    starts: &[u64],
    applied: u64,
) -> Result<(u64, Option<RelayRecord>), QueryError> {
    let total = size(base, starts)?;
    if applied > total {
        return Err(invalid("applied position exceeds retained history"));
    }
    let mut last = None;
    for (i, start) in starts.iter().enumerate() {
        let from = *start - starts[0];
        let end = starts.get(i + 1).map(|n| n - starts[0]);
        let here = if applied >= from && applied <= end.unwrap_or(total) {
            applied - from
        } else {
            0
        };
        let (bytes, boundary) =
            scan_relay_file(&path(base, *start), here, end.map(|pos| pos - from))?;
        if boundary.is_some() {
            last = boundary;
        }
        if end.is_none() {
            remove_retired(base, starts[0])?;
            return Ok((from + bytes, last));
        }
    }
    Err(invalid("no active file"))
}

// One descriptor at a time, even for a long backlog. SQL is the only
// reclaimer. SHOW readers hold the shared reader lease, never the IO gate.
pub(super) struct Reader {
    base: PathBuf,
    starts: Layout,
    index: usize,
    offset: u64,
    end: u64,
    file: Option<File>,
}
impl Reader {
    pub(super) fn new(
        base: &Path,
        starts: Layout,
        offset: u64,
        end: u64,
    ) -> Result<Self, QueryError> {
        validate(&starts)?;
        if offset > end {
            return Err(invalid("cursor beyond end"));
        }
        let index = starts.partition_point(|s| *s - starts[0] <= offset) - 1;
        Ok(Self {
            base: base.to_owned(),
            starts,
            index,
            offset,
            end,
            file: None,
        })
    }
}
impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.offset == self.end {
            return Ok(0);
        }
        let from = self.starts[self.index] - self.starts[0];
        let next = self.starts.get(self.index + 1).map(|n| n - self.starts[0]);
        let to = next.unwrap_or(self.end).min(self.end);
        if self.file.is_none() {
            let mut f = File::open(path(&self.base, self.starts[self.index]))?;
            if let Some(next) = next {
                if f.metadata()?.len() != next - from {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "sealed relay segment length changed",
                    ));
                }
            }
            f.seek(SeekFrom::Start(self.offset - from))?;
            self.file = Some(f);
        }
        let limit = (to - self.offset).min(out.len() as u64) as usize;
        let n = self.file.as_mut().unwrap().read(&mut out[..limit])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated relay segment",
            ));
        }
        self.offset += n as u64;
        if self.offset == to {
            self.file = None;
            self.index += 1;
        }
        Ok(n)
    }
}

impl ChannelRunner {
    // Called with the writer latch at a sync'd transaction boundary. Until
    // the channel selector is durable the next file may only be empty.
    pub(super) fn seal_relay(
        &self,
        slot: &mut Option<relay_frame::Writer>,
        end: u64,
    ) -> Result<(), QueryError> {
        let status = self.status_snapshot();
        let starts = status.relay_starts;
        if starts.len() >= MAX_SEGMENTS {
            return Ok(());
        }
        let next = starts[0]
            .checked_add(end)
            .ok_or_else(|| invalid("offset exhausted"))?;
        if next <= *starts.last().unwrap() {
            return Err(invalid("invalid rotation boundary"));
        }
        let base = relay_log_path(&self.data_dir, &status.channel);
        let name = path(&base, next);
        let file = match OpenOptions::new().create_new(true).append(true).open(&name) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let m = fs::symlink_metadata(&name)
                    .map_err(|e| io_error("stat pending relay segment", e))?;
                if !m.is_file() || m.len() != 0 {
                    return Err(invalid("unregistered non-empty segment"));
                }
                OpenOptions::new()
                    .append(true)
                    .open(&name)
                    .map_err(|e| io_error("open pending relay segment", e))?
            }
            Err(e) => return Err(io_error("create relay segment", e)),
        };
        file.sync_all()
            .map_err(|e| io_error("sync new relay segment", e))?;
        sync_replication_directory(&self.data_dir)?;
        let mut layout = starts.as_ref().clone();
        layout.push(next);
        self.runtime
            .status
            .lock()
            .map_err(|_| relay_lock_error())?
            .relay_starts = Arc::new(layout);
        *slot = Some((
            io::BufWriter::with_capacity(64 * 1024, file),
            relay_frame::Context::default(),
        ));
        if let Err(err) = self.persist_runtime_force() {
            self.runtime.stop.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn reclaim_applied_relay(&self, minimum: u64) -> Result<(), QueryError> {
        if self.status_snapshot().relay_log_pos < minimum {
            return Ok(());
        }
        let Some(_exclusive) = self.runtime.relay_readers.try_write() else {
            return Ok(());
        };
        let mut slot = self
            .runtime
            .relay_writer
            .lock()
            .map_err(|_| relay_lock_error())?;
        let status = self.status_snapshot();
        let consumed = status.relay_log_pos;
        let durable = self
            .runtime
            .relay_gate
            .lock()
            .map_err(|_| relay_lock_error())?
            .durable_offset;
        if consumed > durable {
            return Err(invalid("applied beyond sync"));
        }
        let base = relay_log_path(&self.data_dir, &status.channel);
        // A stopped receiver can leave an entirely consumed active file.
        if consumed == durable
            && consumed > active(&status.relay_starts)
            && slot.as_ref().is_some_and(|(w, _)| w.buffer().is_empty())
            && size(&base, &status.relay_starts)? == consumed
        {
            self.seal_relay(&mut slot, consumed)?;
        }
        let starts = self.status_snapshot().relay_starts;
        let count = starts.partition_point(|s| *s - starts[0] <= consumed) - 1;
        if count == 0 {
            return Ok(());
        }
        let reclaimed = starts[count] - starts[0];
        {
            let mut status = self.runtime.status.lock().map_err(|_| relay_lock_error())?;
            status.relay_log_pos -= reclaimed;
            status.relay_starts = Arc::new(starts[count..].to_vec());
        }
        {
            let mut gate = self
                .runtime
                .relay_gate
                .lock()
                .map_err(|_| relay_lock_error())?;
            gate.durable_offset -= reclaimed;
            gate.io_generation = gate.io_generation.wrapping_add(1);
        }
        let mut sync = self
            .runtime
            .relay_sync
            .lock()
            .map_err(|_| relay_lock_error())?;
        sync.latest_boundary_offset = sync.latest_boundary_offset.saturating_sub(reclaimed);
        drop(sync);
        // Commit layout and cursor together BEFORE deleting any old inode.
        self.persist_runtime_force()?;
        drop(slot);
        for first in &starts[..count] {
            fs::remove_file(path(&base, *first))
                .map_err(|e| io_error("unlink consumed relay segment", e))?;
        }
        sync_replication_directory(&self.data_dir)
    }
}
