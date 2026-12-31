//! A card's clock, fitted to the site's.
//!
//! A sound card counts frames by its own crystal. To give its sound a place on the
//! site's timeline, the engine must know at what time each frame is taken or heard. All
//! it is told is, at each call from the card, how many frames have passed and what time
//! it is now. Such a call is never early and often late, by a little or by a lot.
//!
//! So the fit follows the **earliest** calls. Time is cut into windows; of each window
//! only the call that came earliest against the line so far is kept. Under the kept
//! calls of the last minute a straight line is laid that touches the earliest of
//! them and has none below it: its slope is the card's drift. A late call, however
//! late, moves nothing, and neither does a card whose calls come by a coarse timer and
//! so run late by a share that comes and goes.
//!
//! When even the earliest call of two windows running is far off the line, the card has
//! lost frames or the clock has stepped: the line is moved to where the calls are now,
//! with the slope it had, and the fit says so.
//!
//! The same fit follows a source on another clock by when its blocks arrive. There a
//! network lies between, and the figures for a card are wrong: a network that is slower
//! for a second is lateness, to be learned, and not another clock. Such a fit is made
//! with [`FitSettings::over_network`].

use crate::time::Ns;
use std::collections::VecDeque;

/// How a card's clock is fitted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FitSettings {
    /// The length of a window, in nanoseconds.
    pub window_ns: i64,
    /// How many windows the line is laid through.
    pub windows: usize,
    /// The most drift that is believed, in parts in a million, either way.
    pub most_ppm: f64,
    /// When the earliest call of two windows running is off the line by more than this,
    /// in nanoseconds, the fit starts again.
    pub break_ns: i64,
    /// The most the line is set later when it is laid again, in nanoseconds a second; 0:
    /// as much as the calls say. (Earlier is always taken at once.)
    pub most_rise_ns_per_s: i64,
    /// How many of the newest windows tell that the clock runs at another pace than
    /// before, once they lie on a line of their own; 0: this is not looked for. What was
    /// seen before them is then forgotten at once, not after all the windows.
    pub turn_windows: usize,
    /// What takes the place of some of these where a network lies between.
    pub network: NetworkFit,
}

/// How a clock is fitted by what arrives over a network ([`FitSettings::over_network`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NetworkFit {
    /// In place of [`FitSettings::break_ns`]: more than the least a busy network is late
    /// by for a second (a few milliseconds, some tens on a bad radio link), and less than
    /// what a clock that is set or a sender that starts again is off by.
    pub break_ns: i64,
    /// In place of [`FitSettings::most_rise_ns_per_s`]. A way that got slower for good
    /// moves the line in the end, when the last blocks that came the quicker way are
    /// forgotten. All of it at once would be heard as a break; this slowly it is not.
    pub most_rise_ns_per_s: i64,
    /// For a source whose clock was found to slide ([`FitSettings::of_slide`]), in place
    /// of [`FitSettings::most_ppm`]: such a clock is broken, and runs as far off as it
    /// likes. (No more than the converter can follow, 50,000.)
    pub slide_most_ppm: f64,
    /// The same in place of [`FitSettings::windows`]: its pace may change at any time.
    pub slide_windows: usize,
    /// The same in place of [`FitSettings::turn_windows`].
    pub slide_turn_windows: usize,
}

impl Default for NetworkFit {
    fn default() -> Self {
        Self {
            break_ns: 60_000_000,
            most_rise_ns_per_s: 500_000,
            slide_most_ppm: 20_000.0,
            slide_windows: 32,
            slide_turn_windows: 7,
        }
    }
}

impl FitSettings {
    /// The same for a source whose blocks come over a network.
    pub fn over_network(self) -> Self {
        Self {
            break_ns: self.network.break_ns,
            most_rise_ns_per_s: self.network.most_rise_ns_per_s,
            ..self
        }
    }

    /// The same for a source whose clock was found to slide.
    pub fn of_slide(self) -> Self {
        Self {
            most_ppm: self.network.slide_most_ppm.max(self.most_ppm),
            windows: self.network.slide_windows,
            turn_windows: self.network.slide_turn_windows,
            ..self
        }
    }
}

impl Default for FitSettings {
    fn default() -> Self {
        Self {
            window_ns: 500_000_000,
            windows: 128,
            most_ppm: 1_000.0,
            break_ns: 2_000_000,
            most_rise_ns_per_s: 0,
            turn_windows: 0,
            network: NetworkFit::default(),
        }
    }
}

/// From how many kept calls on the slope is taken from them.
const LEAST_FOR_SLOPE: usize = 4;

/// The same after the calls were let go of with a slope in hand.
const AFTER_FORGET: usize = 60;

/// How far another pace must be from the one in force to be taken for one, as a share, and
/// how far the calls of before must lie off the line of the newest, in nanoseconds: more
/// than a network's jitter makes of a steady clock.
const TURN_PACE: f64 = 500e-6;
const TURN_OFF_NS: f64 = 2e6;
/// How far the newest calls may lie off their own line then, in nanoseconds.
const TURN_BEND_NS: f64 = 1e6;

/// The fit of one card. See the module's text.
#[derive(Clone, Debug)]
pub struct Fit {
    settings: FitSettings,
    /// One frame's nominal length in nanoseconds.
    period: f64,
    /// Where frames and times are counted from.
    origin: Option<(i64, Ns)>,
    /// The line: frame `x` (from the origin) is at `offset + x * period * (1 + drift)`.
    offset: f64,
    drift: f64,
    /// The earliest call of the running window: frame, time, and how far off the line.
    best: Option<(f64, f64, f64)>,
    window_begin: Ns,
    window_end: Ns,
    /// When the newest window began whose earliest call was on the line.
    on_line: Ns,
    /// The last time the fit started again ([`Fit::broke`]).
    broke: Option<(Ns, i64)>,
    kept: VecDeque<(f64, f64)>,
    /// Room for [`Fit::under`]'s work, so that it takes no memory on a sound thread.
    hull: Vec<(f64, f64)>,
    off_line: u32,
    restarts: u64,
    turns: u64,
    /// From how many kept calls on the slope is taken: more after [`Fit::forget`],
    /// which keeps a slope that was good.
    least: usize,
}

impl Fit {
    /// For a card of nominally `rate` frames a second.
    pub fn new(rate: u32, settings: FitSettings) -> Self {
        let settings = FitSettings {
            window_ns: settings.window_ns.clamp(1_000_000, 60_000_000_000),
            windows: settings.windows.clamp(LEAST_FOR_SLOPE, 4_096),
            most_ppm: settings.most_ppm.abs().min(100_000.0),
            break_ns: settings.break_ns.max(1_000),
            ..settings
        };
        Self {
            settings,
            period: 1e9 / f64::from(rate.max(1)),
            origin: None,
            offset: 0.0,
            drift: 0.0,
            best: None,
            window_begin: 0,
            window_end: 0,
            on_line: 0,
            broke: None,
            kept: VecDeque::with_capacity(settings.windows + 1),
            hull: Vec::with_capacity(settings.windows + 1),
            off_line: 0,
            restarts: 0,
            turns: 0,
            least: LEAST_FOR_SLOPE,
        }
    }

    /// Goes on where `old` is, for the same card. Takes no memory if the two were made with
    /// the same settings.
    pub(crate) fn go_on_from(&mut self, old: &Fit) {
        let mut kept = std::mem::take(&mut self.kept);
        kept.clear();
        kept.extend(old.kept.iter().copied());
        // (Room to work in, and nothing else.)
        let hull = std::mem::take(&mut self.hull);
        *self = Self { kept, hull, ..*old };
    }

    /// A fit that begins with calls seen before: each a count of frames and its moment, in
    /// order, a window or so apart, and each the earliest of its time. It has its line at
    /// once.
    pub fn of_seen(
        rate: u32,
        settings: FitSettings,
        seen: impl IntoIterator<Item = (i64, Ns)>,
    ) -> Self {
        let mut fit = Self::new(rate, settings);
        for (frame, at) in seen {
            if fit.origin.is_none() {
                fit.begin(frame, at);
            }
            let Some((frame0, at0)) = fit.origin else {
                continue;
            };
            if fit.kept.len() == fit.settings.windows {
                fit.kept.pop_front();
            }
            fit.kept
                .push_back(((frame - frame0) as f64, (at - at0) as f64));
            fit.window_begin = at;
            fit.on_line = at;
            fit.window_end = at + i128::from(fit.settings.window_ns);
        }
        fit.lay();
        fit
    }

    /// Notes a call: `frame` is the card's count at the moment `at`. For an input that is
    /// the frame after the last one taken; for an output, the frame that is being heard.
    /// Allow for the card's own delay in `at` if it is known.
    pub fn note(&mut self, frame: i64, at: Ns) {
        let Some((frame0, at0)) = self.origin else {
            self.begin(frame, at);
            return;
        };
        let x = (frame - frame0) as f64;
        let y = (at - at0) as f64;
        let mut off = y - self.line(x);
        // A call cannot be early. While the line is young it is set down on such a call
        // at once, and what was seen before lies that much further above it.
        if off < 0.0 && self.kept.len() < LEAST_FOR_SLOPE {
            self.offset += off;
            if let Some(best) = &mut self.best {
                best.2 -= off;
            }
            off = 0.0;
        }
        if self.best.is_none_or(|(_, _, best)| off < best) {
            self.best = Some((x, y, off));
        }
        let window = i128::from(self.settings.window_ns);
        if self.window_end - at > 2 * window {
            // The time went back: the running window would last until it is there again.
            self.window_end = at + window;
        }
        if at >= self.window_end {
            self.close(at);
        }
    }

    /// The line is another from the call `frame` at the moment `at` on, and keeps its slope:
    /// the clock `at` is read from is another, or was set, and the card's frames are as long
    /// as before.
    pub fn begin_again(&mut self, frame: i64, at: Ns) {
        let drift = self.drift;
        self.begin(frame, at);
        self.drift = drift;
        self.keep_slope();
    }

    fn begin(&mut self, frame: i64, at: Ns) {
        self.origin = Some((frame, at));
        self.offset = 0.0;
        self.drift = 0.0;
        self.best = None;
        self.kept.clear();
        self.off_line = 0;
        self.least = LEAST_FOR_SLOPE;
        self.window_begin = at;
        self.on_line = at;
        self.window_end = at + i128::from(self.settings.window_ns);
    }

    /// A window ends: its earliest call is kept and the line is laid again.
    fn close(&mut self, at: Ns) {
        let window = i128::from(self.settings.window_ns);
        self.window_end = (self.window_end + window).max(at + window / 2);
        let began = std::mem::replace(&mut self.window_begin, at);
        let Some((x, y, _)) = self.best.take() else {
            return;
        };
        // Against the line as it is now.
        let was = self.line(x);
        let off = y - was;
        let on_line = off.abs() <= self.settings.break_ns as f64;
        if !on_line && self.kept.len() >= LEAST_FOR_SLOPE {
            self.off_line += 1;
            if self.off_line >= 2 {
                // The card lost frames or the clock stepped: the line is set down
                // where the calls are now, on this window's earliest and not on one
                // call, and keeps its slope, which the step did not change.
                self.restarts += 1;
                self.broke = Some((self.on_line, off as i64));
                self.on_line = began;
                self.forget();
                self.offset = y - x * self.period * (1.0 + self.drift);
                self.kept.push_back((x, y));
            }
            return;
        }
        self.off_line = 0;
        if on_line {
            self.on_line = began;
        }
        if self.kept.len() == self.settings.windows {
            self.kept.pop_front();
        }
        self.kept.push_back((x, y));
        let turned = self.turned();
        self.lay();
        if self.settings.most_rise_ns_per_s > 0 && !turned {
            let most = self.settings.most_rise_ns_per_s as f64 * self.settings.window_ns as f64;
            let over = self.line(x) - was - most * 1e-9;
            self.offset -= over.max(0.0);
        }
    }

    /// Lays the line under the kept calls.
    fn lay(&mut self) {
        if self.kept.is_empty() {
            return;
        }
        if self.kept.len() >= self.least
            && let Some(slope) = self.under()
        {
            let most = self.settings.most_ppm * 1e-6;
            self.drift = (slope / self.period - 1.0).clamp(-most, most);
        }
        let slope = self.period * (1.0 + self.drift);
        self.offset = self
            .kept
            .iter()
            .map(|(x, y)| y - x * slope)
            .fold(f64::INFINITY, f64::min);
    }

    /// Whether the clock runs at another pace since the newest windows
    /// ([`FitSettings::turn_windows`]). What was kept from before them is then gone.
    fn turned(&mut self) -> bool {
        let new = self.settings.turn_windows;
        if new < LEAST_FOR_SLOPE || self.kept.len() <= new {
            return false;
        }
        let old = self.kept.len() - new;
        let (ax, ay) = self.kept[old];
        let (bx, by) = self.kept[self.kept.len() - 1];
        if bx <= ax {
            return false;
        }
        let slope = (by - ay) / (bx - ax);
        let off = |(x, y): (f64, f64)| (y - ay - (x - ax) * slope).abs();
        let bend = self
            .kept
            .iter()
            .skip(old)
            .map(|p| off(*p))
            .fold(0.0, f64::max);
        let turned = (slope / self.period - 1.0 - self.drift).abs() > TURN_PACE
            && bend <= TURN_BEND_NS
            && off(self.kept[0]) > TURN_OFF_NS.max(4.0 * bend);
        if turned {
            self.kept.drain(..old);
            self.least = LEAST_FOR_SLOPE;
            self.turns += 1;
        }
        turned
    }

    /// The slope of the line that lies under all the kept calls and touches them below
    /// their middle: the edge there of the shape drawn tightly around them from below.
    /// Calls that came late lie above it and do not move it, however many they are.
    fn under(&mut self) -> Option<f64> {
        let hull = &mut self.hull;
        hull.clear();
        for &(x, y) in &self.kept {
            while let [.., (ax, ay), (bx, by)] = hull[..] {
                // The last point lies on or above the way from the one before to the new.
                if (bx - ax) * (y - ay) - (by - ay) * (x - ax) > 0.0 {
                    break;
                }
                hull.pop();
            }
            hull.push((x, y));
        }
        let middle = self.kept.iter().map(|p| p.0).sum::<f64>() / self.kept.len() as f64;
        let edge = hull
            .windows(2)
            .find(|e| e[1].0 >= middle)
            .or(hull.windows(2).last())?;
        let run = edge[1].0 - edge[0].0;
        (run > 0.0).then(|| (edge[1].1 - edge[0].1) / run)
    }

    fn line(&self, x: f64) -> f64 {
        self.offset + x * self.period * (1.0 + self.drift)
    }

    /// The time of a frame (which may lie between two). `None` before the first call.
    pub fn time_of(&self, frame: f64) -> Option<Ns> {
        let (frame0, at0) = self.origin?;
        Some(at0 + self.line(frame - frame0 as f64).round() as i128)
    }

    /// The card's count at a time. `None` before the first call.
    pub fn frame_at(&self, at: Ns) -> Option<f64> {
        let (frame0, at0) = self.origin?;
        let y = (at - at0) as f64;
        Some(frame0 as f64 + (y - self.offset) / (self.period * (1.0 + self.drift)))
    }

    /// How much slower than its nominal rate the card runs, in parts in a million (below
    /// 0: faster). 0 until there is enough to tell.
    pub fn ppm(&self) -> f64 {
        self.drift * 1e6
    }

    /// Whether the drift is taken from what was seen (after a few windows).
    pub fn settled(&self) -> bool {
        self.kept.len() >= LEAST_FOR_SLOPE
    }

    /// How often the fit had to start again.
    pub fn restarts(&self) -> u64 {
        self.restarts
    }

    /// The last time it had to: from when on calls were off the line it had (or a little
    /// before), and by how much the line was moved, in nanoseconds (above 0: later).
    pub fn broke(&self) -> Option<(Ns, i64)> {
        self.broke
    }

    /// How often the clock was found to run at another pace than before
    /// ([`FitSettings::turn_windows`]). The line lies elsewhere from then on, at once.
    pub fn turns(&self) -> u64 {
        self.turns
    }

    /// Lets go of the calls kept so far and keeps the line: it is set down again on
    /// the calls from here on, a window at a time, without a step from one late call,
    /// and keeps its slope until there are enough of them to take a better one from.
    /// For when what was seen so far is not like what comes: a card's first moments, a
    /// card that lost frames.
    pub fn forget(&mut self) {
        self.kept.clear();
        self.best = None;
        self.off_line = 0;
        self.keep_slope();
    }

    /// The slope in hand, if there is one, holds until many calls say better.
    fn keep_slope(&mut self) {
        if self.drift != 0.0 {
            self.least = AFTER_FORGET.min(self.settings.windows);
        }
    }

    /// Forgets everything: the next call starts a new fit.
    pub fn reset(&mut self) {
        self.origin = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound_bench::rng::Rng;

    const RATE: u32 = 48_000;
    const BLOCK: i64 = 64;

    /// A card that runs `ppm` slow and whose frame 0 is at `start`: the true time of a
    /// frame.
    fn truth(frame: f64, ppm: f64, start: Ns) -> Ns {
        start + (frame * 1e9 / f64::from(RATE) * (1.0 + ppm * 1e-6)).round() as i128
    }

    /// Runs a card for `seconds`: each call comes after its block, late by a little
    /// always and by milliseconds sometimes. Gives the fit and the frames passed.
    fn run(fit: &mut Fit, from: i64, seconds: i64, ppm: f64, start: Ns, seed: u64) -> i64 {
        let mut rng = Rng::new(seed);
        let blocks = seconds * i64::from(RATE) / BLOCK;
        for k in 0..blocks {
            let frame = from + (k + 1) * BLOCK;
            let mut late = 20_000.0 + rng.unit() * 150_000.0;
            if rng.chance(0.01) {
                late += rng.unit() * 8e6;
            }
            fit.note(frame, truth(frame as f64, ppm, start) + late as i128);
        }
        from + blocks * BLOCK
    }

    #[test]
    fn the_line_follows_the_earliest_calls_and_finds_the_drift() {
        for ppm in [0.0, 73.0, -120.0] {
            let start: Ns = 1_800_000_000_000_000_000;
            let mut fit = Fit::new(RATE, FitSettings::default());
            assert_eq!(fit.time_of(0.0), None);
            let frames = run(&mut fit, 0, 60, ppm, start, 7);
            assert!(fit.settled());
            assert!((fit.ppm() - ppm).abs() < 1.0, "{ppm}: found {}", fit.ppm());
            // The time of a frame: the true one, and the least a call is late (20 µs),
            // within a microsecond.
            for frame in [frames as f64, frames as f64 + 480.5] {
                let off = fit.time_of(frame).unwrap() - truth(frame, ppm, start);
                assert!((19_000..21_000).contains(&off), "{ppm}: off by {off} ns");
                let back = fit.frame_at(fit.time_of(frame).unwrap()).unwrap();
                assert!((back - frame).abs() < 1e-3, "{back} for {frame}");
            }
            assert_eq!(fit.restarts(), 0);
        }
    }

    #[test]
    fn from_the_first_call_there_is_a_line_and_it_only_gets_better() {
        let start: Ns = 5_000_000_000;
        let mut fit = Fit::new(RATE, FitSettings::default());
        let frames = run(&mut fit, 0, 1, 50.0, start, 3);
        assert!(!fit.settled());
        let off = fit.time_of(frames as f64).unwrap() - truth(frames as f64, 50.0, start);
        // Off by no more than what 50 parts in a million make in a second.
        assert!((-50_000..80_000).contains(&off), "off by {off} ns");
    }

    #[test]
    fn a_card_that_loses_frames_is_fitted_again() {
        let start: Ns = 0;
        let mut fit = Fit::new(RATE, FitSettings::default());
        let frames = run(&mut fit, 0, 20, 10.0, start, 5);
        // 10 ms of frames are lost: the count is behind from here on.
        let late_start = start + 10_000_000;
        let frames = run(&mut fit, frames, 20, 10.0, late_start, 6);
        assert_eq!(fit.restarts(), 1);
        let off = fit.time_of(frames as f64).unwrap() - truth(frames as f64, 10.0, late_start);
        assert!((18_500..21_500).contains(&off), "off by {off} ns");
        assert!((fit.ppm() - 10.0).abs() < 2.0, "{}", fit.ppm());
    }

    /// All blocks 5 ms later for two seconds in every ten: over a network the line stays
    /// where it was, drift and all. (With a card's figures it is moved each time.)
    #[test]
    fn a_network_that_is_slower_for_a_while_moves_no_line() {
        for ppm in [0.0, 50.0] {
            let card = FitSettings::default();
            for (settings, stays) in [(card.over_network(), true), (card, false)] {
                let mut fit = Fit::new(RATE, settings);
                let mut frames = 0;
                for second in 0..60 {
                    let late = if second % 10 >= 8 { 5_000_000 } else { 0 };
                    frames = run(&mut fit, frames, 1, ppm, late, 100 + second);
                    if stays && second >= 5 {
                        let off =
                            fit.time_of(frames as f64).unwrap() - truth(frames as f64, ppm, 0);
                        assert!((15_000..25_000).contains(&off), "{second}: off by {off} ns");
                    }
                }
                assert_eq!(fit.restarts() == 0, stays, "{ppm}");
                if stays {
                    assert!((fit.ppm() - ppm).abs() < 1.0, "{ppm}: {}", fit.ppm());
                }
            }
        }
    }

    /// A network that gets 5 ms slower for good: the line goes there in the end, never
    /// faster than is allowed.
    #[test]
    fn a_way_that_stays_slower_moves_the_line_slowly() {
        let mut fit = Fit::new(RATE, FitSettings::default().over_network());
        let mut frames = run(&mut fit, 0, 20, 0.0, 0, 1);
        let off = |fit: &Fit, frames: i64| {
            fit.time_of(frames as f64).unwrap() - truth(frames as f64, 0.0, 0)
        };
        let mut before = off(&fit, frames);
        for second in 0..120 {
            frames = run(&mut fit, frames, 1, 0.0, 5_000_000, 2 + second);
            let now = off(&fit, frames);
            // (Half a millisecond, and the slope it has meanwhile.)
            assert!(now - before < 800_000, "{second}: {before} to {now}");
            before = now;
        }
        assert_eq!(fit.restarts(), 0);
        assert!((5_010_000..5_030_000).contains(&before), "{before}");
        assert!(fit.ppm().abs() < 1.0, "{}", fit.ppm());
    }

    /// The time steps ahead by 80 ms: the line is found again, and the fit says from when on
    /// the calls were off it, and by how much. The time goes back by an hour: found as soon.
    #[test]
    fn a_step_of_the_time_is_told_with_its_beginning() {
        for (step, soon) in [
            (80_000_000i128, 1_600_000_000),
            (-3_600_000_000_000, 1_600_000_000),
        ] {
            let start: Ns = 7_200_000_000_000;
            let mut fit = Fit::new(RATE, FitSettings::default().over_network());
            let mut frames = run(&mut fit, 0, 20, 10.0, start, 5);
            assert_eq!(fit.broke(), None);
            let stepped = truth(frames as f64, 10.0, start) + step;
            let mut found = None;
            for _ in 0..3 * i64::from(RATE) / BLOCK {
                frames += BLOCK;
                let now = truth(frames as f64, 10.0, start + step) + 20_000;
                fit.note(frames, now);
                if fit.restarts() == 1 {
                    found.get_or_insert(now - stepped);
                }
            }
            assert!(
                found.is_some_and(|after| after <= soon),
                "{step}: {found:?}"
            );
            let (from, by) = fit.broke().expect("it started again");
            assert!((i128::from(by) - step).abs() < 1_000_000, "{step}: {by}");
            if step > 0 {
                let before = stepped - step - from;
                assert!((0..=1_100_000_000).contains(&before), "{before} before");
            }
            let off =
                fit.time_of(frames as f64).unwrap() - truth(frames as f64, 10.0, start + step);
            assert!((-1_000_000..1_000_000).contains(&off), "{step}: {off}");
        }
    }

    /// Set down again on another clock, the line is there at once and has its slope.
    #[test]
    fn a_line_laid_on_another_clock_keeps_its_slope() {
        let mut fit = Fit::new(RATE, FitSettings::default().over_network());
        let frames = run(&mut fit, 0, 20, 40.0, 0, 5);
        let other: Ns = 1_800_000_000_000_000_000;
        fit.begin_again(frames, truth(frames as f64, 40.0, other));
        assert!((fit.ppm() - 40.0).abs() < 1.0, "{}", fit.ppm());
        let frames = run(&mut fit, frames, 5, 40.0, other, 6);
        let off = fit.time_of(frames as f64).unwrap() - truth(frames as f64, 40.0, other);
        assert!((-5_000..30_000).contains(&off), "off by {off} ns");
        assert_eq!(fit.restarts(), 0);
    }

    /// A clock that slides by a hundredth: a fit that begins with the last three seconds
    /// of it has its line and its pace at once, and when the slide ends it follows within
    /// five seconds.
    #[test]
    fn a_slide_is_followed_from_what_was_seen_of_it_and_when_it_ends() {
        const SLIDE: f64 = 10_000.0;
        let seen = (0..7i64).map(|i| {
            let frame = 24_000 * i;
            (frame, truth(frame as f64, SLIDE, 0))
        });
        let settings = FitSettings::default().over_network().of_slide();
        let mut fit = Fit::of_seen(RATE, settings, seen);
        assert!((fit.ppm() - SLIDE).abs() < 1.0, "{}", fit.ppm());
        let mut frames = 144_000;
        let off = |fit: &Fit, frames: i64, ppm: f64, start: Ns| {
            fit.time_of(frames as f64).unwrap() - truth(frames as f64, ppm, start)
        };
        for second in 0..20 {
            frames = run(&mut fit, frames, 1, SLIDE, 0, 40 + second);
            let off = off(&fit, frames, SLIDE, 0);
            assert!((-300_000..300_000).contains(&off), "{second}: {off} ns");
        }
        // From here on its frames are as long as they should be.
        let start = truth(frames as f64, SLIDE, 0) - truth(frames as f64, 0.0, 0);
        for second in 0..20 {
            frames = run(&mut fit, frames, 1, 0.0, start, 70 + second);
            let off = off(&fit, frames, 0.0, start);
            // (Meanwhile late, by no more than the slide makes in a second: never early.)
            assert!((-300_000..11_000_000).contains(&off), "{second}: {off} ns");
            assert!(second < 5 || off < 400_000, "{second}: {off} ns");
        }
        assert_eq!((fit.restarts(), fit.turns()), (0, 1));
        assert!(fit.ppm().abs() < 100.0, "{}", fit.ppm());
    }
}
