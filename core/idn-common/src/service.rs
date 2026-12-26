//! IDN's services: where each keeps its state on Windows ([`program_data`]), and running a
//! program as a Windows service ([`run_service`]), one way for the IDN Node and the IDN Site Manager (each had its own copy, and they
//! drifted).
//!
//! The service manager's three calls are declared here (advapi32, as the system has them)
//! rather than through a crate: this crate takes no dependency for a few functions.

#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;

/// `%ProgramData%\<name>` (`C:\ProgramData` when the variable is missing): the folder a
/// Windows service named `name` keeps its state in ("IDN Node", "IDN Site Manager"). For Windows only (elsewhere it names a Windows path);
/// it builds everywhere so callers can choose with `cfg!(windows)`.
pub fn program_data(name: &str) -> PathBuf {
    std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
        .join(name)
}

/// Makes `dir`, a service's folder, and has `lock` make it SYSTEM's and administrators'
/// only: what failed of it, for the log (empty: all done). Neither was said, and a service's
/// keys could then lie where others read them without a word.
#[cfg(any(windows, test))]
fn prepare(dir: &Path, lock: impl FnOnce(&Path) -> std::io::Result<()>) -> Vec<String> {
    let mut failed = Vec::new();
    if let Err(e) = std::fs::create_dir_all(dir) {
        failed.push(format!("{}: can't be made: {e}", dir.display()));
    }
    if let Err(e) = lock(dir) {
        failed.push(format!(
            "the service's folder isn't kept to SYSTEM and administrators, other accounts \
             may read or change what is in it: {e}"
        ));
    }
    failed
}

#[cfg(windows)]
pub use windows::run_service;

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    #[repr(C)]
    struct ServiceStatus {
        service_type: u32,
        current_state: u32,
        controls_accepted: u32,
        win32_exit_code: u32,
        service_specific_exit_code: u32,
        check_point: u32,
        wait_hint: u32,
    }

    type ServiceMain = unsafe extern "system" fn(argc: u32, argv: *mut *mut u16);
    type Handler = unsafe extern "system" fn(
        control: u32,
        event: u32,
        data: *mut c_void,
        ctx: *mut c_void,
    ) -> u32;

    #[repr(C)]
    struct TableEntry {
        name: *mut u16,
        main: Option<ServiceMain>,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn StartServiceCtrlDispatcherW(table: *const TableEntry) -> i32;
        fn RegisterServiceCtrlHandlerExW(
            name: *const u16,
            handler: Option<Handler>,
            ctx: *mut c_void,
        ) -> *mut c_void;
        fn SetServiceStatus(h: *mut c_void, status: *const ServiceStatus) -> i32;
    }

    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }

    const SERVICE_WIN32_OWN_PROCESS: u32 = 0x10;
    const SERVICE_STOPPED: u32 = 1;
    const SERVICE_RUNNING: u32 = 4;
    const SERVICE_ACCEPT_STOP: u32 = 1;
    const SERVICE_ACCEPT_SHUTDOWN: u32 = 4;
    const SERVICE_CONTROL_STOP: u32 = 1;
    const SERVICE_CONTROL_INTERROGATE: u32 = 4;
    const SERVICE_CONTROL_SHUTDOWN: u32 = 5;
    const NO_ERROR: u32 = 0;
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;

    /// What runs when Windows stops the service.
    type Stop = Box<dyn FnOnce() + Send>;

    /// What the service's main runs, left there by [`run_service`].
    struct Pending {
        name: String,
        wide: Vec<u16>,
        dir: PathBuf,
        stop: Stop,
        body: Box<dyn FnOnce() -> io::Result<()> + Send>,
    }

    static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
    /// The stop asked for by the service manager (taken once: Stop or Shutdown).
    static STOP: Mutex<Option<Stop>> = Mutex::new(None);

    fn take<T>(m: &Mutex<Option<T>>) -> Option<T> {
        m.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Runs this process as the Windows service `name` (started by the service manager
    /// with the program's `service` argument; a console start is refused with the
    /// system's error). At the service's start, its folder `state_dir` is made and set
    /// SYSTEM's and administrators' only ([`lock_down_dir`](crate::fsutil::lock_down_dir);
    /// what fails of that is logged, and the service goes on),
    /// and an earlier failure's `service-error.txt` is removed; then `body` runs until it
    /// returns, `stop` called once when Windows stops the service or shuts down. A `body`
    /// that fails says so to Windows (the System log's "terminated with service-specific
    /// error", which its recovery actions answer), in the log ([`log`](crate::log::log),
    /// stderr without one) and in `service-error.txt` in `state_dir` (`<time>: <error>`).
    /// Returns when the service has stopped.
    pub fn run_service(
        name: &str,
        state_dir: &Path,
        stop: impl FnOnce() + Send + 'static,
        body: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Pending {
            name: name.to_owned(),
            wide: wide.clone(),
            dir: state_dir.to_owned(),
            stop: Box::new(stop),
            body: Box::new(body),
        });
        let table = [
            TableEntry {
                name: wide.as_mut_ptr(),
                main: Some(service_main),
            },
            TableEntry {
                name: std::ptr::null_mut(),
                main: None,
            },
        ];
        // SAFETY: the table (and the name it points at) outlives the call, which returns
        // only when the service has stopped; it ends with the null entry.
        if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
            take(&PENDING);
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    unsafe extern "system" fn handler(
        control: u32,
        _event: u32,
        _data: *mut c_void,
        _ctx: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                if let Some(stop) = take(&STOP) {
                    // (A panic kept inside, as the body's below.)
                    crate::entry::guarded(
                        crate::log::log_or_stderr,
                        "the service's stop",
                        (),
                        stop,
                    );
                }
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    fn set_status(h: *mut c_void, state: u32, accept: u32, failed: bool) {
        let st = ServiceStatus {
            service_type: SERVICE_WIN32_OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            win32_exit_code: if failed {
                ERROR_SERVICE_SPECIFIC_ERROR
            } else {
                0
            },
            service_specific_exit_code: u32::from(failed),
            check_point: 0,
            wait_hint: 5000,
        };
        // SAFETY: `h` is the handle the service manager gave; the status is ours.
        unsafe { SetServiceStatus(h, &st) };
    }

    /// Now in the machine's time zone, as a file name has it: `2026-10-29 14.05`.
    fn stamp() -> String {
        let mut t = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        // SAFETY: GetLocalTime fills the struct we own.
        unsafe { GetLocalTime(&mut t) };
        format!(
            "{}-{:02}-{:02} {:02}.{:02}",
            t.year, t.month, t.day, t.hour, t.minute
        )
    }

    /// The service's folder made and locked down ([`prepare`](super::prepare)), what failed
    /// of it logged: whether all of it was done.
    fn folder_ready(name: &str, dir: &Path) -> bool {
        let failed = super::prepare(dir, crate::fsutil::lock_down_dir);
        for e in &failed {
            crate::log::log_or_stderr(&format!("{name}: {e}"));
        }
        failed.is_empty()
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let Some(p) = take(&PENDING) else {
            return;
        };
        *STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.stop);
        // SAFETY: the name is NUL-terminated and lives as long as `p`; the handler is a
        // plain function.
        let h = unsafe {
            RegisterServiceCtrlHandlerExW(p.wide.as_ptr(), Some(handler), std::ptr::null_mut())
        };
        if h.is_null() {
            // Said, not silent: Windows would only report that the start timed out.
            let e = io::Error::last_os_error();
            crate::log::log_or_stderr(&format!("{}: the service manager refused: {e}", p.name));
            // (Never written through a link someone else put there.)
            if folder_ready(&p.name, &p.dir) {
                let _ = std::fs::write(
                    p.dir.join("service-error.txt"),
                    format!("{}: the service manager refused: {e}\n", stamp()),
                );
            }
            return;
        }
        set_status(
            h,
            SERVICE_RUNNING,
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
            false,
        );
        let dir = &p.dir;
        // (Said, and the service goes on: its folder may be a link its administrator made.)
        folder_ready(&p.name, dir);
        // (An earlier failure's note gone: a later good start isn't read as failing.)
        let _ = std::fs::remove_file(dir.join("service-error.txt"));
        // A panic can't unwind out of this `extern "system"` function (the process would
        // abort with no stop reported): caught, it is a failure like an error.
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(p.body)).unwrap_or_else(
            |panic| {
                let why = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a panic".into());
                Err(io::Error::other(format!("stopped by a panic: {why}")))
            },
        );
        let failed = match ran {
            Ok(()) => false,
            Err(e) => {
                crate::log::log_or_stderr(&format!("{}: {e}", p.name));
                let _ =
                    std::fs::write(dir.join("service-error.txt"), format!("{}: {e}\n", stamp()));
                true
            }
        };
        set_status(h, SERVICE_STOPPED, 0, failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service's folder that can't be made, or can't be locked down, is said; one that
    /// can be says nothing.
    #[test]
    fn a_folder_that_cant_be_locked_down_is_said() {
        let d = crate::testing::TempDir::new("service-folder");
        let dir = d.join("IDN Something");
        assert!(prepare(&dir, |_| Ok(())).is_empty());
        assert!(dir.is_dir(), "made before it is locked down");
        let said = prepare(&dir, |_| Err(std::io::Error::other("a link or junction")));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].ends_with("a link or junction"), "{said:?}");
        // (A file where the folder goes.)
        std::fs::write(d.join("file"), b"x").unwrap();
        let said = prepare(&d.join("file"), |_| Err(std::io::Error::other("no")));
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("can't be made"), "{said:?}");
    }
}
