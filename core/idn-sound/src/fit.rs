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
//! A card that says itself that it lost frames is not waited for so long
//! ([`Fit::lost_frames`]): the line is moved to its next call at once, and once more, to
//! where its calls really are, when they have come evenly again
//! ([`FitSettings::settle_ns`]).
//!
//! The same fit follows a source on another clock by when its blocks arrive. There a
//! network lies between, and the figures for a card are wrong: a network that is slower
//! for a second is lateness, to be learned, and not another clock. Such a fit is made
//! with [`FitSettings::over_network`]. A smaller step is followed there too, once it has
//! stayed: when for some windows running every earliest call is off the line by as much
//! ([`FitSettings::step_windows`]). And a source that made no sound for a while, because it
//! paused or its own time was set back, is followed sooner than a line that broke: a network
//! that held its blocks up hands them all on at once, so blocks that come at their usual pace
//! after such a gap were made that much later ([`FitSettings::resume_ns`]). That is about the
//! line alone, and after a short gap too; what the playing end makes of a long one is said in
//! [`crate::pause`].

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
    /// How long a card that lost frames ([`Fit::lost_frames`]) is watched before its line is
    /// set down for good, in nanoseconds: on the earliest call of the second half of that
    /// time. In the first half its buffer fills again, and it says that it holds less than
    /// it does. 0: its next call alone counts.
    pub settle_ns: i64,
    /// A step of less than [`FitSettings::break_ns`] is looked for from this on, in
    /// nanoseconds.
    pub step_least_ns: i64,
    /// For how many windows running the earliest call must be later than the line by as much
    /// each time, to within a quarter, until the line is set down there; 0: such a step is
    /// not looked for. A step that is taken back after it was followed doubles this, up to
    /// half of [`FitSettings::windows`]: it was the way here, which is slower at times. A step
    /// the other way is followed at once, since no call is early.
    pub step_windows: usize,
    /// After a gap that makes a call later than the line by [`FitSettings::break_ns`] or more:
    /// for how long the calls after it must come at their usual pace, in nanoseconds, until
    /// the line is set down there; 0: only a line that is broken is.
    pub resume_ns: i64,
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
    /// In place of [`FitSettings::step_least_ns`]: more than a network that stays as it is
    /// makes its quickest blocks differ by.
    pub step_least_ns: i64,
    /// In place of [`FitSettings::step_windows`]: longer than a network is mostly busy
    /// without a quick block in between.
    pub step_windows: usize,
    /// In place of [`FitSettings::resume_ns`]: longer than a network takes to hand on what it
    /// held up, and long enough for a few of the longest blocks.
    pub resume_ns: i64,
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
            step_least_ns: 8_000_000,
            step_windows: 6,
            resume_ns: 200_000_000,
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
            step_least_ns: self.network.step_least_ns,
            step_windows: self.network.step_windows,
            resume_ns: self.network.resume_ns,
            ..self
        }
    }

    /// The same for a source whose clock was found to slide.
    pub fn of_slide(self) -> Self {
        Self {
            most_ppm: self.network.slide_most_ppm.max(self.most_ppm),
            windows: self.network.slide_windows,
            turn_windows: self.network.slide_turn_windows,
            step_windows: 0,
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
            settle_ns: 100_000_000,
            step_least_ns: 0,
            step_windows: 0,
            resume_ns: 0,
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

/// Windows running whose earliest calls are later than the line by as much each time.
#[derive(Clone, Copy, Debug)]
struct Above {
    windows: usize,
    /// The least and the most they were later by, in nanoseconds.
    least: f64,
    most: f64,
    /// [`Fit::on_line`] before the first of them.
    from: Ns,
}

/// The calls since a gap after which they were later than the line.
#[derive(Clone, Copy, Debug)]
struct Paused {
    since: Ns,
    /// In the first half of [`FitSettings::resume_ns`] and in the second: how many calls, and
    /// how much later than the line the earliest was, in nanoseconds.
    calls: [u32; 2],
    least: [f64; 2],
    /// The earliest of all: frame, time, and how far off the line.
    best: (f64, f64, f64),
}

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
    /// A step that may be one, how many windows it takes to be sure of it
    /// ([`FitSettings::step_windows`]), and how far the last one was that was followed, in
    /// nanoseconds, until it is taken back.
    above: Option<Above>,
    sure_after: usize,
    stepped: Option<f64>,
    /// The call before, and a gap that may have been a pause.
    last: Option<(f64, f64)>,
    paused: Option<Paused>,
    kept: VecDeque<(f64, f64)>,
    /// Room for [`Fit::under`]'s work, so that it takes no memory on a sound thread.
    hull: Vec<(f64, f64)>,
    off_line: u32,
    restarts: u64,
    turns: u64,
    /// The calls before were let go of, and none has come since: a window begins with the
    /// next, so that not one late call alone says where the line lies.
    forgot: bool,
    /// The card lost frames, and has not called since.
    lost: bool,
    /// Until when its calls are watched after that ([`FitSettings::settle_ns`]).
    settles: Option<Ns>,
    /// How often the line was moved at once, and how often it had lain too late until then.
    steps: u64,
    sooner: u64,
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
            above: None,
            sure_after: settings.step_windows,
            stepped: None,
            last: None,
            paused: None,
            kept: VecDeque::with_capacity(settings.windows + 1),
            hull: Vec::with_capacity(settings.windows + 1),
            off_line: 0,
            restarts: 0,
            turns: 0,
            forgot: false,
            lost: false,
            settles: None,
            steps: 0,
            sooner: 0,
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
        if std::mem::take(&mut self.lost) {
            // (Nor is what comes a step back from one that was followed, or a gap.)
            (self.stepped, self.last) = (None, None);
            self.forget();
            if (y - self.line(x)).abs() > self.settings.break_ns as f64 {
                self.begin_again(frame, at);
                self.steps += 1;
            }
            let settle = self.settings.settle_ns;
            self.settles = (settle > 0).then(|| at + Ns::from(settle));
            return;
        }
        if let Some(end) = self.settles {
            self.settle(x, y, at, end);
            return;
        }
        if std::mem::take(&mut self.forgot) {
            self.window_begin = at;
            self.window_end = at + Ns::from(self.settings.window_ns);
        }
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
        self.look_for_a_pause((x, y, off), at);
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
        (self.forgot, self.lost, self.settles) = (false, false, None);
        self.above = None;
        self.sure_after = self.settings.step_windows;
        self.stepped = None;
        (self.last, self.paused) = (None, None);
        self.least = LEAST_FOR_SLOPE;
        self.window_begin = at;
        self.on_line = at;
        self.window_end = at + i128::from(self.settings.window_ns);
    }

    /// A call while a card that lost frames is watched, until `end`. The line stays where it
    /// is until then; it is then set down on the earliest call of the second half.
    fn settle(&mut self, x: f64, y: f64, at: Ns, end: Ns) {
        let settle = Ns::from(self.settings.settle_ns);
        let left = end - at;
        if left > settle {
            // The time went back: it would last until it is there again.
            self.settles = Some(at + settle);
            return;
        }
        if left > settle / 2 {
            return;
        }
        let off = y - self.line(x);
        if self.best.is_none_or(|(_, _, best)| off < best) {
            self.best = Some((x, y, off));
        }
        if left > 0 {
            return;
        }
        self.settles = None;
        if let Some((x, y, off)) = self.best.take() {
            self.offset += off;
            self.kept.push_back((x, y));
            self.steps += 1;
        }
        self.forgot = false;
        self.window_begin = at;
        self.on_line = at;
        self.window_end = at + Ns::from(self.settings.window_ns);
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
                self.steps += 1;
                self.sooner += u64::from(off < 0.0);
                self.broke = Some((self.on_line, off as i64));
                self.on_line = began;
                self.let_go();
                self.offset = y - x * self.period * (1.0 + self.drift);
                self.kept.push_back((x, y));
            }
            return;
        }
        self.off_line = 0;
        if self.has_stepped((x, y), off, began) {
            return;
        }
        if on_line {
            self.on_line = began;
        }
        if self.kept.len() == self.settings.windows {
            self.kept.pop_front();
        }
        let anew = self.kept.is_empty();
        self.kept.push_back((x, y));
        let turned = self.turned();
        self.lay();
        if self.settings.most_rise_ns_per_s > 0 && !turned {
            let most = self.settings.most_rise_ns_per_s as f64 * self.settings.window_ns as f64;
            let over = self.line(x) - was - most * 1e-9;
            self.offset -= over.max(0.0);
        }
        if anew && (self.line(x) - was).abs() > self.settings.break_ns as f64 {
            // (Nothing holds it where it was: a card's first moments, or what came before
            // [`Fit::forget`], told the time wrong.)
            self.steps += 1;
        }
    }

    /// Sets the line down where the calls are after a gap, once it is known that nothing was
    /// held up in it: `call` is the newest (frame, time, how far off the line), at the moment
    /// `at`. What was held up comes all at once, and is caught up with the line then.
    fn look_for_a_pause(&mut self, call: (f64, f64, f64), at: Ns) {
        let for_ns = Ns::from(self.settings.resume_ns);
        if for_ns <= 0 {
            return;
        }
        let (x, y, off) = call;
        let before = self.last.replace((x, y));
        let breaks = self.settings.break_ns as f64;
        if off <= breaks {
            self.paused = None;
            return;
        }
        if self.paused.is_none() {
            // (Later than the one before by all of it: there was a gap.)
            let gap = before.map_or(0.0, |(x0, y0)| {
                y - y0 - (x - x0) * self.period * (1.0 + self.drift)
            });
            if gap < breaks || self.kept.len() < LEAST_FOR_SLOPE {
                return;
            }
        }
        let paused = self.paused.get_or_insert(Paused {
            since: at,
            calls: [0; 2],
            least: [f64::INFINITY; 2],
            best: call,
        });
        let passed = at - paused.since;
        let half = usize::from(passed >= for_ns / 2);
        paused.calls[half] += 1;
        paused.least[half] = paused.least[half].min(off);
        if off < paused.best.2 {
            paused.best = call;
        }
        if passed < for_ns {
            return;
        }
        let Paused {
            calls, least, best, ..
        } = *paused;
        self.paused = None;
        let even = (least[0] - least[1]).abs() <= breaks / 16.0;
        if calls.iter().any(|n| *n < 2) || !even {
            // (Still on the way to where they were, or not to be told: as a line that breaks.)
            return;
        }
        let (x, y, by) = best;
        self.restarts += 1;
        self.broke = Some((self.on_line, by as i64));
        self.on_line = at;
        self.let_go();
        self.offset += by;
        self.kept.push_back((x, y));
    }

    /// Whether the clock has stepped by less than breaks the line, by the earliest call of the
    /// window that `began` then, which is `off` the line. The line is then set down where the
    /// calls are now and keeps its slope: what was kept from before the step would tilt it.
    fn has_stepped(&mut self, call: (f64, f64), off: f64, began: Ns) -> bool {
        let least = self.settings.step_least_ns.max(0) as f64;
        if self.settings.step_windows == 0 || self.kept.len() < LEAST_FOR_SLOPE {
            self.above = None;
            return false;
        }
        if off < -least {
            if self.stepped.take().is_some_and(|by| -off > by / 2.0) {
                let most = (self.settings.windows / 2).max(self.sure_after);
                self.sure_after = self.sure_after.saturating_mul(2).min(most);
            }
            self.on_line = began;
            self.let_go();
            self.offset += off;
            self.kept.push_back(call);
            return true;
        }
        if off <= least {
            self.above = None;
            return false;
        }
        let first = Above {
            windows: 1,
            least: off,
            most: off,
            from: self.on_line,
        };
        let above = self
            .above
            .map(|a| Above {
                windows: a.windows + 1,
                least: a.least.min(off),
                most: a.most.max(off),
                ..a
            })
            .filter(|a| (a.most - a.least) * 4.0 <= a.least)
            .unwrap_or(first);
        self.above = Some(above);
        if above.windows < self.sure_after {
            return false;
        }
        self.restarts += 1;
        self.broke = Some((above.from, above.least as i64));
        self.on_line = began;
        // (Those since the step are of the new line.)
        let mut kept = std::mem::take(&mut self.kept);
        kept.drain(..kept.len().saturating_sub(above.windows - 1));
        self.let_go();
        self.kept = kept;
        self.offset += above.least;
        self.stepped = Some(above.least);
        if self.kept.len() == self.settings.windows {
            self.kept.pop_front();
        }
        self.kept.push_back(call);
        true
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

    /// How often the line was moved at once, not a little at a time: when it was found to be
    /// off the calls ([`Fit::restarts`]), when it was laid the first time after
    /// [`Fit::forget`] and lay elsewhere, and after the card lost frames
    /// ([`Fit::lost_frames`]). What is played by the line lies that much elsewhere from
    /// then on, and whoever plays it goes back to its delay at once
    /// ([`Player::at_once`](crate::play::Player::at_once)).
    ///
    /// Of a card, that is. The steps and pauses of a source that are only followed over a
    /// network ([`FitSettings::step_windows`], [`FitSettings::resume_ns`]) are not among them:
    /// no card's frames are heard elsewhere for those. ([`Fit::restarts`] tells of them.)
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// How often the line was found to lie too late ([`Fit::restarts`] with [`Fit::broke`]
    /// below 0): this machine's clock was set back, say. Until then a card seemed to hold its
    /// sound for longer than it does, by as much. Whoever holds the delay wanted lets go of it
    /// then ([`Held::begin_anew`](crate::delay::Held::begin_anew)): it was never needed.
    pub fn sooner(&self) -> u64 {
        self.sooner
    }

    /// Whether a card that lost frames is still watched ([`FitSettings::settle_ns`]).
    pub fn settling(&self) -> bool {
        self.settles.is_some()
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
    /// For when what was seen so far is not like what comes: a card's first moments. (A
    /// card that lost frames: [`Fit::lost_frames`].)
    pub fn forget(&mut self) {
        self.let_go();
        self.forgot = true;
    }

    /// The same where the line is set down anew right after it.
    fn let_go(&mut self) {
        self.kept.clear();
        self.best = None;
        self.off_line = 0;
        self.forgot = false;
        self.above = None;
        self.paused = None;
        self.keep_slope();
    }

    /// The card said that it lost frames: its count stands behind the time from here on. The
    /// line is moved to its next call at once, unless nothing was lost after all, and once
    /// more when its calls have settled ([`FitSettings::settle_ns`]). It keeps its slope.
    pub fn lost_frames(&mut self) {
        self.lost = true;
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

    /// A card that says it lost 60 ms is on its line again at its next call, and exactly there
    /// a tenth of a second later, though it says at first that it holds 6 ms less than it does.
    /// Its slope is kept.
    #[test]
    fn a_card_that_says_it_lost_frames_is_on_its_line_at_once() {
        for early in [0i128, 6_000_000] {
            let mut fit = Fit::new(RATE, FitSettings::default());
            let mut frames = run(&mut fit, 0, 20, 40.0, 0, 5);
            let start: Ns = 60_000_000;
            fit.lost_frames();
            for k in 0..20 * i64::from(RATE) / BLOCK {
                frames += BLOCK;
                let heard = truth(frames as f64, 40.0, start);
                let says = if k < 8 { early } else { 0 };
                fit.note(frames, heard + 20_000 - says);
                let off = fit.time_of(frames as f64).unwrap() - heard;
                let least = if k < 80 { -50_000 - early } else { -50_000 };
                assert!((least..100_000).contains(&off), "call {k}: off by {off} ns");
            }
            assert_eq!((fit.restarts(), fit.steps()), (0, 2), "{early}");
            assert!((fit.ppm() - 40.0).abs() < 2.0, "{}", fit.ppm());
        }
    }

    /// A card that tells of a fault and lost nothing stays on its line, also where its next
    /// call comes late.
    #[test]
    fn a_fault_that_lost_nothing_moves_no_line() {
        let mut fit = Fit::new(RATE, FitSettings::default());
        let mut frames = run(&mut fit, 0, 20, 40.0, 0, 5);
        fit.lost_frames();
        for k in 0..5 * i64::from(RATE) / BLOCK {
            frames += BLOCK;
            let heard = truth(frames as f64, 40.0, 0);
            let late = if k == 0 { 1_500_000 } else { 20_000 };
            fit.note(frames, heard + late);
            let off = fit.time_of(frames as f64).unwrap() - heard;
            assert!((-50_000..100_000).contains(&off), "call {k}: {off} ns");
        }
        assert_eq!(fit.restarts(), 0);
    }

    /// A card that says in its first second that it holds 6 ms less than it does: once that
    /// second is let go of the line is where the calls are within a window, and says that it
    /// went there at once. One that was right all along moves nothing.
    #[test]
    fn a_wrong_first_second_is_gone_at_once_when_it_is_let_go_of() {
        for early in [0i128, 6_000_000] {
            let mut fit = Fit::new(RATE, FitSettings::default());
            for k in 1..=3 * i64::from(RATE) / BLOCK {
                let frames = k * BLOCK;
                let first = frames <= i64::from(RATE);
                if (1..=BLOCK).contains(&(frames - i64::from(RATE))) {
                    fit.forget();
                }
                let heard = truth(frames as f64, 0.0, 0);
                fit.note(frames, heard + 20_000 - if first { early } else { 0 });
                let off = fit.time_of(frames as f64).unwrap() - heard;
                if frames > i64::from(RATE) / 2 * 3 + 2 * BLOCK {
                    assert!((-50_000..100_000).contains(&off), "{frames}: {off} ns");
                }
            }
            assert_eq!(fit.steps(), u64::from(early > 0));
        }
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

    /// The time steps by less than breaks the line, ahead and later back: each time the line
    /// is there within seconds, with the slope it had. A step ahead is told with its
    /// beginning, so what came since can be told from what was late.
    #[test]
    fn a_small_step_that_stays_is_followed() {
        for step in [12_000_000i64, 40_000_000, -12_000_000, -40_000_000] {
            let mut fit = Fit::new(RATE, FitSettings::default().over_network());
            let mut frames = run(&mut fit, 0, 20, 40.0, 0, 1);
            for (turn, start) in [(0, Ns::from(step)), (1, 0)] {
                let stepped = truth(frames as f64, 40.0, start);
                frames = run(&mut fit, frames, 4, 40.0, start, 2 + turn);
                for second in 0..40 {
                    let off =
                        fit.time_of(frames as f64).unwrap() - truth(frames as f64, 40.0, start);
                    assert!(
                        (-100_000..200_000).contains(&off),
                        "{step}, {turn}: off by {off} ns after {second} s"
                    );
                    assert!((fit.ppm() - 40.0).abs() < 5.0, "{step}: {}", fit.ppm());
                    frames = run(&mut fit, frames, 1, 40.0, start, 10 + second);
                }
                if (step > 0) == (turn == 0) {
                    let (from, by) = fit.broke().expect("it started again");
                    assert!((by - step.abs()).abs() < 200_000, "{step}: {by}");
                    // (By the new time, which is ahead by the step.)
                    let before = stepped - from;
                    assert!((0..=1_200_000_000).contains(&before), "{before} before");
                }
            }
            // (No card's frames were heard elsewhere for it.)
            assert_eq!((fit.restarts(), fit.steps()), (1, 0), "{step}");
        }
    }

    /// The time a card's calls are read by is set back by 12 ms: the line, too late by that
    /// until it is found, says so, and one that was too early (frames lost) doesn't.
    #[test]
    fn a_line_that_was_too_late_says_so() {
        for step in [-12_000_000, 12_000_000] {
            let mut fit = Fit::new(RATE, FitSettings::default());
            let frames = run(&mut fit, 0, 20, 10.0, 0, 5);
            run(&mut fit, frames, 5, 10.0, step, 6);
            assert_eq!((fit.restarts(), fit.steps()), (1, 1), "{step}");
            assert_eq!(fit.sooner(), u64::from(step < 0), "{step}");
        }
    }

    /// A way that is 20 ms slower for five seconds in every ten: that is no clock. The line
    /// goes with it once or twice, then waits longer to be sure, and stays.
    #[test]
    fn a_step_that_is_always_taken_back_is_no_longer_followed() {
        let mut fit = Fit::new(RATE, FitSettings::default().over_network());
        let mut frames = 0;
        for second in 0..100 {
            let late = if second % 10 >= 5 { 20_000_000 } else { 0 };
            frames = run(&mut fit, frames, 1, 0.0, late, 100 + second);
            if second >= 30 {
                let off = fit.time_of(frames as f64).unwrap() - truth(frames as f64, 0.0, 0);
                assert!((-100_000..200_000).contains(&off), "{second}: {off} ns");
            }
        }
        assert!((1..=2).contains(&fit.restarts()), "{}", fit.restarts());
    }

    /// Blocks of 5 to 40 ms stop coming for a while and go on where they were: they were made
    /// later, and the line is there a quarter of a second after them. The same blocks held up
    /// on the way, which then come all at once or ten times as fast as they are made, move
    /// nothing.
    #[test]
    fn a_source_that_paused_is_followed_and_one_that_was_held_up_is_not() {
        for len_ms in [5i64, 10, 21, 40] {
            for gap_ms in [90i64, 300, 800, 3_000] {
                for pace in [None, Some(0), Some(10)] {
                    let what = format!("{len_ms} ms, a gap of {gap_ms} ms, {pace:?}");
                    let mut fit = Fit::new(RATE, FitSettings::default().over_network());
                    let ms = |ms: i64| Ns::from(ms) * 1_000_000;
                    let (begin, frames) = (10_000 / len_ms, len_ms * i64::from(RATE) / 1_000);
                    let after = begin * len_ms + gap_ms;
                    let mut found = None;
                    for b in 0..begin + 6_000 / len_ms {
                        let due = b * len_ms;
                        let at = match pace {
                            _ if b < begin => due,
                            // It paused.
                            None => due + gap_ms,
                            // Held up.
                            Some(times) => due.max(after + (b - begin) * times * len_ms / 100),
                        };
                        // (Up to 2 ms late.)
                        let uneven = Ns::from(b * 1_597 % 2_001) * 1_000;
                        fit.note((b + 1) * frames, ms(at) + uneven);
                        if fit.restarts() > 0 {
                            found.get_or_insert(at - after);
                        }
                    }
                    match pace {
                        None => {
                            assert!(found.is_some_and(|after| after <= 250), "{what}: {found:?}");
                            let (_, by) = fit.broke().expect("it started again");
                            assert!((by - gap_ms * 1_000_000).abs() < 2_500_000, "{what}: {by}");
                        }
                        Some(_) => assert_eq!(found, None, "{what}"),
                    }
                    assert_eq!(fit.restarts(), u64::from(pace.is_none()), "{what}");
                    assert_eq!(fit.steps(), 0, "{what}");
                }
            }
        }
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
