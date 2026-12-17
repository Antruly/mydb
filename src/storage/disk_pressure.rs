//! Persistent recovery space and live write admission for a data volume.

use crate::error::catalog::{ER_DISK_FULL_NOWAIT, ER_WRONG_VALUE};
use crate::platform::file::OpenOptions;
use crate::types::QueryError;
use parking_lot::{Mutex, MutexGuard};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

const MIB: u64 = 1024 * 1024;
const RECOVERY_RESERVE_SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
const DEFAULT_RECOVERY_RESERVE_BYTES: u64 = if RECOVERY_RESERVE_SUPPORTED {
    1024 * MIB
} else {
    0
};
const SAMPLE_MS: u64 = 10;
const RESERVE_FILE: &str = "system/disk-recovery.reserve";

#[derive(Clone, Copy, Debug)]
enum VolumeSpace {
    LowInodes,
    Available { bytes: u64, unit: u64 },
}

impl VolumeSpace {
    #[cfg(unix)]
    fn from_counts(files: u64, free_inodes: u64, free_blocks: u64, unit: u64) -> Self {
        if files != 0 && free_inodes < 32 {
            return Self::LowInodes;
        }
        let unit = unit.max(1);
        Self::Available {
            bytes: free_blocks.saturating_mul(unit),
            unit,
        }
    }

    fn online_bytes(self) -> Option<u64> {
        match self {
            // Releasing a single anonymous file cannot guarantee enough
            // inodes for WAL rotation and metadata staging.
            Self::LowInodes => None,
            Self::Available { bytes, .. } => Some(bytes),
        }
    }
}

#[derive(Debug)]
pub(crate) struct DiskPressure {
    root: PathBuf,
    reserve: u64,
    low: u64,
    resume: u64,
    wal_segment: u64,
    started: AtomicBool,
    armed: AtomicBool,
    limited: AtomicBool,
    available: AtomicU64,
    sampled_until: AtomicU64,
    clock: Instant,
    #[cfg(test)]
    test_space: Option<VolumeSpace>,
    // Only the sampler may change the allocation. Cleanup takes its own
    // lease first, so sampling must never block on the cleanup mutex.
    sampler: Mutex<Option<fs::File>>,
    cleanup: Mutex<()>,
}

pub(crate) struct CleanupLease<'a> {
    _guard: MutexGuard<'a, ()>,
    binlog: Option<crate::binlog::LowSpaceDdlBinlog>,
}

impl CleanupLease<'_> {
    pub(crate) fn require_binlog_durability(&self) {
        if let Some(binlog) = &self.binlog {
            binlog.require_durability();
        }
    }
}

impl DiskPressure {
    pub(crate) fn open(root: &Path, wal_segment: u64) -> Result<Option<Self>, QueryError> {
        Self::open_with_sample(root, wal_segment, volume_space(root))
    }

    fn open_with_sample(
        root: &Path,
        wal_segment: u64,
        sample: Option<VolumeSpace>,
    ) -> Result<Option<Self>, QueryError> {
        let reserve_file = root.join(RESERVE_FILE);
        let reserve = config_bytes("WB_DISK_RECOVERY_RESERVE_BYTES")?
            .unwrap_or(DEFAULT_RECOVERY_RESERVE_BYTES);
        if reserve == 0 {
            // Changing the startup configuration must not strand reserved
            // blocks. This path is reached with the data directory locked.
            remove_reserve(&reserve_file)?;
            return Ok(None);
        }
        if !RECOVERY_RESERVE_SUPPORTED {
            return Err(ER_WRONG_VALUE.error("disk recovery reserves require Linux or macOS"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let actual_device = |path: &Path| {
                fs::metadata(path).map(|meta| meta.dev()).map_err(|err| {
                    crate::util::io_error::map_io_error("disk protection volume", err)
                })
            };
            let device = actual_device(root)?;
            for directory in [
                "system",
                "system/wal",
                "system/undo",
                "objects",
                "system/catalog",
            ] {
                let path = root.join(directory);
                if path.exists() && actual_device(&path)? != device {
                    return Err(ER_WRONG_VALUE.error(
                        "disk recovery reserves require data and WAL files on the same filesystem",
                    ));
                }
            }
        }
        let low = config_bytes("WB_DISK_WRITE_MIN_FREE_BYTES")?
            .unwrap_or_else(|| wal_segment.saturating_mul(2).saturating_add(32 * MIB));
        if low < wal_segment.saturating_add(32 * MIB) {
            return Err(ER_WRONG_VALUE
                .error("disk_write_min_free_bytes must cover one WAL segment plus 32 MiB"));
        }
        let resume = low.saturating_add((low / 8).max(4 * MIB));
        // A known inode shortage must release the startup reserve just like
        // a block shortage. An unsuccessful statvfs must leave it intact.
        let sampled_free = sample.map(|space| match space {
            VolumeSpace::LowInodes => 0,
            VolumeSpace::Available { bytes, .. } => bytes,
        });
        let free = sampled_free.unwrap_or(0);
        let mut armed = reserve_is_allocated(&reserve_file, reserve)?;
        // Only startup, under the directory lock, may spend the recovery
        // reserve. A second crash simply leaves the physical reserve absent.
        if !armed || sampled_free.is_some_and(|free| free < reserve || free < low) {
            remove_reserve(&reserve_file)?;
            armed = false;
        }
        Ok(Some(Self {
            root: root.to_owned(),
            reserve,
            low,
            resume,
            wal_segment,
            started: AtomicBool::new(false),
            armed: AtomicBool::new(armed),
            limited: AtomicBool::new(true),
            available: AtomicU64::new(free),
            sampled_until: AtomicU64::new(0),
            clock: Instant::now(),
            #[cfg(test)]
            test_space: None,
            sampler: Mutex::new(None),
            cleanup: Mutex::new(()),
        }))
    }

    pub(crate) fn start(&self) {
        self.started.store(true, Ordering::Release);
        if self.refresh(0, None) {
            self.log_write_pause();
        }
    }

    pub(crate) fn available(&self) -> u64 {
        self.available.load(Ordering::Relaxed)
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn cleanup_capacity(&self) -> u64 {
        // The purge decision and asynchronous file retirement each need
        // room for WAL rotation, even if the first consumes a full segment.
        self.wal_segment.saturating_mul(2).saturating_add(32 * MIB)
    }

    pub(crate) fn cleanup_reserved_bytes(&self) -> u64 {
        if self.sampler.lock().is_some() {
            self.cleanup_capacity()
        } else {
            0
        }
    }

    pub(crate) fn limited(&self, dirty_bytes: u64) -> bool {
        self.started.load(Ordering::Acquire)
            && (self.refresh(dirty_bytes, None) || self.cleanup.is_locked())
    }

    #[cfg(unix)]
    pub(crate) fn spill_floor(&self, path: &Path, dirty_bytes: u64) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let data_dev = fs::metadata(&self.root).map(|metadata| metadata.dev());
        let spill_dev = fs::metadata(path).map(|metadata| metadata.dev());
        if matches!((data_dev, spill_dev), (Ok(a), Ok(b)) if a != b) {
            0
        } else {
            self.low.saturating_add(dirty_bytes)
        }
    }

    pub(crate) fn check_write(&self, dirty_bytes: u64) -> Result<(), QueryError> {
        if self.limited(dirty_bytes) {
            return Err(limited_error(format!(
                "ordinary writes are paused ({} bytes available, minimum {} bytes plus pending data pages)",
                self.available(), self.low,
            )));
        }
        Ok(())
    }

    pub(crate) fn allows_wal_preallocation(&self, dirty_bytes: u64) -> bool {
        !self.limited(dirty_bytes)
            && self.available()
                >= self
                    .low
                    .saturating_add(dirty_bytes)
                    .saturating_add(self.wal_segment)
    }

    pub(crate) fn cleanup(
        &self,
        dirty_bytes: u64,
        manifest_bytes: u64,
        files: usize,
        binlogged_ddl: bool,
    ) -> Result<Option<CleanupLease<'_>>, QueryError> {
        if !self.started.load(Ordering::Acquire) {
            return Ok(None);
        }
        let guard = self
            .cleanup
            .try_lock()
            .ok_or_else(|| limited_error("another cleanup is running"))?;
        let binlog = if binlogged_ddl {
            crate::binlog::budget_low_space_ddl()?
        } else {
            None
        };
        // Cover segment rotation and the catalog/undo/redo and directory
        // effects of a bounded object retirement, plus pending data pages.
        // Inodes are checked by the volume probe even for small objects.
        let mut required = self
            .wal_segment
            .saturating_add(24 * MIB)
            .saturating_add(manifest_bytes.saturating_mul(16))
            .saturating_add((files as u64).saturating_mul(64 * 1024))
            .saturating_add(dirty_bytes);
        if let Some(binlog) = &binlog {
            let VolumeSpace::Available {
                bytes: available,
                unit,
            } = volume_space(&binlog.directory)
                .ok_or_else(|| limited_error("cannot determine available binary log space"))?
            else {
                return Err(limited_error(
                    "insufficient free inodes on the binary log volume",
                ));
            };
            let needed = binlog.required_bytes(unit);
            if same_volume(&self.root, &binlog.directory)? {
                required = required.saturating_add(needed);
            } else if available < needed {
                return Err(limited_error(format!(
                    "cleanup needs {needed} bytes on the binary log volume ({available} available)",
                )));
            }
        }
        self.refresh(dirty_bytes, Some(required));
        if self.available() < required {
            let scope = if binlog.is_some() {
                " including binary log space"
            } else {
                ""
            };
            return Err(limited_error(format!(
                "cleanup needs at least {required} bytes of headroom{scope} ({} available)",
                self.available()
            )));
        }
        Ok(Some(CleanupLease {
            _guard: guard,
            binlog,
        }))
    }

    fn refresh(&self, dirty_bytes: u64, cleanup_required: Option<u64>) -> bool {
        let force = cleanup_required.is_some();
        let now = self.clock.elapsed().as_millis() as u64;
        let free = self.available();
        // Account for unmaterialized dirty pages even between samples.
        if free < self.low.saturating_add(dirty_bytes) {
            self.limited.store(true, Ordering::Release);
        }
        if !force && now < self.sampled_until.load(Ordering::Acquire) {
            return self.limited.load(Ordering::Acquire);
        }
        let mut reserve = self.sampler.lock();
        if !force && now < self.sampled_until.load(Ordering::Acquire) {
            return self.limited.load(Ordering::Acquire);
        }
        let sample = volume_space(&self.root);
        #[cfg(test)]
        let sample = self.test_space.or(sample);
        let sampled = sample.and_then(VolumeSpace::online_bytes);
        let mut free = sampled.unwrap_or(0);
        if let Some(required) = cleanup_required {
            // Do not spend the reserve for a failed probe, an oversized
            // request or cleanup that can already proceed. Closing the
            // anonymous file need not return every block immediately.
            if sampled.is_some()
                && reserve.is_some()
                && free < required
                && required <= free.saturating_add(self.cleanup_capacity())
            {
                drop(reserve.take());
                free = volume_available(&self.root).unwrap_or(0);
            }
        }
        if self.is_armed()
            && !reserve_is_allocated(&self.root.join(RESERVE_FILE), self.reserve).unwrap_or(false)
        {
            self.armed.store(false, Ordering::Release);
        }
        let resume = self.resume.saturating_add(dirty_bytes);
        if !force && (!self.is_armed() || reserve.is_none()) {
            let mut needed = resume;
            if !self.is_armed() {
                needed = needed.saturating_add(self.reserve);
            }
            if reserve.is_none() {
                needed = needed.saturating_add(self.cleanup_capacity());
            }
            if free >= needed {
                if let Some(_cleanup) = self.cleanup.try_lock() {
                    if !self.is_armed() {
                        self.rearm();
                    }
                    if self.is_armed() && reserve.is_none() {
                        match self.create_cleanup_reserve() {
                            Ok(file) => *reserve = Some(file),
                            Err(err) => crate::util::logging::log_message(format_args!(
                                "disk cleanup reserve: {err}"
                            )),
                        }
                    }
                    free = volume_available(&self.root).unwrap_or(0);
                }
            }
        }
        self.available.store(free, Ordering::Relaxed);
        let threshold = if self.limited.load(Ordering::Acquire) {
            resume
        } else {
            self.low.saturating_add(dirty_bytes)
        };
        let limited = !self.is_armed() || reserve.is_none() || free < threshold;
        let prior = self.limited.swap(limited, Ordering::Release);
        if prior != limited && limited {
            self.log_write_pause();
        }
        self.sampled_until
            .store(now.saturating_add(SAMPLE_MS), Ordering::Release);
        limited
    }

    fn create_cleanup_reserve(&self) -> io::Result<fs::File> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // No persistent name or recovery dependency. Process exit also
            // returns these blocks before startup performs WAL recovery.
            let file = tempfile::tempfile_in(self.root.join("system"))?;
            let bytes = self.cleanup_capacity();
            crate::wal::allocate_physical_range(&file, bytes)?;
            if file.metadata()?.blocks().saturating_mul(512) < bytes {
                return Err(io::Error::other(
                    "cleanup reserve was not physically allocated",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        Err(io::ErrorKind::Unsupported.into())
    }

    fn log_write_pause(&self) {
        crate::util::logging::log_message(format_args!(
            "disk protection: ordinary writes paused; {} bytes available",
            self.available(),
        ));
    }

    fn rearm(&self) {
        let path = self.root.join(RESERVE_FILE);
        let result = create_reserve(&path, self.reserve);
        match result {
            Ok(()) => {
                self.armed.store(true, Ordering::Release);
            }
            Err(err) => {
                crate::util::logging::log_message(format_args!("disk recovery reserve: {err}"));
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn full_volume_allows_one_cleanup_but_keeps_ordinary_writes_paused() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (2 * MIB).to_string());
        let mut pressure = DiskPressure::open(dir.path(), MIB).unwrap().unwrap();
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
        pressure.start();
        assert!(pressure.check_write(0).is_ok());
        let capacity = pressure.cleanup_reserved_bytes();
        assert_eq!(capacity, 34 * MIB);
        pressure.test_space = Some(VolumeSpace::from_counts(100, 32, 30 * MIB / 4096, 4096));
        drop(pressure.cleanup(0, 1024, 2, false).unwrap().unwrap());
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
        pressure.test_space = Some(VolumeSpace::from_counts(100, 31, 0, 4096));
        assert!(pressure.cleanup(0, 1024, 2, false).is_err());
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
        assert!(pressure.check_write(0).is_err());
        // Simulate another process taking all free blocks. The initial
        // sample for each cleanup is empty, subsequent probes see real space.
        pressure.test_space = Some(VolumeSpace::from_counts(100, 32, 0, 4096));
        assert!(pressure.cleanup(0, u64::MAX, 1, false).is_err());
        assert!(pressure.cleanup(12 * MIB, 1024, 2, false).is_err());
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
        let lease = pressure.cleanup(0, 1024, 2, false).unwrap().unwrap();
        assert!(pressure.cleanup(0, 1024, 2, false).is_err());
        assert!(pressure.check_write(0).is_err());
        assert!(reserve_is_allocated(&dir.path().join(RESERVE_FILE), 2 * MIB).unwrap());
        drop(lease);
        assert_eq!(pressure.cleanup_reserved_bytes(), 0);
        assert!(pressure.check_write(0).is_err());
        assert!(pressure.cleanup(0, 1024, 2, false).is_err());
        pressure.test_space = None;
        pressure.sampled_until.store(0, Ordering::Release);
        pressure.check_write(0).unwrap();
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
    }

    #[test]
    fn report1204_failed_disk_sample_keeps_allocated_recovery_reserve() {
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (2 * MIB).to_string());
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        let path = dir.path().join(RESERVE_FILE);
        create_reserve(&path, 2 * MIB).unwrap();
        let protection = DiskPressure::open_with_sample(dir.path(), MIB, None)
            .unwrap()
            .unwrap();
        assert!(protection.is_armed());
        assert!(reserve_is_allocated(&path, 2 * MIB).unwrap());
        drop(protection);
        let protection = DiskPressure::open_with_sample(
            dir.path(),
            MIB,
            Some(VolumeSpace::from_counts(100, 32, 0, 4096)),
        )
        .unwrap()
        .unwrap();
        assert!(!protection.is_armed());
        assert!(!path.exists());
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
    }

    #[test]
    fn low_inodes_release_startup_reserve_even_when_free_blocks_are_plentiful() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        let path = dir.path().join(RESERVE_FILE);
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (2 * MIB).to_string());
        for blocks in [0, 65536] {
            create_reserve(&path, 2 * MIB).unwrap();
            let sample = VolumeSpace::from_counts(100, 31, blocks, 4096);
            let pressure = DiskPressure::open_with_sample(dir.path(), MIB, Some(sample))
                .unwrap()
                .unwrap();
            assert!(!pressure.is_armed());
            assert!(!path.exists());
        }
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
    }

    #[test]
    fn recovery_space_is_allocated_and_released_independently_of_wal() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let system = dir.path().join("system");
        fs::create_dir(&system).unwrap();
        let wal = system.join("wal");
        fs::create_dir(&wal).unwrap();
        let record = wal.join("existing.wal");
        fs::write(&record, b"retained").unwrap();
        let reserve = dir.path().join(RESERVE_FILE);
        create_reserve(&reserve, 2 * MIB).unwrap();
        assert!(reserve_is_allocated(&reserve, 2 * MIB).unwrap());
        assert!(remove_reserve(&reserve).unwrap());
        assert!(!remove_reserve(&reserve).unwrap());
        assert_eq!(fs::read(&record).unwrap(), b"retained");
    }
}

pub(crate) fn limited_error(message: impl std::fmt::Display) -> QueryError {
    ER_DISK_FULL_NOWAIT.diagnostic(
        format!("Disk space protection: {message}"),
        "WB-DIAG-DISK-PRESSURE",
        "free space on the data volume or request an eligible single-object cleanup",
    )
}

fn config_bytes(name: &str) -> Result<Option<u64>, QueryError> {
    let Some(value) = crate::startup_config::var_os(name) else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|raw| crate::startup_config::parse_scaled_u64(raw, 1))
        .filter(|&bytes| bytes <= i64::MAX as u64)
        .map(Some)
        .ok_or_else(|| ER_WRONG_VALUE.error(format!("invalid byte count for {name}")))
}

fn volume_available(path: &Path) -> Option<u64> {
    volume_space(path)?.online_bytes()
}

fn same_volume(a: &Path, b: &Path) -> Result<bool, QueryError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let device = |path: &Path| {
            fs::metadata(path)
                .map(|meta| meta.dev())
                .map_err(|err| crate::util::io_error::map_io_error("cleanup volume", err))
        };
        Ok(device(a)? == device(b)?)
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        Err(limited_error("cannot identify cleanup volumes"))
    }
}

fn volume_space(path: &Path) -> Option<VolumeSpace> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: both pointers are valid for statvfs and the result is
        // initialized when it succeeds.
        if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
            return None;
        }
        let info = unsafe { info.assume_init() };
        Some(VolumeSpace::from_counts(
            info.f_files as u64,
            info.f_favail as u64,
            info.f_bavail as u64,
            info.f_frsize as u64,
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn reserve_is_allocated(path: &Path, bytes: u64) -> Result<bool, QueryError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(crate::util::io_error::map_io_error(
                "disk recovery reserve",
                err,
            ))
        }
    };
    if !meta.is_file() {
        return Err(ER_WRONG_VALUE.error("disk recovery reserve must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(meta.nlink() == 1 && meta.len() == bytes && meta.blocks().saturating_mul(512) >= bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = bytes;
        Ok(false)
    }
}

fn remove_reserve(path: &Path) -> Result<bool, QueryError> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::remove_file(path)
            .and_then(|()| crate::platform::fs::sync_path(path.parent().unwrap())),
        Ok(_) => return Err(ER_WRONG_VALUE.error("disk recovery reserve must be a regular file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => Err(err),
    };
    result
        .map(|()| true)
        .map_err(|err| crate::util::io_error::map_io_error("disk recovery reserve", err))
}

fn create_reserve(path: &Path, bytes: u64) -> Result<(), QueryError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| crate::util::io_error::map_io_error("disk recovery reserve", err))?;
    let result = crate::wal::allocate_physical_range(&file, bytes)
        .and_then(|()| crate::platform::fs::sync_file_at(&file, path))
        .and_then(|()| crate::platform::fs::sync_path(path.parent().unwrap()));
    drop(file);
    let result = result
        .map_err(|err| crate::util::io_error::map_io_error("disk recovery reserve", err))
        .and_then(|()| {
            if reserve_is_allocated(path, bytes)? {
                Ok(())
            } else {
                Err(limited_error(
                    "filesystem could not physically allocate the recovery reserve",
                ))
            }
        });
    if result.is_err() {
        remove_reserve(path)?;
    }
    result
}
