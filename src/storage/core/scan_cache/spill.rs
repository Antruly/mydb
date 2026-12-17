//! Process-local backing for optional heap projections. Nothing is reopened
//! after restart: row boundaries, checksums and ownership live in memory.
use super::*;
use crate::engine::executor::mem_budget::ControlledMemoryCategory;
use crate::engine::executor::select::grace::SpillTmpDir;

#[derive(Default)]
pub(super) struct SpillCache {
    root: Option<PathBuf>,
    files: [parking_lot::Mutex<Option<Arc<CacheFile>>>; SHARDS],
    used: Arc<AtomicU64>,
}

impl SpillCache {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: Some(root.to_owned()),
            ..Self::default()
        }
    }

    pub(super) fn store(&self, hash: u64, bytes: &[u8], limit: u64) -> Option<SpilledRows> {
        let root = self.root.as_ref()?;
        // Leave most temporary capacity available to required query spills.
        let configured = crate::engine::executor::spill_quota::global_limit_bytes();
        let limit = if configured == 0 {
            limit
        } else {
            limit.min(configured / 8)
        };
        if self
            .used
            .load(Ordering::Acquire)
            .saturating_add(bytes.len() as u64)
            > limit
        {
            self.reap();
        }
        if self
            .used
            .load(Ordering::Acquire)
            .saturating_add(bytes.len() as u64)
            > limit
        {
            return None;
        }
        let mut slot = self.files[hash as usize % SHARDS].lock();
        let file = match slot.as_ref() {
            Some(file) => file.clone(),
            None => {
                // The marker's short-lived I/O buffer is covered too. Shared
                // caches must not pin the creating statement's memory owner.
                let _scratch = ControlledMemoryCharge::try_new_optional(
                    ControlledMemoryCategory::StorageScratch,
                    64 * 1024,
                )?;
                let charge = ControlledMemoryCharge::try_buffer_page(1024, false)?;
                let tmp = SpillTmpDir::create_shared_cache(root).ok()?;
                let path = tmp.path().join("rows");
                let handle = OpenOptions::new()
                    .create_new(true)
                    .read(true)
                    .write(true)
                    .open(&path)
                    .ok()?;
                // The descriptor is the only reader. Unlinking now also
                // frees backing on process exit when shutdown retains a
                // background pool owner. Platforms that refuse deletion of
                // open files use the ordinary marked-directory cleanup.
                let _ = fs::remove_file(path);
                let handle = tmp.charger().lease_file(handle).ok()?;
                let file = Arc::new(CacheFile {
                    file: handle,
                    length: parking_lot::Mutex::new(0),
                    used: self.used.clone(),
                    _charge: charge,
                    tmp,
                });
                *slot = Some(file.clone());
                file
            }
        };
        drop(slot);
        let length = bytes.len() as u64;
        let mut end = file.length.lock();
        let offset = *end;
        let next = offset.checked_add(length)?;
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(length).filter(|&n| n <= limit)
            })
            .ok()?;
        let reservation = match file.tmp.charger().reserve_write(length, length) {
            Ok(reservation) => reservation,
            Err(_) => {
                self.used.fetch_sub(length, Ordering::AcqRel);
                return None;
            }
        };
        // A failed write still owns its reserved extent until this file is
        // removed. No later record may overlap a partially written extent.
        *end = next;
        let written = write_all_at(&file.file, bytes, offset).is_ok();
        if written {
            crate::engine::executor::spill_hint::hint_writeback(&file.file, offset, length);
            crate::engine::executor::spill_hint::record_written(length);
        }
        drop(reservation);
        drop(end);
        written.then_some(SpilledRows {
            file,
            offset,
            length: bytes.len(),
        })
    }

    /// Retain one owner independently of cache blocks: invalidation runs
    /// under a frame write latch and must never unlink temporary files.
    /// Reap only from scan fill or explicit cache reclamation, outside latches.
    pub(super) fn reap(&self) {
        for slot in &self.files {
            let old = {
                let mut slot = slot.lock();
                if slot
                    .as_ref()
                    .is_some_and(|file| Arc::strong_count(file) == 1)
                {
                    slot.take()
                } else {
                    None
                }
            };
            drop(old);
        }
    }
}

struct CacheFile {
    // Close the descriptor before retiring the directory (also on Windows).
    file: crate::engine::executor::spill_quota::LeasedSpillFile,
    length: parking_lot::Mutex<u64>,
    used: Arc<AtomicU64>,
    _charge: ControlledMemoryCharge,
    tmp: SpillTmpDir,
}

impl Drop for CacheFile {
    fn drop(&mut self) {
        self.used
            .fetch_sub(*self.length.get_mut(), Ordering::AcqRel);
    }
}

pub(super) struct SpilledRows {
    file: Arc<CacheFile>,
    offset: u64,
    length: usize,
}

impl SpilledRows {
    #[cfg(test)]
    pub(super) fn damage(&self, relative: usize) {
        let mut byte = [0];
        read_exact_at_counted(&self.file.file, &mut byte, self.offset + relative as u64).unwrap();
        byte[0] ^= 0xff;
        write_all_at(&self.file.file, &byte, self.offset + relative as u64).unwrap();
    }
    fn checked_extent(&self, range: &std::ops::Range<usize>) -> Option<u64> {
        if range.end > self.length || range.start > range.end {
            return None;
        }
        self.offset.checked_add(range.start as u64)
    }

    pub(super) fn prefetch(&self, range: std::ops::Range<usize>) -> bool {
        if range.is_empty() {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let Some(offset) = self
                .checked_extent(&range)
                .and_then(|v| i64::try_from(v).ok())
            else {
                return false;
            };
            // SAFETY: the Arc owns the live descriptor. This bounded hint
            // supplies no user pointers and does not replace the checked read.
            unsafe {
                libc::posix_fadvise(
                    self.file.file.as_raw_fd(),
                    offset,
                    range.len() as i64,
                    libc::POSIX_FADV_WILLNEED,
                ) == 0
            }
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub(super) fn read<'a>(
        &self,
        range: std::ops::Range<usize>,
        scratch: &'a mut ProjectionScratch,
    ) -> Option<&'a [u8]> {
        let offset = self.checked_extent(&range)?;
        if !scratch.prepare(range.len()) {
            return None;
        }
        let bytes = &mut scratch.bytes[..range.len()];
        read_exact_at_counted(&self.file.file, bytes, offset).ok()?;
        crate::engine::executor::spill_hint::record_read(bytes.len() as u64);
        Some(bytes)
    }
}

/// Reused by one scan worker. Allocation refusal simply selects the heap.
#[derive(Default)]
pub(in crate::storage::core) struct ProjectionScratch {
    bytes: Vec<u8>,
    charge: Option<ControlledMemoryCharge>,
}

impl ProjectionScratch {
    fn prepare(&mut self, length: usize) -> bool {
        if length > PAGES * PAGE_SIZE / 2 {
            return false;
        }
        if self.bytes.len() >= length {
            return true;
        }
        self.bytes = Vec::new();
        self.charge = None;
        let Some(charge) = ControlledMemoryCharge::try_new_optional(
            ControlledMemoryCategory::StorageScratch,
            length,
        ) else {
            return false;
        };
        if self.bytes.try_reserve_exact(length).is_err() {
            return false;
        }
        self.bytes.resize(length, 0);
        self.charge = Some(charge);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};

    #[test]
    fn backing_respects_capacity_ownership_ranges_and_last_reader_cleanup() {
        let root = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let cache = SpillCache::new(root.path());
        let owner = Arc::new(MemBudget::new(1024 * 1024));
        let weak = Arc::downgrade(&owner);
        let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        let data = with_query_budget(owner.clone(), || cache.store(7, &bytes, 1500)).unwrap();
        assert_eq!(data.file.tmp.charger().owner_query_id(), None);
        assert_eq!(owner.spill_bytes(), 0);
        drop(owner);
        assert!(weak.upgrade().is_none());
        let path = data.file.tmp.path().to_owned();
        assert_eq!(cache.used.load(Ordering::Acquire), 1000);
        assert!(cache.store(7, &bytes, 1500).is_none());
        assert_eq!(cache.used.load(Ordering::Acquire), 1000);
        let mut scratch = ProjectionScratch::default();
        assert_eq!(data.read(31..777, &mut scratch).unwrap(), &bytes[31..777]);
        assert!(data.read(0..1001, &mut scratch).is_none());
        assert!(data
            .read(
                std::ops::Range {
                    start: 900,
                    end: 800
                },
                &mut scratch
            )
            .is_none());
        drop(cache);
        assert!(
            path.exists(),
            "an active reader retains its temporary backing"
        );
        assert_eq!(data.read(0..1000, &mut scratch).unwrap(), bytes);
        drop(data);
        assert!(!path.exists());
    }

    #[test]
    fn backing_detects_truncated_reads_and_preserves_corrupt_bytes_for_validation() {
        let root = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let cache = SpillCache::new(root.path());
        let bytes: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
        let data = cache.store(1, &bytes, 1024).unwrap();
        let path = data.file.tmp.path().join("rows");
        write_all_at(&data.file.file, &[0xff], data.offset + 41).unwrap();
        let mut scratch = ProjectionScratch::default();
        let damaged = data.read(0..512, &mut scratch).unwrap();
        assert_ne!(crc32fast::hash(damaged), crc32fast::hash(&bytes));
        // EOF is an optional miss too; no uninitialized or partial bytes
        // reach a decoder. Drop still closes and removes the backing file.
        data.file.file.set_len(20).unwrap();
        assert!(data.read(0..512, &mut scratch).is_none());
        drop(data);
        cache.reap();
        assert!(!path.exists());
    }
}
