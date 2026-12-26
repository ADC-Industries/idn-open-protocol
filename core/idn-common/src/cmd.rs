//! Running a system tool with a time limit: a tool that hangs (a sound server that
//! stopped answering `pactl`, a stuck D-Bus behind `busctl`) is killed and reported,
//! instead of holding the thread that asked for ever. [`run_until`]: one that works for a
//! while (an encode), which can be told to stop and ends with this program.

use crate::sync::LockOk;
use std::io::{self, Read, Write as _};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long the output is still read once the tool has ended: a program it started may
/// hold the pipes open (its output is then what came so far).
const DRAIN: Duration = Duration::from_secs(2);

/// [`Command::output`] and [`Command::status`] with a time limit. The program gets none of
/// IDN's secrets in its environment but those set on it
/// ([`scrub_secrets`](crate::supervisor::scrub_secrets)), and no console window (Windows: this
/// takes the place of creation flags set on it, [`gently`]'s low priority among them:
/// [`run_until`] keeps those). It doesn't end with this program: a boot loader's update ended
/// halfway could leave a machine that doesn't start.
pub trait RunWithin {
    /// Runs it (no input; its output and errors taken), waiting at most `limit`: past it,
    /// the program and the programs it started are killed and the answer is a `TimedOut`
    /// error.
    fn output_within(&mut self, limit: Duration) -> io::Result<Output>;
    /// As [`output_within`](Self::output_within), `input` given to it, and at most `most`
    /// bytes of its output (and of its errors) taken: more is a `FileTooLarge` error, never a
    /// buffer that grows with it.
    fn output_given(&mut self, input: &[u8], limit: Duration, most: usize) -> io::Result<Output>;
    /// As [`output_within`](Self::output_within), only its exit status; its output and
    /// errors go where this program's go (a terminal, the service's log).
    fn status_within(&mut self, limit: Duration) -> io::Result<ExitStatus>;
}

impl RunWithin for Command {
    fn output_within(&mut self, limit: Duration) -> io::Result<Output> {
        self.output_given(&[], limit, usize::MAX)
    }

    fn output_given(&mut self, input: &[u8], limit: Duration, most: usize) -> io::Result<Output> {
        let name = self.get_program().to_string_lossy().into_owned();
        prepare(self);
        let mut child = self
            .stdin(if input.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut to) = child.stdin.take() {
            let input = input.to_vec();
            // (One that reads none of it is not waited for.)
            std::thread::spawn(move || to.write_all(&input));
        }
        let over = Arc::new(AtomicBool::new(false));
        // Read on threads of their own (a full pipe would otherwise stop the program),
        // into buffers that can be taken before the pipe closes.
        let (done_tx, done) = mpsc::channel::<()>();
        let pipe = |r: Option<Box<dyn Read + Send>>| {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let (b, tx, over) = (buf.clone(), done_tx.clone(), over.clone());
            std::thread::spawn(move || {
                if let Some(mut r) = r {
                    let mut chunk = [0u8; 8192];
                    while let Ok(n) = r.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        let mut b = b.lock_ok();
                        if b.len().saturating_add(n) > most {
                            // (Its pipe closed too: it ends at its next line.)
                            over.store(true, Ordering::Relaxed);
                            break;
                        }
                        b.extend_from_slice(&chunk[..n]);
                    }
                }
                let _ = tx.send(());
            });
            buf
        };
        let out = pipe(
            child
                .stdout
                .take()
                .map(|r| Box::new(r) as Box<dyn Read + Send>),
        );
        let err = pipe(
            child
                .stderr
                .take()
                .map(|r| Box::new(r) as Box<dyn Read + Send>),
        );
        drop(done_tx);
        let status = wait_within(&mut child, limit, &name)?;
        let end = Instant::now() + DRAIN;
        for _ in 0..2 {
            if done
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .is_err()
            {
                break;
            }
        }
        if over.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("{name} answered with more than {most} bytes"),
            ));
        }
        let take = |b: &Arc<Mutex<Vec<u8>>>| std::mem::take(&mut *b.lock_ok());
        Ok(Output {
            status,
            stdout: take(&out),
            stderr: take(&err),
        })
    }

    fn status_within(&mut self, limit: Duration) -> io::Result<ExitStatus> {
        let name = self.get_program().to_string_lossy().into_owned();
        prepare(self);
        let mut child = self.stdin(Stdio::null()).spawn()?;
        wait_within(&mut child, limit, &name)
    }
}

/// What [`RunWithin`] promises of every program it runs.
fn prepare(cmd: &mut Command) {
    own_group(cmd);
    crate::supervisor::scrub_secrets(cmd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::supervisor::CREATE_NO_WINDOW);
    }
}

/// What a program run by [`run_until`] gave: its exit, its output, its errors' text.
#[derive(Debug)]
pub struct Ran {
    pub status: ExitStatus,
    pub out: Vec<u8>,
    pub err: String,
}

/// Runs `cmd` (no input; its output and errors taken; left empty) until it ends: past
/// `limit`, or once `stop` is set, it and what it started are stopped (a `TimedOut` or
/// `Interrupted` error). More than `most` bytes of output are a `FileTooLarge` error; of its
/// errors the first `most` are kept. It ends with this program too, even killed or crashed,
/// and keeps the priority [`gently`] set
/// ([`spawn_owned_as_is`](crate::supervisor::spawn_owned_as_is)).
pub fn run_until(
    cmd: &mut Command,
    limit: Duration,
    stop: &AtomicBool,
    most: u64,
) -> io::Result<Ran> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    own_group(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = crate::supervisor::spawn_owned_as_is(cmd)?;
    // (Its output and errors read on threads of their own: a full pipe would stop it.)
    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
    if let Some(r) = child.stdout.take() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.take(most.saturating_add(1)).read_to_end(&mut b);
            let _ = tx.send((true, b));
        });
    }
    if let Some(mut r) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.by_ref().take(most).read_to_end(&mut b);
            // (The rest read too, not kept: its pipe closed would end it.)
            let _ = io::copy(&mut r, &mut io::sink());
            let _ = tx.send((false, b));
        });
    }
    let end = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            // (A program it started may hold the pipes: what came within a moment.)
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let drained = Instant::now() + DRAIN;
            while let Ok((is_out, b)) =
                rx.recv_timeout(drained.saturating_duration_since(Instant::now()))
            {
                if is_out {
                    out = b;
                } else {
                    err = b;
                }
            }
            if out.len() as u64 > most {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    format!("{name} answered with more than {most} bytes"),
                ));
            }
            return Ok(Ran {
                status,
                out,
                err: String::from_utf8_lossy(&err).into_owned(),
            });
        }
        let stopped = stop.load(Ordering::Relaxed);
        if stopped || Instant::now() >= end {
            kill_all(&mut child);
            let _ = child.wait();
            return Err(if stopped {
                io::Error::new(io::ErrorKind::Interrupted, format!("{name}: stopped"))
            } else {
                too_long(&name, limit)
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The error for a program stopped at its time limit.
fn too_long(name: &str, limit: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "{name} didn't finish within {} s: stopped",
            limit.as_secs_f32()
        ),
    )
}

/// On Unix, the tool in a process group of its own, so a timeout stops what it started
/// too (`update-grub`'s `grub-mkconfig`). For callers that run it themselves: with
/// [`kill_all`].
pub fn own_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// The tool at a low priority, out of the way of the machine's live work (a long encode in
/// the background): `nice` 19 on Unix, the below-normal priority class (and no console
/// window) on Windows. What it starts runs so too.
pub fn gently(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: between fork and exec only setpriority, a plain system call (safe there),
        // on the child itself.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS | crate::supervisor::CREATE_NO_WINDOW);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = cmd;
}

/// Stops the tool and what it started: its process group on Unix (made by [`own_group`]),
/// its process tree on Windows.
pub fn kill_all(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: kill takes no pointers; -pid is the group `own_group` made (pid > 0).
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // (By its full path, as all of Windows' own programs.)
        let mut kill = Command::new(crate::win::system_tool("taskkill.exe"));
        kill.args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::supervisor::CREATE_NO_WINDOW);
        crate::supervisor::scrub_secrets(&mut kill);
        if let Ok(mut t) = kill.spawn() {
            let end = Instant::now() + Duration::from_secs(10);
            while Instant::now() < end && matches!(t.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = t.kill();
            let _ = t.wait();
        }
    }
    let _ = child.kill();
}

fn wait_within(
    child: &mut std::process::Child,
    limit: Duration,
    name: &str,
) -> io::Result<ExitStatus> {
    let end = Instant::now() + limit;
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(s);
        }
        if Instant::now() >= end {
            kill_all(child);
            let _ = child.wait();
            return Err(too_long(name, limit));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_hung_tool_is_stopped() {
        let t = Instant::now();
        let e = Command::new("sleep")
            .arg("10")
            .output_within(Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(2));
        let o = Command::new("sh")
            .args(["-c", "echo out; echo err >&2"])
            .output_within(Duration::from_secs(5))
            .unwrap();
        assert!(o.status.success());
        assert_eq!(
            (o.stdout.as_slice(), o.stderr.as_slice()),
            (&b"out\n"[..], &b"err\n"[..])
        );
    }

    /// A program run until it is told to stop: its exit, output and errors when it ends by
    /// itself, more errors than are kept neither ending it nor failing it, more output than
    /// taken an error; past its limit or told to stop, it and what it started are ended.
    #[test]
    fn a_program_runs_until_it_ends_or_is_stopped() {
        let stop = AtomicBool::new(false);
        let long = Duration::from_secs(60);
        let sh = |script: &str, limit: Duration, most: u64| {
            run_until(Command::new("sh").args(["-c", script]), limit, &stop, most)
        };
        let r = sh("echo said; echo why >&2; exit 3", long, 100).unwrap();
        assert_eq!(
            (r.status.code(), r.out.as_slice(), r.err.trim()),
            (Some(3), &b"said\n"[..], "why")
        );
        let many = "i=0; while [ $i -lt 20000 ]; do echo 12345678 >&2; i=$((i+1)); done; echo end";
        let r = sh(many, long, 1000).unwrap();
        assert!(r.status.success() && r.out == b"end\n" && r.err.len() == 1000);
        let e = sh("while :; do echo more || exit; done", long, 1000).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        let t = Instant::now();
        let e = sh("sleep 30", Duration::from_millis(200), 100).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        stop.store(true, Ordering::Relaxed);
        let e = sh("sleep 30 & wait", long, 100).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    /// A tool gets none of IDN's secrets from this program's environment, but one set on it.
    #[test]
    fn a_tool_gets_no_secret_it_wasnt_given() {
        // SAFETY: test-only; this name is read by no other test here.
        unsafe { std::env::set_var("IDN_DDNS_TOKEN", "inherited") };
        let mut c = Command::new("sh");
        c.args(["-c", "echo \"$IDN_DDNS_TOKEN|$IDN_TUNNEL_TOKEN\""])
            .env("IDN_TUNNEL_TOKEN", "given");
        let o = c.output_within(Duration::from_secs(20)).unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "|given");
    }

    /// A tool run gently runs at the lowest priority (what it starts too).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_gentle_tool_runs_low() {
        let mut c = Command::new("sh");
        c.args(["-c", "nice"]);
        gently(&mut c);
        let o = c.output_within(Duration::from_secs(5)).unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "19");
    }

    /// A timeout stops what the tool started too, and a program left holding its output
    /// doesn't hold the answer.
    #[test]
    fn its_children_go_with_it_and_dont_hold_the_answer() {
        let mark = std::env::temp_dir().join(format!("idn-cmd-{}", std::process::id()));
        let _ = std::fs::remove_file(&mark);
        let script = format!("(sleep 1; touch {}) & sleep 10", mark.display());
        let e = Command::new("sh")
            .args(["-c", &script])
            .output_within(Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!mark.exists(), "the tool's child outlived the timeout");
        // Given its input, and no more taken than asked.
        let o = Command::new("cat").output_given(b"in", Duration::from_secs(30), 2);
        assert_eq!(o.unwrap().stdout, b"in");
        let e = Command::new("sh")
            .args(["-c", "while :; do echo more || exit; done"])
            .output_given(b"", Duration::from_secs(30), 1000)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        // The tool ends at once; a child it left keeps its output open for 10 s.
        let t = Instant::now();
        let o = Command::new("sh")
            .args(["-c", "echo hi; sleep 10 &"])
            .output_within(Duration::from_secs(30))
            .unwrap();
        assert_eq!(o.stdout, b"hi\n");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }
}
