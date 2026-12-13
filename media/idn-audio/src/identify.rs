//! What `idn-audio send` and `recv` do when asked to identify themselves (`identify/1`,
//! spec/extensions/idn-extensions.md §E.29; a desk asks, idn-mixer §M.30): a line in the
//! log, the LED named by `--identify-led` blinking (Linux; its trigger put back after),
//! the machine's name on its screens (the display service, when it runs), and, only when
//! the request asks for the tone and this device plays sound, three short beeps on its
//! outputs. One blink, one screens request and one set of beeps at a time: a request
//! while they run lengthens the blink and adds no beeps. A program takes part only when
//! it opts in (`identify` in its input's, output's or router's configuration); it then
//! announces `identify/1`.
//!
//! An LED two programs on the machine both name (`send` and `recv` on one box) has one
//! owner at a time: a blink holds an exclusive lock on a file of the LED's own (in
//! `$XDG_RUNTIME_DIR`, `/run/user/<uid>`, else the temporary folder) from saving the LED's
//! trigger to putting it back; a program that can't take it skips its blink, the other
//! blinking.
//! (Each saving and putting back on its own left the LED dark: one saved the other's
//! blink as the LED's state.)

use crate::LaneMaker;
use idn_common::sync::LockOk as _;
use idn_open_protocol::ext::Identify;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How an asked device shows where it is; one per program.
#[derive(Clone)]
pub struct Identifier {
    /// The LED to blink (Linux; elsewhere none).
    led: Option<Arc<Led>>,
    /// The LED put back on Ctrl+C or a service stop, while the identifier lives.
    _hook: Option<Arc<idn_open_protocol::shutdown::Registration>>,
    /// Beeps playing now: a request meanwhile adds none.
    beeping: Arc<AtomicBool>,
    /// False where the outputs aren't a room's (`mic`'s virtual microphone): never beeps.
    tone: bool,
    /// Until when the screens show the machine's name, and whether a request to the
    /// display service is on its way: one at a time, not a thread per request.
    screens: Arc<Mutex<Screens>>,
}

/// The screens' request ([`Identifier::act`]).
#[derive(Default)]
struct Screens {
    until: Option<Instant>,
    sending: bool,
}

/// The LED's half period by default: about 4 blinks a second.
pub const BLINK_MS: u64 = 125;
/// `--identify-blink-ms` is held within these.
pub const BLINK_MS_RANGE: std::ops::RangeInclusive<u64> = 20..=5000;

/// The beeps' lane holds this much, whatever the device's latency: they are paced by a
/// timer in 10 ms blocks, which a receiver at 2 ms (`--ultra-low`) can't absorb (the
/// beeps broke up). Twice the block and more: a late wake-up still finds sound queued.
pub const BEEP_LATENCY_MS: u32 = 40;

/// `--identify-led`'s NAME checked: a name under `/sys/class/leds`, not a path.
pub fn led_name(name: String) -> Result<String, String> {
    if name.contains('/') || name.contains('\\') || name.contains("..") || name.trim() == "." {
        return Err(format!(
            "--identify-led: {name:?} is not a LED's name (one name under /sys/class/leds, no '/', '..' or '.')"
        ));
    }
    Ok(name)
}

impl Identifier {
    /// With the LED `led` (`--identify-led`, checked by [`led_name`]), blinking `blink_ms`
    /// on, `blink_ms` off.
    pub fn new(led: Option<String>, blink_ms: u64) -> Identifier {
        let led = led
            .filter(|l| cfg!(target_os = "linux") && !l.trim().is_empty())
            .map(|l| {
                Arc::new(Led {
                    name: l.trim().to_owned(),
                    dir: PathBuf::from("/sys/class/leds").join(l.trim()),
                    half: Duration::from_millis(
                        blink_ms.clamp(*BLINK_MS_RANGE.start(), *BLINK_MS_RANGE.end()),
                    ),
                    blink: Mutex::default(),
                    saved: Mutex::default(),
                })
            });
        let hook = led
            .clone()
            .map(|l| Arc::new(idn_open_protocol::shutdown::register(move || l.stop())));
        Identifier {
            led,
            _hook: hook,
            beeping: Arc::default(),
            tone: true,
            screens: Arc::default(),
        }
    }

    /// One that never beeps, whatever a request asks (`mic`: its outputs are a virtual
    /// microphone, not a room).
    pub fn without_tone(mut self) -> Identifier {
        self.tone = false;
        self
    }

    /// Asked by `from` (a source or a receiver, by name): shows where this device is for
    /// the request's seconds; beeps on the first `outputs` of `sound`'s device (`(maker,
    /// outputs)`) when the request asks for the tone (`None`: this device plays no sound,
    /// so never).
    pub fn act(&self, from: &str, i: Identify, sound: Option<(&LaneMaker, u16)>) {
        let sound = sound.filter(|_| self.tone);
        println!(
            "asked to identify this device by {from}: {} s{}",
            i.seconds,
            match (i.tone, sound.is_some()) {
                (true, true) => ", with the tone",
                (true, false) => " (no tone: it plays no sound)",
                _ => "",
            }
        );
        if let Some(led) = &self.led {
            led.blink_until(Instant::now() + Duration::from_secs(i.seconds.into()));
        }
        self.show_on_screens(u64::from(i.seconds));
        if i.tone
            && let Some((m, outputs)) = sound
            && !self.beeping.swap(true, Ordering::AcqRel)
        {
            let (m, beeping) = (m.clone(), self.beeping.clone());
            let spawned = std::thread::Builder::new()
                .name("idn-identify-tone".into())
                .spawn(move || {
                    beeps(&m, outputs);
                    beeping.store(false, Ordering::Release);
                });
            if spawned.is_err() {
                self.beeping.store(false, Ordering::Release);
            }
        }
    }

    /// The machine's name on its screens for `secs` (the display service, if it runs): a
    /// request while one is on its way, or within what the screens show already, adds
    /// none.
    fn show_on_screens(&self, secs: u64) {
        let end = Instant::now() + Duration::from_secs(secs);
        {
            let mut s = self.screens.lock_ok();
            if s.sending || s.until.is_some_and(|u| u >= end) {
                return;
            }
            s.sending = true;
            s.until = Some(end);
        }
        let screens = self.screens.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-identify-screens".into())
            .spawn(move || {
                idn_common::screens::identify(secs);
                screens.lock_ok().sending = false;
            });
        if spawned.is_err() {
            *self.screens.lock_ok() = Screens::default();
        }
    }

    /// The LED put back as it was, if it is blinking (the program ending). Best effort.
    pub fn stop(&self) {
        if let Some(led) = &self.led {
            led.stop();
        }
    }
}

/// The LED `--identify-led` names, and its blink.
struct Led {
    /// `NAME`, for its lock file.
    name: String,
    /// `/sys/class/leds/<NAME>`.
    dir: PathBuf,
    /// The half period: on this long, then off this long.
    half: Duration,
    blink: Mutex<Blink>,
    /// How it was before the blink, while one runs; taken by whoever puts it back. Held
    /// across each of the blink's writes, so none lands after it is put back.
    saved: Mutex<Option<Saved>>,
}

/// A blink: until when (a newer request lengthens it), and whether its thread runs (it
/// clears that only once the LED is put back).
#[derive(Default)]
struct Blink {
    until: Option<Instant>,
    running: bool,
}

/// The LED before a blink: its trigger (the selected one, `[in brackets]` in `trigger`)
/// and brightness. Writing a brightness of 0 removes the trigger, so both go back.
struct Saved {
    trigger: Option<String>,
    brightness: Option<String>,
}

/// The selected trigger in a `trigger` file's text (`none [mmc0] heartbeat` → `mmc0`).
fn selected_trigger(text: &str) -> Option<String> {
    text.split_whitespace()
        .find_map(|t| t.strip_prefix('[')?.strip_suffix(']'))
        .map(str::to_owned)
}

impl Led {
    fn read(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(file))
            .ok()
            .map(|s| s.trim().to_owned())
    }

    /// Blinking until at least `end`: a blink running is lengthened, else one starts.
    fn blink_until(self: &Arc<Self>, end: Instant) {
        {
            let mut b = self.blink.lock_ok();
            b.until = Some(b.until.map_or(end, |u| u.max(end)));
            if b.running {
                return;
            }
            b.running = true;
        }
        let led = self.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-identify-led".into())
            .spawn(move || led.run());
        if spawned.is_err() {
            *self.blink.lock_ok() = Blink::default();
        }
    }

    /// The LED's lock, taken for a blink: `None` when another program holds it (it is
    /// blinking the LED). Without a lock file (none can be made), the blink goes ahead.
    fn lock(&self) -> Option<Option<std::fs::File>> {
        let Some(path) = lock_path(&self.name) else {
            return Some(None);
        };
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            // Another account's in a shared folder: locked read-only (a lock needs no
            // writing).
            .or_else(|_| std::fs::File::open(&path));
        let Ok(f) = f else {
            return Some(None);
        };
        match f.try_lock() {
            Ok(()) => Some(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(std::fs::TryLockError::Error(_)) => Some(None),
        }
    }

    /// The blink's thread: takes the LED's lock, saves the LED, blinks it until `until`,
    /// puts it back; again if a request came meanwhile. Another program blinking it: no
    /// blink (the lock goes with the file, when this returns).
    fn run(&self) {
        let Some(_lock) = self.lock() else {
            println!(
                "--identify-led: {} is blinking for another program: not blinked again",
                self.name
            );
            *self.blink.lock_ok() = Blink::default();
            return;
        };
        loop {
            {
                let mut saved = self.saved.lock_ok();
                *saved = Some(Saved {
                    trigger: self.read("trigger").and_then(|t| selected_trigger(&t)),
                    brightness: self.read("brightness"),
                });
                let _ = std::fs::write(self.dir.join("trigger"), "none");
            }
            let on = self
                .read("max_brightness")
                .filter(|m| !m.is_empty() && m != "0")
                .unwrap_or_else(|| "1".into());
            let path = self.dir.join("brightness");
            let mut lit = false;
            let mut failed = false;
            while self
                .blink
                .lock_ok()
                .until
                .is_some_and(|u| Instant::now() < u)
            {
                lit = !lit;
                {
                    let saved = self.saved.lock_ok();
                    // Put back already: the program is ending.
                    if saved.is_none() {
                        break;
                    }
                    if let Err(e) = std::fs::write(&path, if lit { on.as_str() } else { "0" }) {
                        println!("--identify-led: {}: {e}", path.display());
                        failed = true;
                        break;
                    }
                }
                std::thread::sleep(self.half);
            }
            self.restore();
            let mut b = self.blink.lock_ok();
            // A request just as it ended: blinks on (a stop clears `until`, so not then).
            // Not after a failed write: it would fail again at once, round and round (bug
            // run 2026-12: no root, or no such LED).
            if !failed && b.until.is_some_and(|u| Instant::now() < u) {
                continue;
            }
            *b = Blink::default();
            return;
        }
    }

    /// The blink ended now and the LED put back (the program ending).
    fn stop(&self) {
        self.blink.lock_ok().until = None;
        self.restore();
    }

    /// The LED as it was before the blink, if a blink saved it: its trigger, and its
    /// brightness when it had none.
    fn restore(&self) {
        let Some(s) = self.saved.lock_ok().take() else {
            return;
        };
        match s.trigger.as_deref() {
            Some(t) if t != "none" => {
                let _ = std::fs::write(self.dir.join("trigger"), t);
            }
            _ => {
                if let Some(b) = &s.brightness {
                    let _ = std::fs::write(self.dir.join("brightness"), b);
                }
            }
        }
    }
}

/// The lock file for LED `name`: in the runtime folder (`idn_common::paths::runtime_dir`:
/// `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`), else the temporary folder; `None` where it
/// can't be made safely (a link there).
fn lock_path(name: &str) -> Option<PathBuf> {
    let dir = idn_common::paths::runtime_dir_or_temp();
    let path = dir.join(lock_file_name(name));
    // Not through a link (another account's, in a shared folder).
    match std::fs::symlink_metadata(&path) {
        Ok(m) if !m.file_type().is_file() => None,
        _ => Some(path),
    }
}

/// `idn-identify-led-<NAME>.lock`.
fn lock_file_name(name: &str) -> String {
    format!("idn-identify-led-{name}.lock")
}

/// The beeps' rate, and each beep and each gap, in samples at it (150 ms).
const RATE: u32 = 48_000;
const BEEP: usize = 7_200;
/// −20 dBFS.
const LEVEL: f32 = 0.1;
/// Each beep fades in and out over this many samples (5 ms), so it doesn't click.
const FADE: usize = 240;

/// One sample of the three beeps, `k` samples from their start; 0 after them.
fn beep_sample(k: usize) -> f32 {
    let (beep, at) = (k / (2 * BEEP), k % (2 * BEEP));
    if beep >= 3 || at >= BEEP {
        return 0.0;
    }
    let edge = at.min(BEEP - 1 - at);
    let gain = if edge < FADE {
        edge as f32 / FADE as f32
    } else {
        1.0
    };
    let t = k as f32 / RATE as f32;
    LEVEL * gain * (std::f32::consts::TAU * 1000.0 * t).sin()
}

/// Three short 1 kHz beeps at −20 dBFS on the device's first `outputs` outputs (the
/// receiver's channels), through a lane of their own mixed with what plays; paced in
/// 10 ms blocks as a source sends them, the lane holding [`BEEP_LATENCY_MS`] whatever
/// the device's latency. The mixer adds lanes as they are: sound near full scale under
/// the beeps clips at the device for their 0.75 s.
fn beeps(maker: &LaneMaker, outputs: u16) {
    const BLOCK: usize = 480;
    let outputs = outputs.clamp(1, maker.device_channels().max(1));
    let map: Vec<(usize, u16)> = (0..outputs).map(|c| (0, c)).collect();
    let lane = maker.lane_at(BEEP_LATENCY_MS);
    let total = 6 * BEEP;
    let mut block = vec![vec![0f32; BLOCK]];
    let start = Instant::now();
    let mut n = 0;
    while n < total {
        for (i, s) in block[0].iter_mut().enumerate() {
            *s = beep_sample(n + i);
        }
        lane.push(RATE, &block, &map);
        n += BLOCK;
        let due = start + Duration::from_micros(n as u64 * 1_000_000 / u64::from(RATE));
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    // What the lane holds and the device after it played out before the lane goes (and
    // before another set of beeps may start).
    std::thread::sleep(lane.latency() + Duration::from_millis(20));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_beeps_with_gaps_and_soft_edges() {
        let peak =
            |from: usize, to: usize| (from..to).map(|k| beep_sample(k).abs()).fold(0.0, f32::max);
        for b in 0..3 {
            let at = b * 2 * BEEP;
            assert!(peak(at + FADE, at + BEEP - FADE) > 0.099, "beep {b}");
            assert_eq!(peak(at + BEEP, at + 2 * BEEP), 0.0, "gap {b}");
        }
        assert_eq!(peak(6 * BEEP, 7 * BEEP), 0.0);
        assert!(beep_sample(0).abs() < 1e-6 && beep_sample(1).abs() < 0.001);
        assert!(peak(0, 8 * BEEP) <= LEVEL);
    }

    #[test]
    fn led_names_are_names_not_paths() {
        assert_eq!(
            led_name("input3::capslock".into()),
            Ok("input3::capslock".into())
        );
        assert_eq!(led_name("ACT".into()), Ok("ACT".into()));
        for bad in ["../../power/state", "a/b", "..", "x..y", "/etc", ".", " . "] {
            assert!(led_name(bad.into()).is_err(), "{bad}");
        }
    }

    #[test]
    fn beeps_come_in_blocks_their_lane_absorbs() {
        // 10 ms blocks: no larger than half the lane's latency.
        const { assert!(2 * 480 * 1000 / RATE <= BEEP_LATENCY_MS) };
    }

    #[test]
    fn the_blink_is_held_within_its_range() {
        let half = |ms| {
            Identifier::new(Some("x".into()), ms)
                .led
                .map(|l| l.half.as_millis() as u64)
        };
        if cfg!(target_os = "linux") {
            assert_eq!(half(0), Some(20));
            assert_eq!(half(125), Some(125));
            assert_eq!(half(u64::MAX), Some(5000));
        } else {
            assert_eq!(half(125), None);
        }
    }

    #[test]
    fn one_program_blinks_an_led_at_a_time() {
        let name = format!("idn-test-{}", std::process::id());
        let led = |n: &str| Led {
            name: n.to_owned(),
            dir: PathBuf::new(),
            half: Duration::from_millis(BLINK_MS),
            blink: Mutex::default(),
            saved: Mutex::default(),
        };
        let (a, b) = (led(&name), led(&name));
        let held = a.lock().expect("free");
        if held.is_some() {
            // Another program (another open of the file) can't take it meanwhile.
            assert!(b.lock().is_none());
            drop(held);
            assert!(b.lock().is_some());
        }
        if let Some(p) = lock_path(&name) {
            let _ = std::fs::remove_file(p);
        }
        assert_eq!(lock_file_name("ACT"), "idn-identify-led-ACT.lock");
    }

    /// An LED that can't be written (no root, no such LED): the blink ends at the first
    /// failed write, not tried again and again until the request's time is up.
    #[test]
    fn an_led_that_cant_be_written_stops_the_blink() {
        let name = format!("idn-test-nowrite-{}", std::process::id());
        let led = Led {
            name: name.clone(),
            dir: std::env::temp_dir().join(format!("{name}-missing")),
            half: Duration::from_millis(50),
            blink: Mutex::default(),
            saved: Mutex::default(),
        };
        *led.blink.lock_ok() = Blink {
            until: Some(Instant::now() + Duration::from_secs(3)),
            running: true,
        };
        let t0 = Instant::now();
        led.run();
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        let b = led.blink.lock_ok();
        assert!(b.until.is_none() && !b.running);
        if let Some(p) = lock_path(&name) {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn the_selected_trigger_is_in_brackets() {
        assert_eq!(
            selected_trigger("none kbd-capslock [mmc0] heartbeat\n").as_deref(),
            Some("mmc0")
        );
        assert_eq!(selected_trigger("[none] mmc0").as_deref(), Some("none"));
        assert_eq!(selected_trigger("none mmc0"), None);
    }
}
