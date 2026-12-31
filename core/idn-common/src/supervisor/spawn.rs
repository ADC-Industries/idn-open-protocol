//! Starting a helper program as this process's own child, the same way everywhere:
//! - its environment without IDN's secrets (every [`Kind::Secret`] switch: the API key,
//!   the site password, DDNS and tunnel tokens, …) unless the caller set one on the
//!   command itself; [`only_given_idn_env`] takes every `IDN_*` away (a program that
//!   isn't IDN's, `cloudflared`); a program run to its end with a time limit
//!   ([`crate::cmd::RunWithin`]) gets none either, and one started some other way (it may
//!   outlive this process) gets [`scrub_secrets`];
//! - no console window of its own (Windows);
//! - ending with this process, a crash included: Linux, `PR_SET_PDEATHSIG` (the child is
//!   started from one thread that lives as long as the process, since the signal follows
//!   the thread that started it); Windows, a job that kills its processes when this
//!   process ends. SIGTERM is how a stop is asked for too: the child tells the two apart
//!   by [`stop_was_asked`](super::stop_was_asked).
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut cmd = std::mem::replace(cmd, Command::new(""));
    scrub_secrets(&mut cmd);
    // (This program's own word, not its children's.)
    if !cmd.get_envs().any(|(k, _)| k == super::word::VARIABLE) {
        cmd.env_remove(super::word::VARIABLE);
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

/// Takes IDN's secrets out of `cmd`'s environment, but those set on it: for a program that
/// isn't started with [`spawn_owned`] or [`crate::cmd::RunWithin`], which do so themselves.
pub fn scrub_secrets(cmd: &mut Command) {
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

/// The longest a program's start is waited for (its file may be on a share that hangs).
#[cfg(target_os = "linux")]
const START_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(target_os = "linux")]
fn start(cmd: Command) -> io::Result<Child> {
    start_within(cmd, START_WAIT)
}

/// Linux: started from a thread that lives as long as the process, with the parent-death
/// signal set. A start not done within `limit` is given up (`TimedOut`), and the next ones
/// have a thread of their own. (All starts waited behind one that hung, with no limit and
/// not a word.)
#[cfg(target_os = "linux")]
fn start_within(mut cmd: Command, limit: std::time::Duration) -> io::Result<Child> {
    use crate::sync::LockOk as _;
    use std::os::unix::process::CommandExt;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
    type Job = (Command, SyncSender<io::Result<Child>>);
    // The thread asked now, and which one it is.
    static STARTER: Mutex<Option<(u64, Sender<Job>)>> = Mutex::new(None);
    static MADE: AtomicU64 = AtomicU64::new(0);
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
    let program = cmd.get_program().to_string_lossy().into_owned();
    // (No room: an answer is given only to a caller that still waits for it.)
    let (tx, rx) = sync_channel(0);
    let asked = {
        let mut starter = STARTER.lock_ok();
        if starter.is_none() {
            let (jobs, todo) = channel::<Job>();
            let spawned = std::thread::Builder::new()
                .name("idn-child-starter".into())
                .spawn(move || {
                    for (mut cmd, answer) in todo {
                        // One nobody waits for any more has no owner: ended.
                        if let Err(late) = answer.send(cmd.spawn())
                            && let Ok(mut child) = late.0
                        {
                            let _ = child.kill();
                            let _ = child.wait();
                        }
                    }
                    // (Its children live as long as it does.)
                    loop {
                        std::thread::park();
                    }
                });
            match spawned {
                Ok(_) => *starter = Some((MADE.fetch_add(1, Ordering::Relaxed), jobs)),
                // Started here (it then ends with this thread instead); the next start
                // tries for a thread again.
                Err(e) => {
                    drop(starter);
                    crate::log::log_or_stderr(&format!("children: no starter thread ({e})"));
                    return cmd.spawn();
                }
            }
        }
        let Some((which, jobs)) = &*starter else {
            return cmd.spawn();
        };
        let which = *which;
        match jobs.send((cmd, tx)) {
            Ok(()) => which,
            Err(std::sync::mpsc::SendError((mut cmd, _))) => {
                *starter = None;
                return cmd.spawn();
            }
        }
    };
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(e) => {
            // Stuck (or gone): the next start gets another thread.
            {
                let mut starter = STARTER.lock_ok();
                if starter.as_ref().is_some_and(|(which, _)| *which == asked) {
                    *starter = None;
                }
            }
            Err(match e {
                RecvTimeoutError::Timeout => io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{program} did not start within {} s", limit.as_secs()),
                ),
                RecvTimeoutError::Disconnected => {
                    io::Error::other("the child starter thread ended")
                }
            })
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn start(mut cmd: Command) -> io::Result<Child> {
    cmd.spawn()
}

/// Children end with this process, a crash included (Windows: a job that kills its
/// processes when its last handle closes). They outlived a crashed Node and held their
/// ports, the next Node's own failing. [`spawn_owned`] puts every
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

    #[cfg(target_os = "linux")]
    #[test]
    fn a_start_that_hangs_holds_up_no_other() {
        use std::os::unix::process::CommandExt;
        use std::time::Duration;
        let mut stuck = Command::new("true");
        // SAFETY: only sleep(2), async-signal-safe, between fork and exec.
        unsafe {
            stuck.pre_exec(|| {
                libc::sleep(5);
                Ok(())
            });
        }
        let e = start_within(stuck, Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(e.to_string().starts_with("true did not start"), "{e}");
        let mut next = start_within(Command::new("true"), Duration::from_secs(4)).unwrap();
        assert!(next.wait().unwrap().success());
    }

    /// Every switch that holds a secret is taken out of a program's environment, whichever
    /// way it is started; one set on the command stays.
    #[test]
    fn every_secret_switch_is_scrubbed() {
        use crate::cmd::RunWithin as _;
        use crate::switches::{ALL, Kind};
        let left = |cmd: &Command| -> Vec<&'static str> {
            let removed = |name: &str| cmd.get_envs().any(|(k, v)| k == name && v.is_none());
            ALL.iter()
                .filter(|s| s.kind == Kind::Secret && !removed(s.name))
                .map(|s| s.name)
                .collect()
        };
        assert!(ALL.iter().any(|s| s.kind == Kind::Secret));
        let mut cmd = Command::new("true");
        assert!(!left(&cmd).is_empty());
        scrub_secrets(&mut cmd);
        assert_eq!(left(&cmd), [""; 0]);
        let limit = std::time::Duration::from_secs(20);
        let mut cmd = Command::new("true");
        cmd.env("IDN_TOKEN", "given").output_within(limit).unwrap();
        assert_eq!(left(&cmd), ["IDN_TOKEN"]);
        let mut cmd = Command::new("true");
        cmd.status_within(limit).unwrap();
        assert_eq!(left(&cmd), [""; 0]);
    }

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
        // Started another way: the secrets alone taken out, but one set on it.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo \"$IDN_API_KEY|$IDN_ACTIONS|$IDN_JOIN_TOKEN\""])
            .env("IDN_JOIN_TOKEN", "given");
        scrub_secrets(&mut cmd);
        let o = cmd.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "|3|given");
    }

    /// A child lives as long as the process, not as the thread that asked for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_outlives_the_thread_that_started_it() {
        use std::io::{BufRead as _, Write as _};
        let asked = std::thread::spawn(|| {
            let mut cmd = Command::new("cat");
            cmd.stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            // SAFETY: only asks the calling thread's own number.
            (spawn_owned(&mut cmd).unwrap(), unsafe { libc::gettid() })
        });
        let (mut child, thread) = asked.join().unwrap();
        // (Joined a moment before the system has let it go: its children's signal is sent
        // in between.)
        let task = format!("/proc/self/task/{thread}");
        crate::testing::wait_until(std::time::Duration::from_secs(10), || {
            !std::path::Path::new(&task).exists()
        });
        // It still answers: a signal sent to it would have ended it first.
        let mut to = child.stdin.take().unwrap();
        writeln!(to, "still here").unwrap();
        let mut line = String::new();
        let mut from = std::io::BufReader::new(child.stdout.take().unwrap());
        from.read_line(&mut line).unwrap();
        assert_eq!(line, "still here\n");
        drop(to);
        assert!(child.wait().unwrap().success());
    }
}
