//! What the display asks the sender for, and whether the device keeps up with it. The
//! sender is always asked for no more than the screen's size; a device that falls behind
//! (pictures shown fewer than received, late, its decoder's input overflowing or growing)
//! is asked for less, one step at a time down a ladder (2160p60, 2160p30, 1080p60,
//! 1080p30), and remembers where it got to. It never steps back up by itself: only when
//! asked (the setting written again as `auto`, a reset) or after a system update. Pure:
//! the player feeds it counters and applies what it says; no Android calls here.

use idn_display_proto::proto::PictureLimit;
use idn_display_proto::view::View;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How the device's keeping up is judged.
#[derive(Debug, Clone, PartialEq)]
pub struct KeepUpSettings {
    /// Nothing is judged this long after a (re)start or a step: the decoder starting and
    /// the sender's new encoder settle first.
    pub settle: Duration,
    /// Each judgement covers this long.
    pub window: Duration,
    /// A window is behind when fewer than this share of the pictures received were
    /// shown,
    pub min_shown: f64,
    /// or at least this share came too late to show,
    pub max_late: f64,
    /// or the decoder's input overflowed, or the access units waiting for it grew by
    /// more than this many.
    pub max_growth: u64,
    /// Windows with fewer pictures than this don't count (a feed hardly sending).
    pub min_pictures: u64,
    /// This many behind windows in a row: one step down.
    pub behind_windows: u32,
    /// The steps, most first; each no taller than the one before.
    pub steps: Vec<PictureLimit>,
}

impl Default for KeepUpSettings {
    fn default() -> Self {
        KeepUpSettings {
            settle: Duration::from_secs(3),
            window: Duration::from_secs(10),
            min_shown: 0.95,
            max_late: 0.02,
            max_growth: 30,
            min_pictures: 20,
            behind_windows: 2,
            steps: vec![
                PictureLimit::new(2160, 60),
                PictureLimit::new(2160, 30),
                PictureLimit::new(1080, 60),
                PictureLimit::new(1080, 30),
            ],
        }
    }
}

/// The counters a judgement is made from, each counted since the player started (a
/// window takes the difference): pictures received and shown, dropped as late, the
/// decoder's input overflowing, and the network's trouble (losses, reconnects); and the
/// access units waiting for the decoder now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sample {
    pub received: u64,
    pub shown: u64,
    pub late: u64,
    pub overflows: u64,
    pub net_trouble: u64,
    pub waiting: u64,
}

/// What the decoder says of its load (`VideoOut::load`): pictures it dropped as late,
/// times its input overflowed (counted since it started), access units waiting for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecoderLoad {
    pub late: u64,
    pub overflows: u64,
    pub waiting: u64,
}

/// The judge: windows of counters, and behind windows in a row.
#[derive(Debug, Clone)]
pub struct KeepUp {
    settings: KeepUpSettings,
    /// Nothing judged before this.
    settled_at: Instant,
    /// The window open: when, and the counters then.
    window: Option<(Instant, Sample)>,
    behind: u32,
}

impl KeepUp {
    pub fn new(settings: KeepUpSettings, now: Instant) -> KeepUp {
        let settled_at = now + settings.settle;
        KeepUp {
            settings,
            settled_at,
            window: None,
            behind: 0,
        }
    }

    pub fn settings(&self) -> &KeepUpSettings {
        &self.settings
    }

    /// A (re)start or a step: settled again before anything is judged, the count of
    /// behind windows from nothing.
    pub fn restart(&mut self, now: Instant) {
        self.settled_at = now + self.settings.settle;
        self.window = None;
        self.behind = 0;
    }

    /// The counters now. `Some(why)` when a step down is due (then it starts again, as
    /// [`restart`](Self::restart)). A window with trouble on the network (a loss, a
    /// reconnect) or few pictures doesn't count, and the behind windows are counted from
    /// nothing again: only a device behind on a clean network steps down.
    pub fn sample(&mut self, now: Instant, s: Sample) -> Option<String> {
        if now < self.settled_at {
            return None;
        }
        let Some((start, first)) = self.window else {
            self.window = Some((now, s));
            return None;
        };
        if now.duration_since(start) < self.settings.window {
            return None;
        }
        self.window = Some((now, s));
        let d = |a: u64, b: u64| a.saturating_sub(b);
        let received = d(s.received, first.received);
        if d(s.net_trouble, first.net_trouble) > 0 || received < self.settings.min_pictures {
            self.behind = 0;
            return None;
        }
        let set = &self.settings;
        let (shown, late) = (d(s.shown, first.shown), d(s.late, first.late));
        let why = if (shown as f64) < set.min_shown * received as f64 {
            Some(format!("{shown} of {received} pictures shown"))
        } else if late as f64 >= set.max_late * received as f64 {
            Some(format!("{late} of {received} pictures late"))
        } else if s.overflows > first.overflows {
            Some("the decoder's input overflowed".to_owned())
        } else if s.waiting > first.waiting + set.max_growth {
            Some(format!(
                "{} access units waiting for the decoder, {} before",
                s.waiting, first.waiting
            ))
        } else {
            None
        };
        let Some(why) = why else {
            self.behind = 0;
            return None;
        };
        self.behind += 1;
        if self.behind < set.behind_windows {
            return None;
        }
        self.restart(now);
        Some(why)
    }
}

/// A stream as received: its picture's shorter side (lines) and the source's picture
/// rate (before one in N).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stream {
    pub lines: u32,
    pub fps: f64,
}

/// One picture in this many keeps a source of `source_fps` at `limit_fps` or below;
/// `None`: every picture does.
pub fn every_for(source_fps: f64, limit_fps: u32) -> Option<u32> {
    let limit = f64::from(limit_fps.max(1));
    // (59.94 is 60's rate, 30 within a hair of 30.)
    if source_fps.is_nan() || source_fps <= limit * 1.01 {
        return None;
    }
    let n = (source_fps / limit - 0.01).ceil() as u32;
    Some(n.clamp(2, 600))
}

/// The stream `limit` makes of `s`: its lines and rate, and its load (pixels a second,
/// for a fixed aspect).
fn under(s: Stream, limit: Option<PictureLimit>) -> (u32, f64, f64) {
    let (lines, fps) = match limit {
        Some(l) => {
            let fps = every_for(s.fps, l.fps).map_or(s.fps, |n| s.fps / f64::from(n));
            (s.lines.min(l.height), fps)
        }
        None => (s.lines, s.fps),
    };
    (lines, fps, f64::from(lines) * f64::from(lines) * fps)
}

/// The step after `current` (none yet: any) that asks less of the decoder for stream
/// `s` (received under `current`), the least less, if any is left. Of steps that make
/// the same of this source the last is taken: a 1080p60 source goes to 1080p30, a 30 fps
/// 2160p source to 1080p30, each at once.
pub fn next_step(
    steps: &[PictureLimit],
    current: Option<PictureLimit>,
    s: Stream,
) -> Option<PictureLimit> {
    let from = match current {
        Some(c) => steps
            .iter()
            .position(|x| *x == c)
            .map_or(steps.len(), |i| i + 1),
        None => 0,
    };
    let now = under(s, current).2;
    let mut best: Option<(f64, PictureLimit)> = None;
    for &step in &steps[from..] {
        let load = under(s, Some(step)).2;
        if load < now && best.is_none_or(|(b, _)| load >= b) {
            best = Some((load, step));
        }
    }
    best.map(|b| b.1)
}

/// The largest picture the screen shows, as received (width, height): the screen's size,
/// turned back for a screen on its side, and for a wall's tile the whole wall in this
/// screen's pixels (the tile shows its part at full detail).
pub fn screen_box(surface: (u32, u32), view: &View) -> (u32, u32) {
    let (sw, sh) = (f64::from(surface.0.max(1)), f64::from(surface.1.max(1)));
    let (w, h) = match &view.wall {
        Some(wall) => {
            let (cols, rows) = (f64::from(wall.cols.max(1)), f64::from(wall.rows.max(1)));
            match wall.screen_mm.filter(|s| s.w > 0.0 && s.h > 0.0) {
                Some(mm) => {
                    let (gh, gv) = (wall.bezel_mm.h.max(0.0), wall.bezel_mm.v.max(0.0));
                    (
                        (cols * mm.w + (cols - 1.0) * gh) * sw / mm.w,
                        (rows * mm.h + (rows - 1.0) * gv) * sh / mm.h,
                    )
                }
                None => (cols * sw, rows * sh),
            }
        }
        None => (sw, sh),
    };
    let (w, h) = (w.round() as u32, h.round() as u32);
    if view.rotation % 180 == 90 {
        (h, w)
    } else {
        (w, h)
    }
}

/// What to ask the sender for: inside the screen's box and `limit` (its lines on the
/// box's shorter side, 16:9), and one picture in N for a source above the limit's rate
/// (`source_fps` once known).
pub fn ask(
    screen: (u32, u32),
    limit: Option<PictureLimit>,
    source_fps: Option<f64>,
) -> (Option<(u32, u32)>, Option<u32>) {
    let Some(l) = limit else {
        return (Some(screen), None);
    };
    let long = l.height * 16 / 9;
    let (lw, lh) = if screen.1 > screen.0 {
        (l.height, long)
    } else {
        (long, l.height)
    };
    let size = (screen.0.min(lw), screen.1.min(lh));
    (Some(size), source_fps.and_then(|f| every_for(f, l.fps)))
}

/// Where each decoder of this device got to (`decode.json` in the library's folder): by
/// the decoder's name and the codec, for this system build only (an update, a new
/// fingerprint, drops them all).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    #[serde(skip)]
    path: Option<PathBuf>,
    /// The system build the entries were found on (`Build.FINGERPRINT`).
    pub fingerprint: String,
    pub entries: Vec<Remembered>,
}

/// One decoder's step: the limit it keeps up at, since when (seconds since 1970).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remembered {
    /// The decoder's name (`c2.amlogic.hevc.decoder`); empty where it wasn't known.
    pub decoder: String,
    pub codec: String,
    pub limit: String,
    pub since: u64,
}

impl Memory {
    /// The memory at `path` for this system build: what was found on another build (or
    /// nothing readable) starts empty.
    pub fn load(path: &Path, fingerprint: &str) -> Memory {
        let read = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Memory>(&b).ok())
            .filter(|m| m.fingerprint == fingerprint);
        let mut m = read.unwrap_or_else(|| Memory {
            fingerprint: fingerprint.to_owned(),
            ..Default::default()
        });
        m.path = Some(path.to_owned());
        m
    }

    /// The step remembered for `codec` on decoder `decoder` (unknown yet: the codec's
    /// entry whatever its decoder), and since when.
    pub fn get(&self, decoder: Option<&str>, codec: &str) -> Option<(PictureLimit, u64)> {
        self.entries
            .iter()
            .filter(|e| e.codec == codec)
            .find(|e| {
                decoder.is_none_or(|d| d.is_empty() || e.decoder.is_empty() || e.decoder == d)
            })
            .and_then(|e| Some((PictureLimit::parse(&e.limit)?, e.since)))
    }

    /// Remembers `limit` for `codec` on `decoder`, and writes it down.
    pub fn set(
        &mut self,
        decoder: &str,
        codec: &str,
        limit: PictureLimit,
        since: u64,
    ) -> io::Result<()> {
        self.entries
            .retain(|e| !(e.codec == codec && e.decoder == decoder));
        self.entries.push(Remembered {
            decoder: decoder.to_owned(),
            codec: codec.to_owned(),
            limit: limit.to_string(),
            since,
        });
        self.save()
    }

    /// Forgets every step (a reset): written down at once.
    pub fn clear(&mut self) -> io::Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        self.entries.clear();
        self.save()
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        idn_common::fsutil::write_atomic(path, &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_display_proto::view::{Gap, SizeMm, Wall};

    fn sample(received: u64, shown: u64) -> Sample {
        Sample {
            received,
            shown,
            ..Default::default()
        }
    }

    /// Counters each second for `secs` seconds from `t`, `per_s` pictures received and
    /// `shown_per_s` shown each; the verdicts.
    fn run(
        k: &mut KeepUp,
        t: &mut Instant,
        c: &mut Sample,
        secs: u32,
        per_s: u64,
        shown_per_s: u64,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for _ in 0..secs {
            *t += Duration::from_secs(1);
            c.received += per_s;
            c.shown += shown_per_s;
            out.extend(k.sample(*t, *c));
        }
        out
    }

    #[test]
    fn two_behind_windows_in_a_row_step_down_once_settled() {
        let mut t = Instant::now();
        let mut k = KeepUp::new(KeepUpSettings::default(), t);
        let mut c = Sample::default();
        // Keeping up: never.
        assert!(run(&mut k, &mut t, &mut c, 60, 60, 60).is_empty());
        // Behind (90% shown) from 60 s: the window open then (53 s to 63 s) is 97%
        // shown, not behind; the next two (to 73 s, to 83 s) are, a step at 83 s.
        let v = run(&mut k, &mut t, &mut c, 25, 60, 54);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("shown"), "{v:?}");
        // After the step: settled again (to 86 s), then two whole windows more (to
        // 106 s); one behind window isn't enough.
        assert!(run(&mut k, &mut t, &mut c, 20, 60, 54).is_empty());
        assert_eq!(run(&mut k, &mut t, &mut c, 1, 60, 54).len(), 1);
    }

    #[test]
    fn nothing_is_judged_while_settling() {
        let mut t = Instant::now();
        let mut k = KeepUp::new(KeepUpSettings::default(), t);
        let mut c = Sample::default();
        // Badly behind, but restarted every 5 s (a new feed): a window never closes.
        for _ in 0..10 {
            assert!(run(&mut k, &mut t, &mut c, 5, 60, 10).is_empty());
            k.restart(t);
        }
    }

    #[test]
    fn a_window_with_trouble_on_the_network_does_not_count() {
        let mut t = Instant::now();
        let mut k = KeepUp::new(KeepUpSettings::default(), t);
        let mut c = Sample::default();
        // Settle, open the first window.
        run(&mut k, &mut t, &mut c, 3, 60, 60);
        // Behind, a loss in each window: never.
        for _ in 0..6 {
            c.net_trouble += 1;
            assert!(run(&mut k, &mut t, &mut c, 10, 60, 40).is_empty());
        }
        // A behind window, one with a loss, a behind window: not two in a row.
        assert!(run(&mut k, &mut t, &mut c, 10, 60, 40).is_empty());
        c.net_trouble += 1;
        assert!(run(&mut k, &mut t, &mut c, 10, 60, 40).is_empty());
        assert!(run(&mut k, &mut t, &mut c, 10, 60, 40).is_empty());
        // Then a second clean one in a row: down.
        assert_eq!(run(&mut k, &mut t, &mut c, 10, 60, 40).len(), 1);
    }

    #[test]
    fn late_pictures_an_overflow_or_a_growing_queue_are_behind() {
        let base = || {
            let t = Instant::now();
            let mut k = KeepUp::new(KeepUpSettings::default(), t);
            let mut c = sample(0, 0);
            let mut t2 = t;
            run(&mut k, &mut t2, &mut c, 4, 60, 60);
            (k, t2, c)
        };
        // 2% late in each window.
        let (mut k, mut t, mut c) = base();
        let mut v = Vec::new();
        for _ in 0..20 {
            t += Duration::from_secs(1);
            c.received += 60;
            c.shown += 60;
            c.late += 2;
            v.extend(k.sample(t, c));
        }
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("late"), "{v:?}");
        // Under 2%: fine.
        let (mut k, mut t, mut c) = base();
        for _ in 0..40 {
            t += Duration::from_secs(1);
            c.received += 60;
            c.shown += 60;
            c.late += 1;
            assert_eq!(k.sample(t, c), None);
        }
        // An overflow in each window.
        let (mut k, mut t, mut c) = base();
        let mut v = Vec::new();
        for i in 0..20 {
            t += Duration::from_secs(1);
            c.received += 60;
            c.shown += 60;
            c.overflows += u64::from(i % 10 == 5);
            v.extend(k.sample(t, c));
        }
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("overflowed"), "{v:?}");
        // The queue growing by 31 in each window: down; by 30, fine.
        for (grow, steps) in [(31, 1), (30, 0)] {
            let (mut k, mut t, mut c) = base();
            let mut v = Vec::new();
            for s in 1..=30 {
                t += Duration::from_secs(1);
                c.received += 60;
                c.shown += 60;
                if s % 10 == 5 {
                    c.waiting += grow;
                }
                v.extend(k.sample(t, c));
            }
            assert_eq!(v.len(), steps, "growth {grow}: {v:?}");
        }
    }

    #[test]
    fn few_pictures_do_not_count() {
        let mut t = Instant::now();
        let mut k = KeepUp::new(KeepUpSettings::default(), t);
        let mut c = Sample::default();
        // 1 picture a second, none shown: not enough to judge.
        assert!(run(&mut k, &mut t, &mut c, 60, 1, 0).is_empty());
    }

    #[test]
    fn the_steps_go_down_the_ladder_for_the_source() {
        let s = KeepUpSettings::default().steps;
        let l = PictureLimit::new;
        // 2160p60: 2160p30, 1080p60, 1080p30, then nothing below.
        let src = |lines| Stream { lines, fps: 60.0 };
        assert_eq!(next_step(&s, None, src(2160)), Some(l(2160, 30)));
        assert_eq!(
            next_step(&s, Some(l(2160, 30)), src(2160)),
            Some(l(1080, 60))
        );
        // (Received under 1080p60: 1080 lines.)
        assert_eq!(
            next_step(&s, Some(l(1080, 60)), src(1080)),
            Some(l(1080, 30))
        );
        assert_eq!(next_step(&s, Some(l(1080, 30)), src(1080)), None);
        // A 1080p60 source: 1080p30 at once.
        assert_eq!(next_step(&s, None, src(1080)), Some(l(1080, 30)));
        // A 2160p30 source: 1080p30 at once, the last step.
        let s30 = Stream {
            lines: 2160,
            fps: 30.0,
        };
        assert_eq!(next_step(&s, None, s30), Some(l(1080, 30)));
        let at = Stream {
            lines: 1080,
            fps: 30.0,
        };
        assert_eq!(next_step(&s, Some(l(1080, 30)), at), None);
        // A 1440p60 source: 1080p60, then 1080p30.
        assert_eq!(next_step(&s, None, src(1440)), Some(l(1080, 60)));
        // 59.94: as 60.
        let ntsc = Stream {
            lines: 2160,
            fps: 59.94,
        };
        assert_eq!(next_step(&s, None, ntsc), Some(l(2160, 30)));
    }

    #[test]
    fn rates_become_one_picture_in_n() {
        assert_eq!(every_for(60.0, 60), None);
        assert_eq!(every_for(59.94, 60), None);
        assert_eq!(every_for(60.0, 30), Some(2));
        assert_eq!(every_for(59.94, 30), Some(2));
        assert_eq!(every_for(50.0, 30), Some(2));
        assert_eq!(every_for(30.0, 30), None);
        assert_eq!(every_for(29.97, 30), None);
        assert_eq!(every_for(120.0, 30), Some(4));
    }

    #[test]
    fn the_ask_is_the_screens_size_and_the_limit() {
        let v = View::default();
        let fhd = screen_box((1920, 1080), &v);
        assert_eq!(fhd, (1920, 1080));
        assert_eq!(ask(fhd, None, Some(60.0)), (Some((1920, 1080)), None));
        let uhd = screen_box((3840, 2160), &v);
        let l = PictureLimit::new;
        assert_eq!(
            ask(uhd, Some(l(2160, 30)), None),
            (Some((3840, 2160)), None)
        );
        assert_eq!(
            ask(uhd, Some(l(2160, 30)), Some(60.0)),
            (Some((3840, 2160)), Some(2))
        );
        assert_eq!(
            ask(uhd, Some(l(1080, 60)), Some(60.0)),
            (Some((1920, 1080)), None)
        );
        // On its side: the picture as received is upright.
        let side = View {
            rotation: 90,
            ..View::default()
        };
        let b = screen_box((3840, 2160), &side);
        assert_eq!(b, (2160, 3840));
        assert_eq!(ask(b, Some(l(1080, 60)), None), (Some((1080, 1920)), None));
        // A wall's tile: the whole wall, in this screen's pixels.
        let tile = View {
            wall: Some(Wall {
                rows: 2,
                cols: 2,
                row: 0,
                col: 1,
                bezel_mm: Gap::default(),
                screen_mm: None,
                group: None,
            }),
            ..View::default()
        };
        assert_eq!(screen_box((1920, 1080), &tile), (3840, 2160));
        let bezels = View {
            wall: Some(Wall {
                rows: 1,
                cols: 2,
                row: 0,
                col: 0,
                bezel_mm: Gap { h: 10.0, v: 0.0 },
                screen_mm: Some(SizeMm {
                    w: 1000.0,
                    h: 562.5,
                }),
                group: None,
            }),
            ..View::default()
        };
        assert_eq!(screen_box((1920, 1080), &bezels), (3859, 1080));
    }

    #[test]
    fn the_memory_is_per_decoder_and_codec_and_dropped_by_an_update() {
        let dir = std::env::temp_dir().join(format!("idn-keepup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("decode.json");
        let _ = std::fs::remove_file(&path);
        let l = PictureLimit::new;
        let mut m = Memory::load(&path, "build/1");
        assert_eq!(m.get(None, "hevc"), None);
        m.set("c2.vendor.hevc.decoder", "hevc", l(2160, 30), 100)
            .unwrap();
        m.set("c2.vendor.avc.decoder", "h264", l(1080, 60), 200)
            .unwrap();
        // Read back on the same build: by codec, the decoder known or not yet.
        let m = Memory::load(&path, "build/1");
        assert_eq!(m.get(None, "hevc"), Some((l(2160, 30), 100)));
        assert_eq!(
            m.get(Some("c2.vendor.hevc.decoder"), "hevc"),
            Some((l(2160, 30), 100))
        );
        assert_eq!(m.get(Some("c2.other.hevc.decoder"), "hevc"), None);
        assert_eq!(m.get(None, "h264"), Some((l(1080, 60), 200)));
        // Again for one: replaced.
        let mut m = m;
        m.set("c2.vendor.hevc.decoder", "hevc", l(1080, 60), 300)
            .unwrap();
        assert_eq!(m.entries.len(), 2);
        assert_eq!(
            Memory::load(&path, "build/1").get(None, "hevc"),
            Some((l(1080, 60), 300))
        );
        // A system update: nothing.
        assert_eq!(Memory::load(&path, "build/2").get(None, "hevc"), None);
        // A reset: nothing, on disk too.
        let mut m = Memory::load(&path, "build/1");
        m.clear().unwrap();
        assert!(Memory::load(&path, "build/1").entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
