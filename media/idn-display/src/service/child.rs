//! The screens' processes: `idn-display --commands --screen NAME` (this program, or the
//! host's program that runs it), spoken to by JSON lines on their standard input and
//! output; the screens listed by `idn-display --list-screens`.

use super::{ChildLink, Driver};
use crate::proto::{FromChild, ScreenInfo, ToChild};
use idn_common::cmd::RunWithin as _;
use idn_common::paths::Helper;
use idn_common::sync::LockOk as _;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

/// `idn-display` itself.
pub struct Programs {
    /// How it is started: this program, or the host's program that runs IDN's helpers
    /// (with the helper's name before its arguments).
    exe: Helper,
    /// No desktop (Linux, §D.8.9): the cards, held by the service, each screen's process
    /// handed a lease of its connector.
    #[cfg(target_os = "linux")]
    kms: Mutex<Option<crate::kms::Lessor>>,
    /// A desktop's screens were listed since this service started: the cards are the
    /// desktop's then, also while it is away for a moment (it couldn't come back to cards
    /// held here).
    #[cfg(target_os = "linux")]
    desktop: AtomicBool,
    /// One HDMI-CEC conversation at a time (a command's, and the power and sound asked).
    #[cfg(target_os = "linux")]
    cec: Mutex<()>,
}

impl Programs {
    /// This program (the service is `idn-display --service`); in a host's program that
    /// runs IDN's helpers, that program with the helper's name
    /// ([`idn_common::paths::helper`]).
    pub fn next_to_me() -> Programs {
        let mut exe = idn_common::paths::helper("idn-display");
        if exe.before.is_empty() {
            exe.program = std::env::current_exe().unwrap_or_else(|_| "idn-display".into());
        }
        Programs {
            exe,
            #[cfg(target_os = "linux")]
            kms: Mutex::new(None),
            #[cfg(target_os = "linux")]
            desktop: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            cec: Mutex::new(()),
        }
    }
}

/// The screens of `idn-display --list-screens`'s JSON.
pub fn parse_list(v: &serde_json::Value) -> Vec<ScreenInfo> {
    v["screens"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| ScreenInfo {
            name: s["name"].as_str().unwrap_or_default().to_owned(),
            width: s["width"].as_u64().unwrap_or(0) as u32,
            height: s["height"].as_u64().unwrap_or(0) as u32,
            refresh_hz: s["refresh_mhz"]
                .as_f64()
                .map_or(0.0, |m| (m / 10.0).round() / 100.0),
            x: s["x"].as_i64().unwrap_or(0) as i32,
            y: s["y"].as_i64().unwrap_or(0) as i32,
            modes: serde_json::from_value(s["modes"].clone()).unwrap_or_default(),
        })
        // A screen without a name is found by its number only: named by it.
        .enumerate()
        .map(|(k, mut s)| {
            if s.name.is_empty() {
                s.name = format!("{}", k + 1);
            }
            s
        })
        .collect()
}

impl Driver for Programs {
    fn list(&self) -> Result<Vec<ScreenInfo>, String> {
        #[cfg(target_os = "linux")]
        if let Some(k) = self.kms.lock_ok().as_mut() {
            return k.list();
        }
        let out = self
            .exe
            .command()
            .arg("--list-screens")
            .stderr(Stdio::null())
            .output_within(std::time::Duration::from_secs(10))
            .map_err(|e| format!("{}: {e}", self.exe.program.display()))?;
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .map_err(|_| "idn-display listed no screens".to_owned())?;
        let l = parse_list(&v);
        if l.is_empty() && v.get("kms").is_some() {
            // No desktop: the screens driven directly, the cards held from now on.
            #[cfg(target_os = "linux")]
            {
                if self.desktop.load(Ordering::Relaxed) {
                    return Err(
                        "the desktop is gone (to drive the screens without one, start \
                                the display service again)"
                            .into(),
                    );
                }
                let mut k = crate::kms::Lessor::open()
                    .map_err(|e| format!("no desktop on this computer, and {e}"))?;
                idn_common::err_line!(
                    "idn-display: no desktop: the screens are driven directly (KMS)"
                );
                let l = k.list()?;
                *self.kms.lock_ok() = Some(k);
                return Ok(l);
            }
            #[cfg(not(target_os = "linux"))]
            return Err("no desktop on this computer".into());
        }
        #[cfg(target_os = "linux")]
        if !l.is_empty() {
            self.desktop.store(true, Ordering::Relaxed);
        }
        Ok(l)
    }

    fn sound_cards(&self) -> Option<Vec<serde_json::Value>> {
        let l = idn_audio::devices_known().ok()?;
        Some(
            l.into_iter()
                .filter_map(|d| {
                    let o = d.output.as_ref()?;
                    Some(serde_json::json!({
                        "name": d.name,
                        "id": d.id,
                        "default": d.default_output,
                        "channels": o.channels,
                    }))
                })
                .collect(),
        )
    }

    #[cfg(target_os = "linux")]
    fn tv(&self, at: &super::TvAt, ask: super::TvAsk) -> Option<Result<(), String>> {
        crate::cec::command(at, &self.cec, |b| crate::cec::ask(b, ask))
    }

    #[cfg(target_os = "linux")]
    fn tv_volume(&self, at: &super::TvAt, up: bool, steps: u32) -> Option<Result<(), String>> {
        crate::cec::command(at, &self.cec, |b| idn_cec::volume(b, up, steps))
    }

    #[cfg(target_os = "linux")]
    fn tv_mute(&self, at: &super::TvAt, muted: Option<bool>) -> Option<Result<(), String>> {
        crate::cec::command(at, &self.cec, |b| idn_cec::mute(b, muted).map(|_| ()))
    }

    #[cfg(target_os = "linux")]
    fn tv_seen(&self, at: &super::TvAt) -> Option<super::TvSeen> {
        crate::cec::seen(at, &self.cec)
    }

    fn start(&self, screen: &ScreenInfo) -> Result<Box<dyn ChildLink>, String> {
        let mut cmd = self.exe.command();
        cmd.arg("--commands")
            .arg("--screen")
            .arg(&screen.name)
            .arg("--name")
            .arg(format!("Display {}", screen.name))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // No desktop: its connector's lease, open in the process at the same number (only
        // that process gets it; the service's copy is closed once it has started).
        #[cfg(target_os = "linux")]
        let _lease = match self.kms.lock_ok().as_mut() {
            Some(k) => {
                use std::os::fd::AsRawFd as _;
                use std::os::unix::process::CommandExt as _;
                let fd = k.lease(&screen.name)?;
                let raw = fd.as_raw_fd();
                cmd.arg("--drm-fd").arg(raw.to_string());
                // SAFETY: only fcntl (async-signal-safe) between fork and exec.
                unsafe {
                    cmd.pre_exec(move || {
                        let fl = libc::fcntl(raw, libc::F_GETFD);
                        if fl < 0 || libc::fcntl(raw, libc::F_SETFD, fl & !libc::FD_CLOEXEC) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                Some(fd)
            }
            None => None,
        };
        // Ends with this program however it ends.
        let mut child = idn_common::supervisor::spawn_owned(&mut cmd)
            .map_err(|e| format!("{}: {e}", self.exe.program.display()))?;
        let stdin = child.stdin.take();
        let (tx, rx) = channel();
        if let Some(out) = child.stdout.take() {
            std::thread::spawn(move || {
                read_lines(BufReader::new(out), |line| {
                    match serde_json::from_str::<FromChild>(line) {
                        Ok(m) => tx.send(m).is_ok(),
                        Err(_) => true,
                    }
                })
            });
        }
        let said = Arc::new(Mutex::new(String::new()));
        if let Some(err) = child.stderr.take() {
            let said = said.clone();
            let screen = screen.name.clone();
            // (The service's own error output: a Node that runs it has it in its log.)
            let status = move |line: &str| idn_common::err_line!("idn-display: {screen}: {line}");
            std::thread::spawn(move || read_said(BufReader::new(err), &said, status));
        }
        Ok(Box::new(Proc {
            child: Some(child),
            stdin,
            rx,
            said,
        }))
    }
}

/// Each line of a screen's process's output given to `line`, until the end or until it
/// says no (`false`). Read as bytes, each line made text however it is (a native library's
/// line that wasn't UTF-8 ended the reading: the process then blocked on a full pipe, or
/// its status stood still).
fn read_lines(mut r: impl BufRead, mut line: impl FnMut(&str) -> bool) {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&buf);
        if !line(text.trim_end_matches(['\n', '\r'])) {
            return;
        }
    }
}

/// What tells the line on a screen's delays (`IDN_SOUND_STATUS_FAST`, each second) from the
/// others: a part of [`Together::line`](crate::together::Together::line).
const STATUS: &str = " ms, pictures at ";

/// A screen's process's error output read to its end, its last `idn-display: ` line kept
/// in `said`. Its status lines, which come only where asked for, go to `status`: they say
/// nothing of why it ended.
fn read_said(r: impl BufRead, said: &Mutex<String>, status: impl Fn(&str)) {
    read_lines(r, |line| {
        match line.strip_prefix("idn-display: ") {
            Some(l) if l.contains(STATUS) => status(l),
            Some(l) => *said.lock_ok() = l.to_owned(),
            None => {}
        }
        true
    })
}

struct Proc {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Receiver<FromChild>,
    said: Arc<Mutex<String>>,
}

impl ChildLink for Proc {
    fn send(&mut self, m: &ToChild) -> Result<(), String> {
        let line = serde_json::to_string(m).map_err(|e| e.to_string())?;
        let w = self
            .stdin
            .as_mut()
            .ok_or("the screen's process has no input")?;
        writeln!(w, "{line}")
            .and_then(|_| w.flush())
            .map_err(|e| e.to_string())
    }

    fn recv(&mut self) -> Vec<FromChild> {
        self.rx.try_iter().collect()
    }

    fn ended(&mut self) -> Option<String> {
        let status = self.child.as_mut()?.try_wait().ok().flatten()?;
        let said = self.said.lock_ok().clone();
        Some(if said.is_empty() {
            format!("the screen's process ended ({status})")
        } else {
            format!("the screen's process ended ({status}); it last said: {said}")
        })
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // Its input closed: it ends the normal way; killed if it hasn't within a second
        // (waited for on a thread of its own: the service doesn't wait).
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            std::thread::spawn(move || {
                for _ in 0..10 {
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_screen_list_is_read() {
        let v = serde_json::json!({"screens": [
            {"screen": 1, "name": "DP-2", "width": 1920, "height": 1080, "refresh_mhz": 59940, "x": 0, "y": 0},
            {"screen": 2, "name": "", "width": 3840, "height": 2160, "refresh_mhz": 30000, "x": 1920, "y": 0}
        ]});
        let l = super::parse_list(&v);
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].name.as_str(), l[0].refresh_hz), ("DP-2", 59.94));
        assert_eq!((l[1].name.as_str(), l[1].x, l[1].width), ("2", 1920, 3840));
    }

    /// A status after a line that isn't UTF-8 is still heard; no more is read once nobody
    /// listens.
    #[test]
    fn the_output_is_read_past_a_bad_line() {
        let out: &[u8] = b"one\n\xff\xfe\r\nthree\nfour\n";
        let mut got = Vec::new();
        super::read_lines(out, |l| {
            got.push(l.to_owned());
            got.len() < 3
        });
        assert_eq!(got, ["one", "\u{fffd}\u{fffd}", "three"]);
    }

    /// The error output is read past a line that isn't UTF-8 (a driver's), to its end.
    #[test]
    fn the_error_output_is_read_past_a_bad_line() {
        let said = std::sync::Mutex::new(String::new());
        let out: &[u8] = b"idn-display: first\nGPU \xff\xfe says\r\nidn-display: last \xff\n";
        super::read_said(out, &said, |l| panic!("no status line: {l}"));
        assert_eq!(*said.lock().unwrap(), "last \u{fffd}");
    }

    /// The line on a screen's delays is passed on, and isn't what its process said last.
    #[test]
    fn a_status_line_is_passed_on() {
        let together = crate::together::Together::<()>::new(Default::default());
        let line = format!("BOOTH (Clip): {}", together.line());
        let out = format!("idn-display: no card\nidn-display: {line}\n");
        let said = std::sync::Mutex::new(String::new());
        let passed = std::cell::RefCell::new(Vec::new());
        super::read_said(out.as_bytes(), &said, |l| {
            passed.borrow_mut().push(l.to_owned())
        });
        assert_eq!(*passed.borrow(), [line]);
        assert_eq!(*said.lock().unwrap(), "no card");
    }

    /// A screen's process that is this shell script: its arguments come after it.
    #[cfg(target_os = "linux")]
    fn started(script: &str) -> Box<dyn super::ChildLink> {
        use super::Driver as _;
        let mut programs = super::Programs::next_to_me();
        programs.exe = idn_common::paths::Helper {
            program: "/bin/sh".into(),
            before: vec!["-c".into(), script.into(), "sh".into()],
            env: Vec::new(),
        };
        let screen = super::ScreenInfo {
            name: "DP-2".into(),
            ..Default::default()
        };
        programs.start(&screen).unwrap()
    }

    #[cfg(target_os = "linux")]
    const LONG: std::time::Duration = std::time::Duration::from_secs(20);

    /// A process that goes on after its input has closed is killed (a second later).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_screens_process_that_doesnt_end_is_killed() {
        use crate::proto::FromChild;
        // (`exec`: the process whose number it says is the one that stays.)
        let mut link =
            started(r#"printf '{"t":"thumbnail","id":%d}\n' $$; exec sleep 600 <&- >&- 2>&-"#);
        let mut said = Vec::new();
        idn_common::testing::wait_until(LONG, || {
            said.extend(link.recv());
            !said.is_empty()
        });
        let Some(FromChild::Thumbnail { id, .. }) = said.first() else {
            panic!("{said:?}");
        };
        let there = std::path::PathBuf::from(format!("/proc/{id}"));
        assert!(there.exists());
        assert_eq!(link.ended(), None);
        drop(link);
        idn_common::testing::wait_until(LONG, || !there.exists());
        assert!(!there.exists(), "it goes on");
    }

    /// A process is told which screen is its own and what to do, a line each, and has the
    /// time to end by itself once its input closes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_screens_process_ends_by_itself_once_its_input_closes() {
        use crate::proto::ToChild;
        let dir = idn_common::testing::TempDir::new("display-child");
        let (args, got) = (dir.join("args"), dir.join("got"));
        let mut link = started(&format!(
            "echo \"$*\" > '{}'; cat > '{got}.part'; mv '{got}.part' '{got}'",
            args.display(),
            got = got.display()
        ));
        for source in ["CAM (one)", "CAM (two)"] {
            let source = source.to_owned();
            link.send(&ToChild::Feed { source }).unwrap();
        }
        drop(link);
        idn_common::testing::wait_until(LONG, || got.exists());
        let lines = std::fs::read_to_string(&got).unwrap();
        let sources: Vec<serde_json::Value> = (lines.lines())
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["source"].clone())
            .collect();
        assert_eq!(sources, ["CAM (one)", "CAM (two)"]);
        assert_eq!(
            std::fs::read_to_string(&args).unwrap().trim(),
            "--commands --screen DP-2 --name Display DP-2"
        );
    }

    /// A process that ended is told with how it ended and what it said last.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_screens_process_that_ended_is_told_with_its_last_words() {
        let mut link = started("echo 'idn-display: no such screen' >&2; exit 3");
        let mut why = String::new();
        // (Its words are read on a thread of their own: a moment after its end, perhaps.)
        idn_common::testing::wait_until(LONG, || {
            why = link.ended().unwrap_or_default();
            why.contains("it last said")
        });
        assert!(why.contains("exit status: 3"), "{why}");
        assert!(why.ends_with("it last said: no such screen"), "{why}");
    }
}
