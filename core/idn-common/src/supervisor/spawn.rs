//! Starting a helper program as this process's own child, the same way everywhere:
//! - its environment without IDN's secrets (every [`Kind::Secret`] switch: the API key,
//!   the site password, DDNS and tunnel tokens, …) unless the caller set one on the
//!   command itself; [`only_given_idn_env`] takes every `IDN_*` away (a program that
//!   isn't IDN's, `cloudflared`);
//! - no console window of its own (Windows);
//! - ending with this process, a crash included: Linux, `PR_SET_PDEATHSIG` (the child is
//!   started from one thread that lives as long as the process, since the signal follows
//!   the thread that started it); Windows, a job that kills its processes when this
//!   process ends.
//!
//! [`Kind::Secret`]: crate::switches::Kind::Secret

use std::io;
use std::process::{Child, Command};

/// Windows' "no console window" creation flag.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Starts `cmd` as an owned child (see the module): the one way IDN programs start their
/// helpers. `cmd` is taken (left empty).
pub fn spawn_owned(cmd: &mut Command) -> io::Result<Child> {
    let mut cmd = std::mem::replace(cmd, Command::new(""));
    scrub_secrets(&mut cmd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = start(cmd)?;
    #[cfg(windows)]
    in_job(&child);
    Ok(child)
}

/// Takes every `IDN_*` variable out of `cmd`'s environment but those set on it: for a
/// program that isn't IDN's, which has no business with any of them.
pub fn only_given_idn_env(cmd: &mut Command) {
    let given: Vec<std::ffi::OsString> = cmd.get_envs().map(|(k, _)| k.to_owned()).collect();
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("IDN_") && !given.contains(&k) {
            cmd.env_remove(&k);
        }
    }
}

/// Takes IDN's secrets out of `cmd`'s environment, but those set on it.
fn scrub_secrets(cmd: &mut Command) {
    let given: Vec<String> = cmd
        .get_envs()
        .filter(|(_, v)| v.is_some())
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for s in crate::switches::ALL
        .iter()
        .filter(|s| s.kind == crate::switches::Kind::Secret)
    {
        if !given.iter().any(|g| g == s.name) {
            cmd.env_remove(s.name);
        }
    }
}

/// Linux: started from the one thread that lives as long as the process, with the
/// parent-death signal set.
#[cfg(target_os = "linux")]
fn start(mut cmd: Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Mutex, OnceLock};
    type Job = (Command, Sender<io::Result<Child>>);
    static STARTER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: between fork and exec only async-signal-safe calls (prctl, getppid, _exit),
    // touching nothing of the parent's.
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            // (The parent gone already, between fork and prctl.)
            if libc::getppid() != parent {
                libc::_exit(0);
            }
            Ok(())
        });
    }
    let starter = STARTER.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name("idn-child-starter".into())
            .spawn(move || {
                for (mut cmd, answer) in rx {
                    let _ = answer.send(cmd.spawn());
                }
            });
        if let Err(e) = spawned {
            crate::log::log_or_stderr(&format!("children: no starter thread ({e})"));
        }
        Mutex::new(tx)
    });
    let (tx, rx) = channel();
    let sent = {
        use crate::sync::LockOk as _;
        starter.lock_ok().send((cmd, tx))
    };
    match sent {
        Ok(()) => rx
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("the child starter thread ended"))),
        // No starter thread: started here (it then ends with this thread instead).
        Err(std::sync::mpsc::SendError((mut cmd, _))) => cmd.spawn(),
    }
}

#[cfg(not(target_os = "linux"))]
fn start(mut cmd: Command) -> io::Result<Child> {
    cmd.spawn()
}

/// Children end with this process, a crash included (Windows: a job that kills its
/// processes when its last handle closes). They outlived a crashed Node and held their
/// ports, the next Node's own failing (deep bug run 2026-11-09). [`spawn_owned`] puts every
/// child it starts in it.
#[cfg(windows)]
pub fn in_job(c: &Child) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    static JOB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let job = *JOB.get_or_init(|| {
        // SAFETY: a new unnamed job, its limit set from a zeroed struct of the documented
        // type and size; the handle is kept for the process's life (never closed).
        unsafe {
            let j = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if j.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                j,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            j as usize
        }
    });
    if job != 0 {
        // SAFETY: the job's handle (kept open) and the child's own process handle.
        unsafe { AssignProcessToJobObject(job as _, c.as_raw_handle() as _) };
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Secrets aren't handed on unless given; other variables are.
    #[test]
    fn secrets_stay_unless_given() {
        // SAFETY: test-only; these names are read by no other test.
        unsafe {
            std::env::set_var("IDN_API_KEY", "secret-key");
            std::env::set_var("IDN_ACTIONS", "3");
        }
        let out = |cmd: &mut Command| {
            let c = spawn_owned(cmd.stdout(std::process::Stdio::piped())).unwrap();
            String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
        };
        let got = out(Command::new("sh").args(["-c", "echo \"$IDN_API_KEY|$IDN_ACTIONS\""]));
        assert_eq!(got.trim(), "|3");
        let got = out(Command::new("sh")
            .args(["-c", "echo \"$IDN_API_KEY\""])
            .env("IDN_API_KEY", "given"));
        assert_eq!(got.trim(), "given");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "env | grep -c '^IDN_'"])
            .env("IDN_TOKEN", "t");
        only_given_idn_env(&mut cmd);
        assert_eq!(out(&mut cmd).trim(), "1");
    }
}
