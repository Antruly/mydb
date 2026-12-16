use super::{valid_name, Lifecycle, Phase};
use crate::mysql::shutdown::{request_shutdown, ShutdownIntent, ShutdownSource};
use std::ffi::{c_void, OsString};
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_SPECIFIC_ERROR};
use windows_sys::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
};
use windows_sys::Win32::System::Services::*;

type Server = Box<dyn Fn(&[String]) -> io::Result<()> + Send + Sync>;
struct Launch {
    name: Vec<u16>,
    config: String,
    run: Server,
}

static LAUNCH: OnceLock<Launch> = OnceLock::new();
// SCM owns the opaque handle until the sole STOPPED notification. Serialize
// reports from the dispatcher and the database, including the terminal call.
static STATUS: OnceLock<Mutex<(usize, Lifecycle)>> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn dispatch(
    args: impl Iterator<Item = OsString>,
    run: impl Fn(&[String]) -> io::Result<()> + Send + Sync + 'static,
) -> io::Result<()> {
    let args = args
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| io::Error::other("invalid Unicode in service arguments"))?;
    let [name, flag, config] = &args[..] else {
        return Err(io::Error::other(
            "expected --windows-service NAME --config ABSOLUTE_PATH",
        ));
    };
    if !valid_name(name) || flag != "--config" || !Path::new(config).is_absolute() {
        return Err(io::Error::other(
            "invalid service name or absolute configuration path",
        ));
    }
    LAUNCH
        .set(Launch {
            name: wide(name),
            config: config.clone(),
            run: Box::new(run),
        })
        .map_err(|_| io::Error::other("SCM dispatcher already initialized"))?;
    let mut name = wide(name);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the terminated table and writable name live until dispatch returns.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let Some(launch) = LAUNCH.get() else { return };
    // SAFETY: the name and handler have process lifetime. No context is used.
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(launch.name.as_ptr(), Some(control), null()) };
    if handle.is_null() {
        report_error(io::Error::last_os_error());
        return;
    }
    STATUS.get_or_init(|| Mutex::new((handle as usize, Lifecycle::default())));
    let result = starting().and_then(|_| {
        // Keep the database off the small OS callback stack. Joining also
        // converts a worker panic into a service failure at the FFI boundary.
        std::thread::Builder::new()
            .name("wodenbase".into())
            .stack_size(8 << 20)
            .spawn(move || {
                let parent = Path::new(&launch.config)
                    .parent()
                    .ok_or_else(|| io::Error::other("expected a config file"))?;
                std::env::set_current_dir(parent)?;
                (launch.run)(&["--config".into(), launch.config.clone()])
            })?
            .join()
            .map_err(|_| io::Error::other("server thread panicked"))?
    });
    let failed = result.is_err();
    if let Err(error) = result {
        report_error(error);
    }
    let _ = publish(Phase::Stopped, failed);
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN | SERVICE_CONTROL_PRESHUTDOWN => {
            stopping();
            request_shutdown(ShutdownSource::Signal("Windows SCM"), ShutdownIntent::Halt);
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

pub fn starting() -> io::Result<()> {
    publish(Phase::Starting, false)
}

pub fn ready() -> io::Result<()> {
    publish(Phase::Running, false)
}

pub fn stopping() {
    if let Err(error) = publish(Phase::Stopping, false) {
        report_error(error);
    }
}

fn publish(phase: Phase, failed: bool) -> io::Result<()> {
    let Some(status) = STATUS.get() else {
        return Ok(());
    };
    let mut guard = status.lock().unwrap_or_else(|poison| poison.into_inner());
    let (handle, lifecycle) = &mut *guard;
    if !lifecycle.advance(phase) {
        return Ok(());
    }
    let (state, controls, hint) = match phase {
        Phase::Starting => (SERVICE_START_PENDING, 0, 300_000),
        Phase::Running => (
            SERVICE_RUNNING,
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_PRESHUTDOWN,
            0,
        ),
        Phase::Stopping => {
            let wait = crate::mysql::shutdown::shutdown_timeout()
                .saturating_mul(2)
                .saturating_add(Duration::from_secs(180));
            (
                SERVICE_STOP_PENDING,
                0,
                wait.as_millis().min(u32::MAX as u128) as u32,
            )
        }
        Phase::Stopped => (SERVICE_STOPPED, 0, 0),
    };
    let value = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls,
        dwWin32ExitCode: if failed {
            ERROR_SERVICE_SPECIFIC_ERROR
        } else {
            0
        },
        dwServiceSpecificExitCode: u32::from(failed),
        dwCheckPoint: lifecycle.checkpoint,
        dwWaitHint: hint,
    };
    // SAFETY: the registered handle is serialized until (and including) STOPPED.
    if unsafe { SetServiceStatus(*handle as SERVICE_STATUS_HANDLE, &value) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn report_error(error: io::Error) {
    let Some(launch) = LAUNCH.get() else { return };
    let text = wide(&format!("wodenbase: {error}"));
    // SAFETY: both strings outlive the calls. No SID or raw data is supplied.
    unsafe {
        let source = RegisterEventSourceW(null(), launch.name.as_ptr());
        if !source.is_null() {
            ReportEventW(
                source,
                EVENTLOG_ERROR_TYPE,
                0,
                1,
                null_mut(),
                1,
                0,
                &text.as_ptr(),
                null(),
            );
            DeregisterEventSource(source);
        }
    }
}
