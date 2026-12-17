//! OS memory measurements. Missing measurements remain absent, not zero.

#[cfg(unix)]
pub(crate) fn peak_resident_bytes() -> Option<u64> {
    // SAFETY: getrusage writes a correctly sized output structure.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return None;
        }
        let raw = usage.ru_maxrss.max(0) as u64;
        Some(if cfg!(target_os = "macos") {
            raw
        } else {
            raw.saturating_mul(1024)
        })
    }
}

#[cfg(windows)]
pub(crate) fn peak_resident_bytes() -> Option<u64> {
    process_memory().map(|memory| memory.peak_working_set)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn peak_resident_bytes() -> Option<u64> {
    None
}

#[cfg(windows)]
pub(crate) struct ProcessMemory {
    pub working_set: u64,
    pub peak_working_set: u64,
    pub private_bytes: u64,
}

#[cfg(windows)]
pub(crate) fn process_memory() -> Option<ProcessMemory> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the EX structure begins with the base structure, and cb selects
    // the complete extended layout. GetCurrentProcess is a borrowed pseudo-handle.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        counters.cb = std::mem::size_of_val(&counters) as u32;
        if K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            counters.cb,
        ) == 0
        {
            return None;
        }
        Some(ProcessMemory {
            working_set: counters.WorkingSetSize as u64,
            peak_working_set: counters.PeakWorkingSetSize as u64,
            private_bytes: counters.PrivateUsage as u64,
        })
    }
}

#[cfg(windows)]
pub(crate) fn host_memory() -> Option<(u64, u64)> {
    windows_status().map(|s| (s.ullTotalPhys, s.ullAvailPhys))
}

#[cfg(windows)]
fn windows_status() -> Option<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: dwLength identifies this correctly sized output structure.
    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of_val(&status) as u32;
        (GlobalMemoryStatusEx(&mut status) != 0).then_some(status)
    }
}

/// Process and host readings from the same admission sample. Available is
/// incremental headroom, including any tighter OS commit constraint.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HostPressure {
    pub total: u64,
    pub available: u64,
    pub footprint: u64,
    pub critical: bool,
}

impl HostPressure {
    pub(crate) fn capacity(self, stable: usize) -> usize {
        self.available
            .saturating_add(self.footprint)
            .min(self.total)
            .min(stable as u64) as usize
    }
}

#[cfg(any(target_os = "linux", test))]
fn proc_kib(text: &str, key: &str) -> Option<u64> {
    let rest = text.lines().find_map(|line| line.strip_prefix(key))?;
    let mut fields = rest.split_whitespace();
    let kib = fields.next()?.parse::<u64>().ok()?;
    (fields.next()? == "kB").then_some(())?;
    kib.checked_mul(1024)
}

#[cfg(target_os = "linux")]
pub(crate) fn host_pressure() -> Option<HostPressure> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let total = proc_kib(&info, "MemTotal:")?;
    let available = proc_kib(&info, "MemAvailable:")?;
    // Avoid walking page tables via smaps_rollup on every 64 MiB of churn.
    let footprint = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| proc_kib(&s, "RssAnon:"))
        .or_else(crate::engine::memory_reclaimer::current_private_footprint_bytes)?;
    (total > 0 && available <= total).then_some(HostPressure {
        total,
        available,
        footprint,
        critical: false,
    })
}

#[cfg(any(windows, test))]
fn windows_headroom(physical: u64, commit: u64, job: Option<(u64, u64)>) -> u64 {
    let available = physical.min(commit);
    job.map_or(available, |(limit, used)| {
        available.min(limit.saturating_sub(used))
    })
}

#[cfg(windows)]
pub(crate) fn host_pressure() -> Option<HostPressure> {
    use windows_sys::Win32::System::JobObjects::*;
    let host = windows_status()?;
    let footprint = process_memory()?.private_bytes;
    let mut total = host.ullTotalPhys;
    let mut job = None;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: null selects the calling process's immediate job. The output
    // type and size match the information class. No handle is acquired.
    let query = |class, output, size| unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            class,
            output,
            size,
            std::ptr::null_mut(),
        ) != 0
    };
    if query(
        JobObjectExtendedLimitInformation,
        std::ptr::from_mut(&mut limits).cast(),
        std::mem::size_of_val(&limits) as u32,
    ) {
        let flags = limits.BasicLimitInformation.LimitFlags;
        if flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0 {
            total = total.min(limits.ProcessMemoryLimit as u64);
        }
        if flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0 {
            total = total.min(limits.JobMemoryLimit as u64);
            let mut usage = JOBOBJECT_LIMIT_VIOLATION_INFORMATION::default();
            if query(
                JobObjectLimitViolationInformation,
                std::ptr::from_mut(&mut usage).cast(),
                std::mem::size_of_val(&usage) as u32,
            ) {
                job = Some((limits.JobMemoryLimit as u64, usage.JobMemory));
            }
        }
    }
    let available = windows_headroom(host.ullAvailPhys, host.ullAvailPageFile, job);
    Some(HostPressure {
        total,
        available,
        footprint,
        critical: false,
    })
}

#[cfg(any(target_os = "macos", test))]
fn mac_headroom(free: u64, inactive: u64, page: u64, pressure: usize) -> Option<u64> {
    // XNU includes speculative pages in free_count. Inactive pages can
    // require writeback, so discount them and exclude them under pressure.
    let credit = if pressure & 6 == 0 { inactive / 2 } else { 0 };
    free.checked_add(credit)?.checked_mul(page)
}

#[cfg(target_os = "macos")]
mod darwin {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;

    static LEVEL: AtomicUsize = AtomicUsize::new(0);
    type Object = *mut c_void;
    // libdispatch is part of libSystem. Use the C callback API without
    // requiring Objective-C blocks or a run loop on the server main thread.
    unsafe extern "C" {
        static _dispatch_source_type_memorypressure: u8;
        fn dispatch_get_global_queue(priority: isize, flags: usize) -> Object;
        fn dispatch_source_create(
            kind: *const u8,
            handle: usize,
            mask: usize,
            queue: Object,
        ) -> Object;
        fn dispatch_set_context(object: Object, context: Object);
        fn dispatch_source_set_event_handler_f(source: Object, callback: extern "C" fn(Object));
        fn dispatch_source_get_data(source: Object) -> usize;
        fn dispatch_resume(object: Object);
    }

    extern "C" fn changed(source: Object) {
        // SAFETY: context is the source itself, retained for process lifetime.
        LEVEL.store(
            unsafe { dispatch_source_get_data(source) },
            Ordering::Release,
        );
        crate::engine::memory_reclaimer::pressure_changed();
    }

    pub(super) fn pressure() -> usize {
        static REGISTERED: OnceLock<()> = OnceLock::new();
        REGISTERED.get_or_init(|| {
            // SAFETY: the source type is exported by libdispatch. Register
            // NORMAL | WARN | CRITICAL before activating the singleton.
            unsafe {
                let source = dispatch_source_create(
                    &raw const _dispatch_source_type_memorypressure,
                    0,
                    1 | 2 | 4,
                    dispatch_get_global_queue(0, 0),
                );
                if !source.is_null() {
                    dispatch_set_context(source, source);
                    dispatch_source_set_event_handler_f(source, changed);
                    dispatch_resume(source);
                } else {
                    crate::util::logging::log_message(format_args!(
                        "memory pressure notifications unavailable, using VM samples"
                    ));
                }
            }
        });
        LEVEL.load(Ordering::Acquire)
    }
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
pub(crate) fn vm_statistics() -> Option<(libc::vm_statistics64, u64)> {
    // SAFETY: HOST_VM_INFO64 writes at most the supplied structure size.
    // mach_host_self returns a send right, released on both paths.
    unsafe {
        let mut vm = std::mem::zeroed::<libc::vm_statistics64>();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let host = libc::mach_host_self();
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            std::ptr::from_mut(&mut vm).cast(),
            &mut count,
        );
        unsafe extern "C" {
            fn mach_port_deallocate(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
            ) -> libc::kern_return_t;
        }
        mach_port_deallocate(libc::mach_task_self(), host);
        let page = libc::sysconf(libc::_SC_PAGESIZE);
        (result == libc::KERN_SUCCESS && page > 0).then_some((vm, page as u64))
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn host_pressure() -> Option<HostPressure> {
    let pressure = darwin::pressure();
    let (vm, page) = vm_statistics()?;
    let total = crate::util::system_memory::host_memory_bytes()?;
    Some(HostPressure {
        total,
        available: mac_headroom(
            vm.free_count as u64,
            vm.inactive_count as u64,
            page,
            pressure,
        )?
        .min(total),
        footprint: crate::engine::memory_reclaimer::current_private_footprint_bytes()?,
        critical: pressure & 4 != 0,
    })
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn memory_governance_platform_headroom() {
        assert_eq!(
            proc_kib("MemFree: 70 kB\nMemAvailable: 0 kB", "MemAvailable:"),
            Some(0)
        );
        assert_eq!(proc_kib("MemFree: 70 kB", "MemAvailable:"), None);
        assert_eq!(
            proc_kib("MemAvailable: 150 kB", "MemAvailable:"),
            Some(153600)
        );
        assert_eq!(windows_headroom(800, 50, None), 50);
        assert_eq!(windows_headroom(80, 500, None), 80);
        assert_eq!(windows_headroom(800, 500, Some((900, 860))), 40);
        assert_eq!(windows_headroom(800, 500, Some((900, 910))), 0);
        for size in [4096, 16384] {
            assert_eq!(mac_headroom(7, 10, size, 1), Some(12 * size));
            assert_eq!(mac_headroom(7, 10, size, 2), Some(7 * size));
            assert_eq!(mac_headroom(0, 10, size, 4), Some(0));
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn memory_governance_native_sample() {
        let sample = host_pressure().expect("read host and process memory");
        assert!(sample.total > 0);
        assert!(sample.capacity(usize::MAX) as u64 <= sample.total);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn host_pressure() -> Option<HostPressure> {
    // Retain the previous capacity fallback on unsupported platforms.
    let total = crate::engine::executor::mem_budget::effective_memory_limit_bytes() as u64;
    Some(HostPressure {
        total,
        available: total,
        footprint: 0,
        critical: false,
    })
}
