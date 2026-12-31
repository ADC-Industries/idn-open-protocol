//! Asking a program to stop cleanly, on Windows, where there is no signal for it: a named
//! event that the program waits for ([`Asked`]) and whoever runs it sets ([`ask`]). The
//! name holds the program's process id, so nothing is handed over at its start and nothing
//! is passed on to the programs it starts itself.
//!
//! `idn_open_protocol::shutdown::install` waits for it as for Ctrl+C;
//! [`crate::supervisor`] sets it before it ends a program. The name is one of the logon
//! session (`Local\`), where a supervisor and its programs run together.

use crate::win::wide;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForSingleObject,
};

/// The right to set an event (`EVENT_MODIFY_STATE`).
const MAY_SET: u32 = 0x0002;
/// `ERROR_ALREADY_EXISTS`.
const ALREADY_EXISTS: i32 = 183;
/// `INFINITE`.
const NO_LIMIT: u32 = u32::MAX;
/// How often a program that isn't listening yet is asked again ([`pass_on`]).
const ASK_AGAIN: Duration = Duration::from_millis(20);

fn name(pid: u32) -> Vec<u16> {
    wide(&format!("Local\\IDN stop {pid}"))
}

/// This program's own event, there to be asked while this is kept.
pub struct Asked(HANDLE);

// SAFETY: an event's handle, used by any thread; closed once, when dropped.
unsafe impl Send for Asked {}

impl Asked {
    /// Listens from here on. `None` if that can't be, or something listens under this
    /// process's name already (an event another program made first is not taken: it could
    /// stop this one with it).
    pub fn listen() -> Option<Asked> {
        let name = name(std::process::id());
        // SAFETY: a NUL-ended name alive for the call; this account's default rights; the
        // event stays set once it is (manual reset), and isn't at first.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        // (Read before anything else can change it.)
        let error = std::io::Error::last_os_error().raw_os_error();
        if event.is_null() {
            return None;
        }
        // (Closed when dropped here.)
        let asked = Asked(event);
        (error != Some(ALREADY_EXISTS)).then_some(asked)
    }

    /// Waits until this program is asked to stop. `false`: the wait failed, nobody asked.
    pub fn wait(&self) -> bool {
        // SAFETY: the event is this value's own, open until it is dropped.
        unsafe { WaitForSingleObject(self.0, NO_LIMIT) == WAIT_OBJECT_0 }
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        // SAFETY: the event is this value's own, closed once, here.
        unsafe { CloseHandle(self.0) };
    }
}

/// Asks the program `pid` to stop; whether it listens. Only for a child whose handle is
/// still held (its id is then no other program's).
pub fn ask(pid: u32) -> bool {
    let name = name(pid);
    // SAFETY: a NUL-ended name alive for the call; the handle is checked, and closed here.
    unsafe {
        let event = OpenEventW(MAY_SET, 0, name.as_ptr());
        if event.is_null() {
            return false;
        }
        let set = SetEvent(event) != 0;
        CloseHandle(event);
        set
    }
}

/// For a program that only starts another one and waits for it: being asked to stop goes on
/// to the child `pid`, as soon as that one listens. The child's handle is to be held until
/// this process ends.
pub fn pass_on(pid: u32) {
    let Some(asked) = Asked::listen() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("idn-pass-on-stop".into())
        .spawn(move || {
            if asked.wait() {
                while !ask(pid) {
                    std::thread::sleep(ASK_AGAIN);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that listens is asked once and hears it; one that doesn't says so; its
    /// name is taken by one listener at a time.
    #[test]
    fn a_program_that_listens_hears_the_ask() {
        let me = std::process::id();
        assert!(!ask(me), "nobody listens yet");
        let asked = Asked::listen().expect("free");
        assert!(Asked::listen().is_none(), "one listener");
        assert!(ask(me));
        assert!(asked.wait());
        drop(asked);
        assert!(!ask(me));
    }
}
