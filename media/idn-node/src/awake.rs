//! Keeping the computer awake while services run:
//! a computer going to sleep in the middle of a service stops its stream, its sound and
//! its screens. The screen may still turn off.
//!
//! Windows: `SetThreadExecutionState` on the thread that holds it (the Node's supervise
//! loop, which lives as long as the Node). Linux: a `systemd-inhibit` blocking sleep
//! while held. macOS: `caffeinate -i`. Both end with this program, even killed: left behind,
//! one kept the computer awake until it was found or the computer restarted.

/// Held or not; `hold` is called each round with whether it should be.
#[derive(Default)]
pub struct Awake {
    held: bool,
    #[cfg(not(windows))]
    child: Option<std::process::Child>,
    /// When it was last started: one that keeps ending at once (no logind in a
    /// container, a polkit refusal) is tried again once a minute, said once.
    #[cfg(not(windows))]
    tried: Option<std::time::Instant>,
    #[cfg(not(windows))]
    said_gone: bool,
}

impl Awake {
    /// Holds the computer awake (`true`) or lets it sleep again; logs the change once.
    pub fn hold(&mut self, on: bool, log: &dyn Fn(&str)) {
        if on == self.held {
            #[cfg(not(windows))]
            if on {
                // The inhibitor gone (killed, logind restarted): taken again.
                let gone = self
                    .child
                    .as_mut()
                    .is_none_or(|c| c.try_wait().ok().flatten().is_some());
                let due = self
                    .tried
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(60));
                if gone && due {
                    if !self.said_gone && self.tried.is_some() {
                        self.said_gone = true;
                        log(
                            "keeping the computer awake: the inhibitor keeps ending; tried again each minute",
                        );
                    }
                    self.tried = Some(std::time::Instant::now());
                    self.child = spawn();
                }
            }
            return;
        }
        self.held = on;
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            // SAFETY: plain flags; it affects only this thread's request.
            unsafe {
                SetThreadExecutionState(if on {
                    ES_CONTINUOUS | ES_SYSTEM_REQUIRED
                } else {
                    ES_CONTINUOUS
                });
            }
        }
        #[cfg(not(windows))]
        {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            if on {
                self.tried = Some(std::time::Instant::now());
                self.child = spawn();
                if self.child.is_none() {
                    log(
                        "keep awake: couldn't hold the computer awake (no systemd-inhibit or caffeinate)",
                    );
                }
            }
        }
        log(if on {
            "keep awake: services running, the computer won't sleep"
        } else {
            "keep awake: the computer may sleep again"
        });
    }
}

#[cfg(not(windows))]
fn spawn() -> Option<std::process::Child> {
    use std::process::{Command, Stdio};
    let mut c = if cfg!(target_os = "macos") {
        let mut c = Command::new("caffeinate");
        // (`-w`: it ends when that process does.)
        c.args(["-i", "-w", &std::process::id().to_string()]);
        c
    } else {
        let mut c = Command::new("systemd-inhibit");
        c.args([
            "--what=sleep:idle",
            "--who=IDN Node",
            "--why=IDN services are running",
            "--mode=block",
            "sleep",
            "infinity",
        ]);
        c
    };
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    idn_common::supervisor::spawn_owned(&mut c).ok()
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.hold(false, &|_| {});
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::Awake;
    use idn_common::testing::{TempDir, wait_for};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    /// The program the next test runs and kills (`AWAKE_TEST_HOLDS` set, a stand-in for
    /// `systemd-inhibit` first on its `PATH`): it holds the computer awake.
    #[test]
    fn holder() {
        if std::env::var_os("AWAKE_TEST_HOLDS").is_none() {
            return;
        }
        let mut awake = Awake::default();
        awake.hold(true, &|_| {});
        std::thread::sleep(Duration::from_secs(60));
    }

    /// What keeps the computer awake ends with the program that started it, killed.
    #[test]
    fn a_killed_program_keeps_nothing_awake() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new("awake-killed");
        let (inhibit, pid) = (dir.join("systemd-inhibit"), dir.join("pid"));
        let script = format!("#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n", pid.display());
        std::fs::write(&inhibit, script).unwrap();
        std::fs::set_permissions(&inhibit, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let mut holder = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "awake::tests::holder", "--test-threads", "1"])
            .env("AWAKE_TEST_HOLDS", "1")
            .env("PATH", format!("{}:{path}", dir.path().display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let read = || std::fs::read_to_string(&pid).unwrap_or_default();
        wait_for("the stand-in's start", Duration::from_secs(20), || {
            read().ends_with('\n')
        });
        let stat = format!("/proc/{}/stat", read().trim());
        // (Gone, or ended and not yet waited for by whoever took it up.)
        let runs = || std::fs::read_to_string(&stat).is_ok_and(|s| !s.contains(") Z "));
        assert!(runs());
        holder.kill().unwrap();
        holder.wait().unwrap();
        wait_for("the stand-in's end", Duration::from_secs(20), || !runs());
    }
}
