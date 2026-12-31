//! Feedback detection on the buses (spec/extensions/idn-mixer.md §M.31): a ring told apart
//! from music and speech in each watched bus's sound, and narrow notches that hold it
//! down, kept apart from the bus's own EQ.
//!
//! - [`FeedbackMode`]: per bus (`off`, `detect`, `notch`); [`FeedbackSettings`]: the
//!   desk's thresholds, notch depth, width and hold.
//! - The clock thread only copies each watched bus's sound after its fader into a ring
//!   ([`crate::desk::Desk::feedback_frame`]) and plays the notches it is handed
//!   ([`NotchBank`]): nothing is allocated, analysed or waited for there.
//! - [`Watch`]: the analysis, on a thread of its own: frames copied out under the desk's
//!   lock ([`Watch::take`]), analysed with it let go ([`Watch::analyse`]), the notches
//!   handed back ([`Watch::apply`]).
//!
//! A ring is a narrow spectral peak that stands well above its neighbours and above the
//! spectrum's average, has no harmonic family around it (a note's partials, a voice's
//! harmonics), stays at one frequency over several frames, and grows while it does.

use crate::desk::{BUS_STRIPS, Desk, Settings, bus_strip_name};
use crate::dsp::{Filter, Shape, db, real_fft};
use realfft::RealToComplex;
use realfft::num_complex::Complex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Notches a bus has at most.
pub const MAX_NOTCHES: usize = 6;
/// The frequencies looked at, Hz.
pub const LOW_HZ: f32 = 60.0;
pub const HIGH_HZ: f32 = 16_000.0;
/// Peaks kept per frame, the loudest (for the harmonic test, down to `harmonics_db` under
/// the least level).
const PEAKS: usize = 48;
/// Peaks followed per bus at once.
const TRACKS: usize = 16;
/// A peak's neighbours: the bins this far away on each side (a Hann window's main lobe
/// is two bins either way).
const NEAR: std::ops::RangeInclusive<usize> = 3..=10;
const NEAR_BINS: usize = 2 * (10 - 3 + 1);
/// The partials looked for around a peak: its own at twice to six times it, and another
/// note's it could be (it at twice to eight times that).
const OWN_PARTIALS: f32 = 6.0;
const AS_PARTIAL: f32 = 8.0;
/// Frames of a new peak not counted for its growth: the analysis window filling with a
/// tone that just started (a tone switched on reads as rising over its first frame).
const SETTLE: u32 = 2;
/// The fewest counted frames its growth is measured over.
const GROWTH_FRAMES: u32 = 3;
/// A fall between two frames that starts a peak's count again, dB (a beat, a tremolo).
const FALL_DB: f32 = 3.0;
/// The notches glide in and out at this many dB a second (9 dB in 15 ms): a step clicked.
const GLIDE_DB_PER_S: f32 = 600.0;
/// Rounds without a new frame before a watched bus counts as silent (the desk resting).
const STALE_ROUNDS: u32 = 4;

/// Samples a frame at `rate` Hz: 4096 (85 ms at 48 kHz, 11.7 Hz a bin), 8192 at 96 kHz.
pub fn frame_len(rate: u32) -> usize {
    if rate > 64_000 { 8192 } else { 4096 }
}

/// Samples between frames: half a frame (43 ms at 48 kHz).
pub fn hop(rate: u32) -> usize {
    frame_len(rate) / 2
}

/// What the desk does about feedback on a bus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackMode {
    /// Not watched.
    #[default]
    Off,
    /// Rings reported (`feedback` events, the state), nothing changed in the sound.
    Detect,
    /// Rings reported, and a notch placed at each.
    Notch,
}

/// The desk's feedback detection (§M.31): its thresholds and its notches. Kept with the
/// desk, not taken from snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackSettings {
    /// The least level of a ring, dBFS (a full-scale sine reads 0): quieter peaks are
    /// never one (−90 to 0).
    pub min_level_db: f32,
    /// How far a ring stands above its neighbours (the median of the bins 35–117 Hz
    /// either side at 48 kHz), dB (6 to 40).
    pub above_neighbours_db: f32,
    /// How far above the spectrum's average (60 Hz–16 kHz), dB (0 to 40).
    pub above_average_db: f32,
    /// A peak with a partial this close to its level (a peak at 2–6 times it, or at a
    /// half to an eighth of it, standing out itself) is a note or a voice, dB (6 to 60).
    pub harmonics_db: f32,
    /// How much a ring has grown since it was first heard, dB (0 to 30; 0: a steady tone
    /// counts too).
    pub rise_db: f32,
    /// How long a peak must last before it is a ring, ms (100 to 2000).
    pub persist_ms: f32,
    /// How long a ring is gone before it is over, ms (200 to 10 000).
    pub release_ms: f32,
    /// A notch's depth when placed, and the step it deepens by when its ring comes back
    /// or keeps growing, dB (3 to 30).
    pub notch_db: f32,
    /// The deepest a notch goes, dB (`notch_db` to 40).
    pub notch_max_db: f32,
    /// A notch's width as a Q (5 to 100; 30 is about a twentieth of an octave).
    pub notch_q: f32,
    /// A notch whose ring has gone is let go after this long, s (0: kept until cleared;
    /// up to 3600).
    pub notch_hold_s: f32,
    /// Notches a bus may have (1 to 6); a ring past them takes the oldest's place.
    pub notches: usize,
}

impl Default for FeedbackSettings {
    fn default() -> Self {
        FeedbackSettings {
            min_level_db: -50.0,
            above_neighbours_db: 15.0,
            above_average_db: 10.0,
            harmonics_db: 25.0,
            rise_db: 3.0,
            persist_ms: 250.0,
            release_ms: 1000.0,
            notch_db: 9.0,
            notch_max_db: 18.0,
            notch_q: 30.0,
            notch_hold_s: 0.0,
            notches: MAX_NOTCHES,
        }
    }
}

impl FeedbackSettings {
    /// Each value held to its range (one not a number: its default).
    pub fn bounded(self) -> FeedbackSettings {
        let d = FeedbackSettings::default();
        let c =
            |v: f32, lo: f32, hi: f32, or: f32| if v.is_finite() { v.clamp(lo, hi) } else { or };
        let notch_db = c(self.notch_db, 3.0, 30.0, d.notch_db);
        FeedbackSettings {
            min_level_db: c(self.min_level_db, -90.0, 0.0, d.min_level_db),
            above_neighbours_db: c(self.above_neighbours_db, 6.0, 40.0, d.above_neighbours_db),
            above_average_db: c(self.above_average_db, 0.0, 40.0, d.above_average_db),
            harmonics_db: c(self.harmonics_db, 6.0, 60.0, d.harmonics_db),
            rise_db: c(self.rise_db, 0.0, 30.0, d.rise_db),
            persist_ms: c(self.persist_ms, 100.0, 2000.0, d.persist_ms),
            release_ms: c(self.release_ms, 200.0, 10_000.0, d.release_ms),
            notch_db,
            notch_max_db: c(
                self.notch_max_db,
                notch_db,
                40.0,
                d.notch_max_db.max(notch_db),
            ),
            notch_q: c(self.notch_q, 5.0, 100.0, d.notch_q),
            notch_hold_s: c(self.notch_hold_s, 0.0, 3600.0, d.notch_hold_s),
            notches: self.notches.clamp(1, MAX_NOTCHES),
        }
    }
}

/// The settings in frames at a rate.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Frames a peak lasts before it is a ring, frames gone before it is over, frames a
    /// notch without its ring is kept (0: until cleared).
    persist: u32,
    release: u32,
    hold: u64,
    /// Hz a bin.
    bin_hz: f32,
}

impl Timing {
    pub fn new(t: &FeedbackSettings, rate: u32) -> Timing {
        let frame_s = hop(rate) as f32 / rate as f32;
        let frames = |ms: f32| (ms / 1000.0 / frame_s).ceil().max(1.0) as u32;
        Timing {
            persist: frames(t.persist_ms).max(2),
            release: frames(t.release_ms),
            hold: if t.notch_hold_s > 0.0 {
                u64::from(frames(t.notch_hold_s * 1000.0))
            } else {
                0
            },
            bin_hz: rate as f32 / frame_len(rate) as f32,
        }
    }
}

/// A spectral peak of one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Peak {
    /// Its frequency, interpolated between bins, Hz.
    pub hz: f32,
    /// Its level, dBFS (a sine of that amplitude reads it).
    pub level_db: f32,
    /// How far it stands above its neighbours and above the spectrum's average, dB.
    pub above_neighbours: f32,
    pub above_average: f32,
    /// Another peak standing out is its partial, or it is another's.
    pub harmonic: bool,
    /// Every test passed: may start a ring.
    pub strict: bool,
    /// Enough to keep a ring found already (loud enough, half the height above its
    /// neighbours).
    pub kept: bool,
}

/// One frame's spectrum and its peaks: buffers made once, reused for every bus.
pub struct Analyser {
    rate: f32,
    n: usize,
    window: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    /// The frame, windowed; its transform; the transform's working space.
    windowed: Vec<f32>,
    bins: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    /// Each bin's power (a full-scale sine's bin reads 1), and in dB.
    lin: Vec<f32>,
    db: Vec<f32>,
    found: Vec<(usize, f32)>,
    peaks: Vec<Peak>,
}

impl Analyser {
    pub fn new(rate: u32) -> Analyser {
        let n = frame_len(rate);
        let fft = real_fft(n);
        Analyser {
            rate: rate as f32,
            n,
            window: (0..n)
                .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos())
                .collect(),
            windowed: fft.make_input_vec(),
            bins: fft.make_output_vec(),
            scratch: fft.make_scratch_vec(),
            fft,
            lin: vec![0.0; n / 2 + 1],
            db: vec![0.0; n / 2 + 1],
            found: Vec::with_capacity(PEAKS),
            peaks: Vec::with_capacity(PEAKS),
        }
    }

    /// The peaks of frame `x` (its last [`frame_len`] samples; fewer: silence before
    /// them), the loudest first.
    pub fn peaks(&mut self, x: &[f32], t: &FeedbackSettings) -> &[Peak] {
        let n = self.n;
        let x = &x[x.len().saturating_sub(n)..];
        let pad = n - x.len();
        for i in 0..n {
            self.windowed[i] = if i < pad {
                0.0
            } else {
                x[i - pad] * self.window[i]
            };
        }
        self.fft
            .process_with_scratch(&mut self.windowed, &mut self.bins, &mut self.scratch)
            .expect("lengths from the plan");
        // The Hann window's gain (0.5) and the half spectrum (×2) cancel: |X| / (n/4) per
        // sine, as the EQ analyser reads it.
        let norm = (n as f32 / 4.0).powi(2);
        for k in 0..=n / 2 {
            let p = self.bins[k].norm_sqr() / norm;
            self.lin[k] = p;
            self.db[k] = 10.0 * p.max(1e-20).log10();
        }
        let bin = self.rate / n as f32;
        // (Its neighbours below a low peak: those above the first bin.)
        let lo = ((LOW_HZ / bin).ceil() as usize).max(2);
        let hi = ((HIGH_HZ.min(self.rate * 0.45) / bin) as usize).min(n / 2 - *NEAR.end() - 1);
        let average = self.lin[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
        let average_db = 10.0 * average.max(1e-20).log10();
        // The local maxima, the loudest kept: those a ring could be, and those quieter
        // still that could be its partials.
        let floor = t.min_level_db - t.harmonics_db;
        self.found.clear();
        for k in lo..=hi {
            let v = self.db[k];
            if v < floor || v <= self.db[k - 1] || v < self.db[k + 1] {
                continue;
            }
            if self.found.len() < PEAKS {
                self.found.push((k, v));
            } else if let Some(w) =
                (0..PEAKS).min_by(|&a, &b| self.found[a].1.total_cmp(&self.found[b].1))
                && self.found[w].1 < v
            {
                self.found[w] = (k, v);
            }
        }
        self.found.sort_by(|a, b| b.1.total_cmp(&a.1));
        self.peaks.clear();
        for &(k, _) in &self.found {
            let (a, b, c) = (self.db[k - 1], self.db[k], self.db[k + 1]);
            // A parabola through the three bins (dB): the peak between them.
            let den = a - 2.0 * b + c;
            let d = if den < 0.0 {
                (0.5 * (a - c) / den).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let level = b - 0.25 * (a - c) * d;
            // The neighbours' median, not their mean: another note's partial among them (a
            // chord's crowd) doesn't hide a peak standing out of its own floor.
            let mut near = [0f32; NEAR_BINS];
            let mut count = 0;
            for j in NEAR {
                near[count] = self.lin[k + j];
                count += 1;
                if k > j {
                    near[count] = self.lin[k - j];
                    count += 1;
                }
            }
            let near = &mut near[..count];
            near.sort_unstable_by(f32::total_cmp);
            let median = if count % 2 == 1 {
                near[count / 2]
            } else {
                0.5 * (near[count / 2 - 1] + near[count / 2])
            };
            let above = level - 10.0 * median.max(1e-20).log10();
            self.peaks.push(Peak {
                hz: (k as f32 + d) * bin,
                level_db: level,
                above_neighbours: above,
                above_average: level - average_db,
                harmonic: false,
                strict: false,
                kept: false,
            });
        }
        // A partial is a peak standing out itself (nearly as high above its neighbours as a
        // ring must), within `harmonics_db` of the peak.
        let stands = (t.above_neighbours_db - 6.0).max(3.0);
        for i in 0..self.peaks.len() {
            let p = self.peaks[i];
            let harmonic = self.peaks.iter().enumerate().any(|(j, q)| {
                j != i
                    && q.level_db >= p.level_db - t.harmonics_db
                    && q.above_neighbours >= stands
                    && related(p.hz, q.hz, bin)
            });
            let loud = p.level_db >= t.min_level_db;
            let pk = &mut self.peaks[i];
            pk.harmonic = harmonic;
            pk.strict = loud
                && !harmonic
                && p.above_neighbours >= t.above_neighbours_db
                && p.above_average >= t.above_average_db;
            pk.kept = loud && p.above_neighbours >= t.above_neighbours_db * 0.5;
        }
        &self.peaks
    }
}

/// Whether peak `q` is of peak `p`'s family: `p` 2 to 8 times `q` (a note's upper
/// partial), or `q` 2 to 6 times `p` (its own partial); within a bin, or 1 %.
fn related(p: f32, q: f32, bin: f32) -> bool {
    let near = |hi: f32, lo: f32, most: f32| {
        let m = (hi / lo).round();
        lo > 0.0 && (2.0..=most).contains(&m) && (hi - m * lo).abs() <= bin.max(0.01 * hi)
    };
    if p > q {
        near(p, q, AS_PARTIAL)
    } else {
        near(q, p, OWN_PARTIALS)
    }
}

/// What changed on a bus.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A ring found: its frequency (Hz), its level (dBFS) and, in notch mode, the depth of
    /// the notch placed at it (dB).
    Ring {
        hz: f32,
        level_db: f32,
        notch_db: Option<f32>,
    },
    /// A ring heard no more, or cleared.
    Over { hz: f32 },
}

/// A peak followed from frame to frame.
#[derive(Debug, Clone)]
struct Track {
    hz: f32,
    /// Its frequency when its count (re)started.
    first_hz: f32,
    level: f32,
    /// Its lowest level since it settled (its growth is measured from it).
    low: f32,
    hits: u32,
    misses: u32,
    reported: bool,
}

/// A notch as the analysis has it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct NotchPlan {
    hz: f32,
    depth_db: f32,
    /// The frame it was placed or deepened at, the frame its ring was last heard at, and
    /// its ring's lowest level since it was placed or deepened.
    set_at: u64,
    heard_at: u64,
    low: f32,
}

/// One bus's analysis: the peaks followed, the rings found, the notches placed.
#[derive(Debug, Clone, Default)]
pub struct Detector {
    tracks: Vec<Track>,
    notches: [Option<NotchPlan>; MAX_NOTCHES],
    frame: u64,
    /// The notches changed since last handed to the desk.
    dirty: bool,
}

impl Detector {
    /// One frame's peaks (none: a silent frame), in `mode`: what changed in `out`.
    pub fn frame(
        &mut self,
        peaks: &[Peak],
        t: &FeedbackSettings,
        tm: &Timing,
        mode: FeedbackMode,
        out: &mut Vec<Change>,
    ) {
        self.frame += 1;
        let mut used = [false; PEAKS];
        for tr in &mut self.tracks {
            let tol = tm.bin_hz.max(0.005 * tr.hz);
            let best = peaks
                .iter()
                .enumerate()
                .filter(|(i, p)| {
                    !used[*i]
                        && (p.hz - tr.hz).abs() <= tol
                        && (p.strict || (tr.reported && p.kept))
                })
                .min_by(|a, b| (a.1.hz - tr.hz).abs().total_cmp(&(b.1.hz - tr.hz).abs()));
            let Some((i, p)) = best else {
                tr.misses += 1;
                continue;
            };
            used[i] = true;
            if !tr.reported && p.level_db < tr.level - FALL_DB {
                // Fell away: not a ring growing; its count starts again.
                tr.hits = 0;
                tr.first_hz = p.hz;
                tr.low = f32::INFINITY;
            }
            tr.hits += 1;
            tr.misses = 0;
            tr.hz = p.hz;
            tr.level = p.level_db;
            if tr.hits > SETTLE {
                tr.low = tr.low.min(p.level_db);
            }
        }
        // New peaks to follow (a full list keeps those it has).
        for (i, p) in peaks.iter().enumerate() {
            if used[i] || !p.strict || self.tracks.len() >= TRACKS {
                continue;
            }
            self.tracks.push(Track {
                hz: p.hz,
                first_hz: p.hz,
                level: p.level_db,
                low: f32::INFINITY,
                hits: 1,
                misses: 0,
                reported: false,
            });
        }
        // Rings found, and over.
        let mut i = 0;
        while i < self.tracks.len() {
            let tr = &mut self.tracks[i];
            let tol = tm.bin_hz.max(0.005 * tr.hz);
            if !tr.reported
                && tr.misses == 0
                && tr.hits >= tm.persist.max(SETTLE + GROWTH_FRAMES)
                && tr.level - tr.low >= t.rise_db
                && (tr.hz - tr.first_hz).abs() <= 2.0 * tol
            {
                tr.reported = true;
                let (hz, level) = (tr.hz, tr.level);
                let notch_db = (mode == FeedbackMode::Notch).then(|| self.place(hz, level, t, tm));
                out.push(Change::Ring {
                    hz,
                    level_db: level,
                    notch_db,
                });
                i += 1;
                continue;
            }
            let gone = if tr.reported {
                tr.misses >= tm.release
            } else {
                tr.misses > 1
            };
            if gone {
                if tr.reported {
                    out.push(Change::Over { hz: tr.hz });
                }
                self.tracks.swap_remove(i);
            } else {
                i += 1;
            }
        }
        self.upkeep(t, tm, mode);
    }

    /// A notch at a ring at `hz` (level `level`): one there already deepened, else a new
    /// one (in place of the oldest when every place is taken). Its depth now.
    fn place(&mut self, hz: f32, level: f32, t: &FeedbackSettings, tm: &Timing) -> f32 {
        self.dirty = true;
        let frame = self.frame;
        if let Some(n) = self
            .notches
            .iter_mut()
            .flatten()
            .find(|n| near_notch(n.hz, hz, t, tm))
        {
            n.depth_db = (n.depth_db + t.notch_db).min(t.notch_max_db);
            (n.set_at, n.heard_at, n.low) = (frame, frame, level);
            return n.depth_db;
        }
        let plan = NotchPlan {
            hz,
            depth_db: t.notch_db,
            set_at: frame,
            heard_at: frame,
            low: level,
        };
        let places = t.notches.clamp(1, MAX_NOTCHES);
        let slot = (0..places)
            .find(|&j| self.notches[j].is_none())
            .or_else(|| (0..places).min_by_key(|&j| self.notches[j].map_or(0, |n| n.set_at)))
            .unwrap_or(0);
        self.notches[slot] = Some(plan);
        plan.depth_db
    }

    /// The notches each frame: deepened while their ring keeps growing through them, let
    /// go after the hold once their ring has gone, all let go outside notch mode.
    fn upkeep(&mut self, t: &FeedbackSettings, tm: &Timing, mode: FeedbackMode) {
        if mode != FeedbackMode::Notch {
            self.release_notches();
            return;
        }
        let frame = self.frame;
        let places = t.notches.clamp(1, MAX_NOTCHES);
        for (j, slot) in self.notches.iter_mut().enumerate() {
            let Some(n) = slot else { continue };
            // (Fewer places allowed now: the ones past them let go.)
            if j >= places {
                *slot = None;
                self.dirty = true;
                continue;
            }
            if let Some(tr) = self
                .tracks
                .iter()
                .find(|tr| tr.reported && tr.misses == 0 && near_notch(n.hz, tr.hz, t, tm))
            {
                n.heard_at = frame;
                n.low = n.low.min(tr.level);
                if frame - n.set_at >= u64::from(tm.persist)
                    && tr.level - n.low >= t.rise_db.max(3.0)
                    && n.depth_db < t.notch_max_db
                {
                    n.depth_db = (n.depth_db + t.notch_db).min(t.notch_max_db);
                    (n.set_at, n.low) = (frame, tr.level);
                    self.dirty = true;
                }
            } else if tm.hold > 0 && frame - n.heard_at >= tm.hold {
                *slot = None;
                self.dirty = true;
            }
        }
    }

    /// Every notch let go (they glide out on the desk).
    pub fn release_notches(&mut self) {
        if self.notches.iter().any(Option::is_some) {
            self.notches = [None; MAX_NOTCHES];
            self.dirty = true;
        }
    }

    /// Forgets its rings (each over in `out`) and lets go of its notches.
    pub fn clear(&mut self, out: &mut Vec<Change>) {
        for tr in self.tracks.drain(..) {
            if tr.reported {
                out.push(Change::Over { hz: tr.hz });
            }
        }
        self.release_notches();
    }

    /// The rings found and still heard: (Hz, dBFS).
    pub fn rings(&self) -> impl Iterator<Item = (f32, f32)> + '_ {
        self.tracks
            .iter()
            .filter(|tr| tr.reported)
            .map(|tr| (tr.hz, tr.level))
    }

    /// The notches placed: (Hz, depth dB).
    pub fn notches(&self) -> impl Iterator<Item = (f32, f32)> + '_ {
        self.notches.iter().flatten().map(|n| (n.hz, n.depth_db))
    }

    /// The notches as the desk is to play them: (Hz, depth dB) by place.
    pub fn targets(&self) -> [Option<(f32, f32)>; MAX_NOTCHES] {
        self.notches.map(|n| n.map(|n| (n.hz, n.depth_db)))
    }

    fn busy(&self) -> bool {
        !self.tracks.is_empty() || self.notches.iter().any(Option::is_some)
    }
}

/// Whether a ring at `hz` is the notch at `at`'s: within half its width (a bin at least).
fn near_notch(at: f32, hz: f32, t: &FeedbackSettings, tm: &Timing) -> bool {
    (at - hz).abs() <= tm.bin_hz.max(at / (2.0 * t.notch_q))
}

/// What a round got from a bus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Got {
    #[default]
    Nothing,
    Frame,
    Quiet,
}

/// A bus as the analysis last read it.
#[derive(Debug, Clone, Copy, Default)]
struct Feed {
    mode: FeedbackMode,
    /// The desk's count of its samples at the last frame taken.
    seen: u64,
    /// Rounds since a new frame.
    stale: u32,
    got: Got,
}

/// The analysis of every bus strip (in the order of the state's `bus_names`).
pub struct Watch {
    rate: u32,
    n: usize,
    analyser: Analyser,
    buses: Vec<Detector>,
    frames: Vec<Vec<f32>>,
    feeds: Vec<Feed>,
    /// The notches' Q as last handed to the desk.
    q: f32,
}

impl Watch {
    /// For a desk at `rate` Hz: every buffer made here.
    pub fn new(rate: u32) -> Watch {
        let n = frame_len(rate);
        Watch {
            rate,
            n,
            analyser: Analyser::new(rate),
            buses: vec![Detector::default(); BUS_STRIPS],
            frames: vec![vec![0.0; n]; BUS_STRIPS],
            feeds: vec![Feed::default(); BUS_STRIPS],
            q: FeedbackSettings::default().notch_q,
        }
    }

    /// Every bus's frame taken ([`Watch::take_bus`]).
    pub fn take(&mut self, d: &Desk) {
        for k in 0..BUS_STRIPS {
            self.take_bus(d, k);
        }
    }

    /// Under the desk's lock: bus strip `k`'s newest frame copied out when it is watched (a
    /// bus quieter than the least level, or that the desk stopped feeding, counts as
    /// silent). One bus at a time: the desk's clock takes that lock every block.
    pub fn take_bus(&mut self, d: &Desk, k: usize) {
        let s = d.settings();
        let gate = db(s.feedback.min_level_db);
        let half_hop = (hop(self.rate) / 2) as u64;
        let f = &mut self.feeds[k];
        f.got = Got::Nothing;
        f.mode = s.bus(k).map_or(FeedbackMode::Off, |b| b.feedback);
        if f.mode == FeedbackMode::Off {
            (f.seen, f.stale) = (0, 0);
            return;
        }
        let written = d.feedback_written(k);
        if written < f.seen {
            f.seen = 0;
        }
        if written < self.n as u64 {
            return;
        }
        if written - f.seen < half_hop {
            f.stale += 1;
            if f.stale >= STALE_ROUNDS {
                f.got = Got::Quiet;
            }
            return;
        }
        (f.seen, f.stale) = (written, 0);
        if d.feedback_peak(k) < gate {
            f.got = Got::Quiet;
            return;
        }
        d.feedback_frame(k, &mut self.frames[k]);
        f.got = Got::Frame;
    }

    /// With the desk let go: the frames taken analysed, what changed by bus strip.
    pub fn analyse(&mut self, s: &Settings) -> Vec<(usize, Change)> {
        let t = &s.feedback;
        let tm = Timing::new(t, self.rate);
        let mut out = Vec::new();
        let mut one = Vec::new();
        for k in 0..BUS_STRIPS {
            let Feed { mode, got, .. } = self.feeds[k];
            let det = &mut self.buses[k];
            match (mode, got) {
                (FeedbackMode::Off, _) => {
                    if det.busy() {
                        det.clear(&mut one);
                    }
                }
                (_, Got::Frame) => {
                    let peaks = self.analyser.peaks(&self.frames[k], t);
                    det.frame(peaks, t, &tm, mode, &mut one);
                }
                (_, Got::Quiet) => det.frame(&[], t, &tm, mode, &mut one),
                (FeedbackMode::Detect, Got::Nothing) => det.release_notches(),
                (FeedbackMode::Notch, Got::Nothing) => {}
            }
            out.extend(one.drain(..).map(|c| (k, c)));
        }
        if t.notch_q != self.q {
            self.q = t.notch_q;
            for det in &mut self.buses {
                det.dirty |= det.notches.iter().any(Option::is_some);
            }
        }
        out
    }

    /// Whether there is nothing to take from the desk with `s`: no bus watched, and none left
    /// with a ring or a notch from when it was.
    pub fn idle(&self, s: &Settings) -> bool {
        let off = |k| s.bus(k).is_none_or(|b| b.feedback == FeedbackMode::Off);
        (0..BUS_STRIPS).all(off)
            && self.feeds.iter().all(|f| f.mode == FeedbackMode::Off)
            && !self.buses.iter().any(|b| b.busy() || b.dirty)
    }

    /// Notches to hand to the desk.
    pub fn pending(&self) -> bool {
        self.buses.iter().any(|b| b.dirty)
    }

    /// Under the desk's lock: the notches changed handed to it. Whether any were.
    pub fn apply(&mut self, d: &mut Desk) -> bool {
        let mut any = false;
        for (k, det) in self.buses.iter_mut().enumerate() {
            if det.dirty {
                d.set_feedback_notches(k, &det.targets(), self.q);
                det.dirty = false;
                any = true;
            }
        }
        any
    }

    /// Bus strip `strip`'s rings forgotten and notches let go, or every bus's (`None`):
    /// what ended. The notches go to the desk with [`Watch::apply`].
    pub fn clear(&mut self, strip: Option<usize>) -> Vec<(usize, Change)> {
        let mut out = Vec::new();
        let mut one = Vec::new();
        for (k, det) in self.buses.iter_mut().enumerate() {
            if strip.is_none_or(|s| s == k) {
                det.clear(&mut one);
                out.extend(one.drain(..).map(|c| (k, c)));
            }
        }
        out
    }

    /// One bus's analysis.
    pub fn bus(&self, strip: usize) -> Option<&Detector> {
        self.buses.get(strip)
    }

    /// The rings and notches of every watched bus (and of any bus still holding some).
    pub fn view(&self, s: &Settings) -> FeedbackView {
        let r = |v: f32| (v * 10.0).round() / 10.0;
        let buses = (0..BUS_STRIPS)
            .filter_map(|k| {
                let mode = s.bus(k).map_or(FeedbackMode::Off, |b| b.feedback);
                let det = &self.buses[k];
                (mode != FeedbackMode::Off || det.busy()).then(|| BusFeedback {
                    strip: k,
                    bus: bus_strip_name(k),
                    name: bus_label(s, k),
                    mode,
                    rings: det
                        .rings()
                        .map(|(hz, level)| Ring {
                            hz: r(hz),
                            level_db: r(level),
                        })
                        .collect(),
                    notches: det
                        .notches()
                        .map(|(hz, depth)| Notch {
                            hz: r(hz),
                            depth_db: r(depth),
                        })
                        .collect(),
                })
            })
            .collect();
        FeedbackView { buses }
    }
}

/// A bus strip's name as the operator gave it, else as the desk calls it (`aux 2`).
pub fn bus_label(s: &Settings, strip: usize) -> String {
    s.bus(strip)
        .map(|b| b.name.trim())
        .filter(|n| !n.is_empty())
        .map_or_else(|| bus_strip_name(strip), str::to_owned)
}

/// A frequency in words: `2.5 kHz`, `125 Hz`.
pub fn hz_text(hz: f32) -> String {
    if hz >= 1000.0 {
        let k = format!("{:.2}", hz / 1000.0);
        let k = k.trim_end_matches('0').trim_end_matches('.');
        format!("{k} kHz")
    } else {
        format!("{hz:.0} Hz")
    }
}

/// The state's `feedback` (`GET /api/v1/feedback`; [`crate::Console::feedback`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FeedbackView {
    /// Each bus strip watched (and any still holding notches), in strip order.
    pub buses: Vec<BusFeedback>,
}

/// One bus's rings and notches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BusFeedback {
    /// Its place among the bus strips (the state's `bus_names`, the meters' `bus_late`).
    pub strip: usize,
    /// The bus as the desk calls it: `main`, `aux 2`, `group 1`, `matrix 3`, `fx 1`,
    /// `stream`, `headphones`.
    pub bus: String,
    /// Its name (the desk's own where it has none).
    pub name: String,
    pub mode: FeedbackMode,
    /// The rings found and still heard, the loudest first.
    pub rings: Vec<Ring>,
    /// The notches placed, by place.
    pub notches: Vec<Notch>,
}

/// A ring.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Ring {
    pub hz: f32,
    /// Its level in the bus's sound after its fader, dBFS.
    pub level_db: f32,
}

/// A notch.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Notch {
    pub hz: f32,
    /// How deep it cuts, dB.
    pub depth_db: f32,
}

/// One notch as the clock thread plays it.
#[derive(Clone)]
struct NotchSlot {
    /// As it plays now: its frequency, Q and cut (dB, 0: flat).
    hz: f32,
    q: f32,
    now_db: f32,
    /// As it is to play: a new frequency or width waits for the cut to glide out.
    want_hz: f32,
    want_q: f32,
    want_db: f32,
    /// A filter a side.
    filters: [Filter; 2],
}

/// A bus's feedback notches (§M.31), apart from its EQ: narrow bells cut at the rings
/// found, gliding in and out. Made with the bus; nothing made or freed while it plays.
#[derive(Clone)]
pub struct NotchBank {
    slots: [NotchSlot; MAX_NOTCHES],
    /// A notch cuts or moves: run.
    busy: bool,
}

impl NotchBank {
    pub fn new(rate: f32) -> NotchBank {
        let q = FeedbackSettings::default().notch_q;
        let slot = NotchSlot {
            hz: 1000.0,
            q,
            now_db: 0.0,
            want_hz: 1000.0,
            want_q: q,
            want_db: 0.0,
            filters: [
                Filter::new(Shape::Peak, rate, 1000.0, 0.0, q),
                Filter::new(Shape::Peak, rate, 1000.0, 0.0, q),
            ],
        };
        NotchBank {
            slots: std::array::from_fn(|_| slot.clone()),
            busy: false,
        }
    }

    /// The notches to play, by place: (Hz, depth dB), each `q` wide; off the clock thread.
    pub fn set(&mut self, targets: &[Option<(f32, f32)>; MAX_NOTCHES], q: f32) {
        for (slot, target) in self.slots.iter_mut().zip(targets) {
            match target {
                Some((hz, depth)) => {
                    slot.want_hz = *hz;
                    slot.want_db = depth.max(0.0);
                }
                None => slot.want_db = 0.0,
            }
            slot.want_q = q;
            // Flat now: its new frequency and width at once.
            if slot.now_db == 0.0 {
                slot.hz = slot.want_hz;
                slot.q = slot.want_q;
            }
            self.busy |= slot.want_db != 0.0 || slot.now_db != 0.0;
        }
    }

    /// The notches as they play now: (Hz, cut dB) by place.
    pub fn now(&self) -> [(f32, f32); MAX_NOTCHES] {
        std::array::from_fn(|j| (self.slots[j].hz, self.slots[j].now_db))
    }

    /// A block of the bus's two sides through the notches (nothing done while none cuts).
    pub fn run(&mut self, rate: f32, left: &mut [f32], right: &mut [f32]) {
        if !self.busy {
            return;
        }
        let step = GLIDE_DB_PER_S / rate;
        let mut busy = false;
        for slot in &mut self.slots {
            if slot.now_db == 0.0 && slot.want_db == 0.0 {
                continue;
            }
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                let moving = slot.hz != slot.want_hz || slot.q != slot.want_q;
                let target = if moving { 0.0 } else { slot.want_db };
                if slot.now_db != target {
                    slot.now_db = if (target - slot.now_db).abs() <= step {
                        target
                    } else {
                        slot.now_db + step.copysign(target - slot.now_db)
                    };
                    if moving && slot.now_db == 0.0 {
                        slot.hz = slot.want_hz;
                        slot.q = slot.want_q;
                    }
                    for f in &mut slot.filters {
                        f.retune(Shape::Peak, rate, slot.hz, -slot.now_db, slot.q);
                    }
                }
                if slot.now_db != 0.0 {
                    *l = slot.filters[0].run(*l);
                    *r = slot.filters[1].run(*r);
                }
            }
            busy |= slot.now_db != 0.0 || slot.want_db != 0.0;
        }
        self.busy = busy;
    }
}

#[cfg(test)]
mod tests;
