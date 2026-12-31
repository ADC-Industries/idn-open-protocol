//! `idn-codec clip-player` as the switcher runs it (idn-switcher.md §S.18): told what to
//! play on its standard input, saying how it is doing on its standard output, its pictures
//! at a port of this machine; killed, the next one takes its place there.

use crate::common;
use common::free_port;

use idn_common::sync::LockOk as _;
use idn_common::testing::{TempDir, skip, wait_until};
use idn_ffmpeg::player::{CLIP_PLAYER, Command, FilePlay, PlayerState, Report};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::link::LinkConfig;
use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WITHIN: Duration = Duration::from_secs(20);

/// The program running, and every line it said.
struct Player {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Player {
    /// Started for `port`; `None`: it can't run here (said as skipped).
    fn start(port: u16) -> Option<Player> {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_idn-codec"));
        c.args([CLIP_PLAYER, "--name", "Clip", "--port", &port.to_string()]);
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = match c.stderr(Stdio::null()).spawn() {
            Ok(child) => child,
            Err(e) => {
                skip("programs", format!("idn-codec: {e}"));
                return None;
            }
        };
        let out = child.stdout.take().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let to = lines.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                to.lock_ok().push(l);
            }
        });
        let mut p = Player { child, lines };
        let mut ended = None;
        let here = wait_until(WITHIN, || {
            ended = p.child.try_wait().ok().flatten();
            ended.is_some() || p.said(|r| *r == Report::Hello)
        });
        // (What the loader says of a library that isn't there.)
        if ended.is_some_and(|s| s.code() == Some(127)) {
            skip("programs", "idn-codec doesn't load here");
            return None;
        }
        assert!(here && ended.is_none(), "it says it is there: {ended:?}");
        Some(p)
    }

    fn tell(&mut self, c: &Command) {
        let to = self.child.stdin.as_mut().unwrap();
        writeln!(to, "{}", c.line()).unwrap();
    }

    /// Whether it said what `is` looks for.
    fn said(&self, is: impl Fn(&Report) -> bool) -> bool {
        let lines = self.lines.lock_ok();
        lines
            .iter()
            .filter_map(|l| Report::from_line(l))
            .any(|r| is(&r))
    }

    fn says(&self, what: &str, is: impl Fn(&Report) -> bool) {
        assert!(
            wait_until(WITHIN, || self.said(&is)),
            "{what}: {:?}",
            self.lines.lock_ok().last()
        );
    }

    fn is(&self, state: PlayerState) {
        let is = |r: &Report| matches!(r, Report::File(s) if s.state == state);
        self.says(&format!("{state:?}"), is);
    }
}

/// The pictures that come within a second, once the first is there.
fn pictures(rx: &Input) -> usize {
    let end = Instant::now() + WITHIN;
    let mut first: Option<Instant> = None;
    let mut n = 0;
    while first.map_or(Instant::now() < end, |t| {
        t.elapsed() < Duration::from_secs(1)
    }) {
        if let Some(InputEvent::Video(_)) = rx.recv(Duration::from_millis(20)) {
            first.get_or_insert_with(Instant::now);
            n += 1;
        }
    }
    n
}

/// A file that isn't there is refused without its path in what is said; one that is there is
/// opened, plays, pauses and ends as told. A player killed while it plays leaves the input
/// open, and the next one at its port brings the pictures back. Its input closed, it ends.
#[test]
fn a_clip_in_a_program_of_its_own() {
    let dir = TempDir::new("clip-player");
    // Two seconds of grey, uncompressed.
    let (w, h) = (64usize, 32usize);
    let mut clip = format!("YUV4MPEG2 W{w} H{h} F25:1 Ip A1:1 C420mpeg2\n").into_bytes();
    for _ in 0..50 {
        clip.extend(b"FRAME\n");
        clip.extend([128u8].repeat(w * h * 3 / 2));
    }
    let path = dir.join("clip.y4m");
    std::fs::write(&path, clip).unwrap();
    let path = path.to_string_lossy().into_owned();
    let port = free_port();
    let Some(mut p) = Player::start(port) else {
        return;
    };
    p.tell(&Command::File {
        path: dir.join("not-there.mp4").to_string_lossy().into_owned(),
        play: None,
    });
    p.says("refused", |r| matches!(r, Report::Refused { .. }));
    let told_path = p.lines.lock_ok().iter().any(|l| l.contains("not-there"));
    assert!(!told_path, "{:?}", p.lines.lock_ok());
    p.tell(&Command::File {
        path: path.clone(),
        play: None,
    });
    p.says(
        "open",
        |r| matches!(r, Report::Opened { picture } if picture.as_millis() == 40),
    );
    let looped = FilePlay {
        looped: true,
        ..Default::default()
    };
    p.tell(&Command::Play(looped.clone()));
    let rx = Input::open(InputConfig {
        link: Some(LinkConfig::ephemeral()),
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap();
    let n = pictures(&rx);
    assert!(n >= 15, "{n} pictures in a second");
    p.is(PlayerState::Playing);
    p.tell(&Command::Pause);
    p.is(PlayerState::Paused);
    // Paused it has nothing new to say, and says that it is alive.
    let alive = |p: &Player| {
        let lines = p.lines.lock_ok();
        let said = lines.iter().filter_map(|l| Report::from_line(l));
        said.filter(|r| *r == Report::Alive).count()
    };
    let was = alive(&p);
    let more = wait_until(WITHIN, || alive(&p) >= was + 2);
    assert!(more, "alive while paused");
    // Killed, as by a file that crashes it.
    drop(p);
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end {
        let _ = rx.recv(Duration::from_millis(20));
    }
    let Some(mut p) = Player::start(port) else {
        return;
    };
    // (In software, as the last try of a file that ends its players.)
    p.tell(&Command::File {
        path: path.clone(),
        play: Some(FilePlay {
            software: true,
            ..looped
        }),
    });
    let n = pictures(&rx);
    assert!(n >= 15, "{n} pictures in a second from the next player");
    // Once through: at its end it says so.
    p.tell(&Command::File {
        path,
        play: Some(FilePlay::default()),
    });
    p.is(PlayerState::Ended);
    drop(p.child.stdin.take());
    let ended = wait_until(WITHIN, || matches!(p.child.try_wait(), Ok(Some(_))));
    assert!(ended, "it ends with its input");
}
