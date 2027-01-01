//! Picture and sound on the sound engine (`idn-sound`), as on the desktop display
//! (idn-display.md §D.8): one group for both (`idn_sound::together`), each sample played
//! by its number and each picture shown the same delay after the moment it is stamped with.
//!
//! The pictures don't wait here: they go to the hardware decoder with their stamps
//! ([`crate::decode_queue`]), which shows each at its moment, and what comes out of it says
//! how late pictures are ready. The sound goes into the device's playing end
//! ([`Playing`]): converted once, what is missing covered and counted, and the engine's last
//! stage under it all. How long the device holds a block is asked of it at every block.
//!
//! On a wall of screens the pictures' moments are the wall's, and the sound waits for the
//! same ones.
//!
//! Nothing here is Android's own: time is given to it.

use crate::clock;
use crate::decode_queue::Ready;
use idn_audio::timed::{self, TimedIn, TimedOut};
use idn_display_proto::proto::SoundStats;
use idn_open_protocol::audio::site_time;
use idn_open_protocol::input::{AudioIn, CompressedVideo};
use idn_sound::counted::{Counted, stamp_of};
use idn_sound::delay::{LearnSettings, NetWait};
use idn_sound::last::{Last, LastSettings};
use idn_sound::moment::Moments;
use idn_sound::still::{Still, StillSettings};
use idn_sound::time::{Account, Clock, Ns, Trip};
use idn_sound::together::{Settings, Stamps, Together};
use idn_sound::unheard::Unheard;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How early a wall's sound is handed over: at once. It waits for its moment in the
/// engine's ring, where its own lateness is known, and not in the input.
pub const SOUND_EARLY: Duration = Duration::from_secs(10);
/// The longest a moment may lie ahead to be one (a clock's step otherwise).
const MOST_AHEAD: Ns = 10_000_000_000;
/// Without a block of sound for this long (ns) the pictures wait for none.
const SOUND_GONE: i64 = 2_000_000_000;
/// Sound that was missing is told of this often at most.
const SAY_EVERY: Duration = Duration::from_secs(10);
/// The refresh rate where the app doesn't say it.
const USUAL_HZ: f64 = 60.0;
/// The most a screen may be said to take to show a picture, in ms.
const MOST_SCREEN_MS: f64 = 500.0;
/// Frames the last stage is given at once.
const PIECE: usize = 256;
/// What the player's thread does between two sleeps (it opens decoders) is never taken for
/// standing still up to this long: that is the time it needs.
const AT_WORK: Duration = Duration::from_secs(1);

/// How picture and sound are kept together on a screen of `refresh_hz` that takes
/// `screen_ms` to show what it is given (not known: taken as nothing).
pub fn settings(refresh_hz: f64, screen_ms: Option<f64>) -> Settings {
    let hz = Some(refresh_hz)
        .filter(|hz| (10.0..=1_000.0).contains(hz))
        .unwrap_or(USUAL_HZ);
    let refresh_ns = (1e9 / hz) as i64;
    let screen_ms = screen_ms.filter(|ms| ms.is_finite()).unwrap_or(0.0);
    Settings {
        refresh_ns,
        // A decoded picture is handed to the system two refreshes before the one it is
        // to be shown at.
        draw_ns: 2 * refresh_ns,
        screen_ns: (screen_ms.clamp(0.0, MOST_SCREEN_MS) * 1e6) as i64,
        learn: LearnSettings::default().just_started(),
        ..Settings::default()
    }
}

/// The time now, by the engine's clock and by the monotonic one the decoder and the
/// device's output are timed on.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    pub ns: Ns,
    pub clock: Clock,
    pub mono: i64,
}

impl Now {
    pub fn read() -> Now {
        let (ns, clock) = timed::now();
        Now {
            ns,
            clock,
            mono: clock::now_ns(),
        }
    }

    /// A moment of the monotonic clock on the engine's.
    fn of_mono(&self, mono: i64) -> Ns {
        self.ns + Ns::from(mono) - Ns::from(self.mono)
    }

    /// A moment of the engine's clock on the monotonic one.
    fn to_mono(self, at: Ns) -> i64 {
        (at - self.ns + Ns::from(self.mono)).clamp(0, Ns::from(i64::MAX)) as i64
    }
}

/// A block of the feed's sound as it arrived.
pub struct Block<'a> {
    pub channels: &'a [Vec<f32>],
    pub rate: u32,
    /// Its source's timestamp (100 ns).
    pub timestamp: i64,
    pub account: Option<Account>,
    /// The round trip of the connection it came over.
    pub trip: Option<Trip>,
    /// On a wall: when its first sample is to be heard (monotonic ns), and the same moment
    /// in µs on the clock it is stamped with, where that is the site's.
    pub present: Option<i64>,
    pub present_site_us: Option<i64>,
}

impl<'a> Block<'a> {
    pub fn of(a: &'a AudioIn) -> Block<'a> {
        let h = &a.header;
        let site = || site_time(h.timestamp, h.metadata.as_deref()).is_some();
        Block {
            channels: &a.channels,
            rate: h.sample_rate,
            timestamp: h.timestamp,
            account: a.account,
            trip: a.trip,
            present: a.present_at.map(clock::mono_ns),
            present_site_us: a.present_site_us.filter(|_| site()),
        }
    }
}

/// The feed's picture and sound, by one delay.
pub struct Engine {
    settings: Settings,
    /// (The pictures themselves wait at the decoder.)
    together: Together<()>,
    /// When the player's thread stood still: what came meanwhile was not late on its way.
    still: Arc<Still>,
    stamps: Stamps,
    /// Numbers for sound that comes without.
    counted: Counted,
    /// Whether the sound arrives and nothing of it is heard.
    unheard: Unheard,
    /// Where the sound goes, once the output was started for it.
    end: Option<TimedIn>,
    /// Left and right, and the level they were last played at.
    rows: [Vec<f32>; 2],
    level: Option<f32>,
    /// The time as it is read ([`Engine::on_clock`]).
    moments: Moments,
    /// When the last block of sound came (monotonic ns).
    heard: Option<i64>,
    /// The missing samples last told of, and when.
    told: (u64, Option<Instant>),
}

impl Engine {
    pub fn new(settings: Settings) -> Engine {
        let still = Arc::new(Still::new(StillSettings::of_a_thread()));
        Engine {
            settings,
            together: together(settings, &still),
            still,
            stamps: Stamps::default(),
            counted: Counted::default(),
            unheard: Unheard::default(),
            end: None,
            rows: Default::default(),
            level: None,
            moments: Moments::default(),
            heard: None,
            told: (0, None),
        }
    }

    /// The player's thread has nothing to do for `most` at the longest, and sleeps. It says
    /// when it is [`awake`](Engine::awake).
    pub fn sleeps(&mut self, most: Duration, now: &Now) {
        let now = self.on_clock(now);
        self.still.called(now.ns, most.as_nanos() as i64);
    }

    /// The player's thread is awake again, whatever for: what it does until it
    /// [`sleeps`](Engine::sleeps) is its work.
    pub fn awake(&mut self, now: &Now) {
        self.sleeps(AT_WORK, now);
    }

    /// How long the network is waited for from here on, for picture and sound. (The sound
    /// hears of it with its next block.)
    pub fn set_net_wait(&mut self, wait: NetWait, now: &Now) {
        self.settings.learn.wait = wait;
        let now = self.on_clock(now);
        self.together.set_wait(wait, now.ns);
    }

    /// The time picture and sound are kept together by. Where it is read from another clock
    /// than before, and not for one moment only, nothing timed by the old one means anything.
    fn on_clock(&mut self, now: &Now) -> Now {
        let moment = self.moments.take(now.ns, now.clock, now.mono);
        if moment.anew {
            self.together.begin_again();
            self.stamps = Stamps::default();
        }
        Now {
            ns: moment.now,
            clock: moment.clock,
            mono: now.mono,
        }
    }

    /// The moment (monotonic ns) picture `v`, come at `came` (the same), is stamped with.
    pub fn picture(&mut self, v: &CompressedVideo, came: i64, now: &Now) -> i64 {
        let h = &v.header;
        // (Off site a picture has no timestamp: its time in its stream then, placed by when
        // the pictures arrive.)
        let stamped = stamp_of(h.timestamp).or_else(|| stamp_of(v.pts));
        let site = site_time(h.timestamp, h.metadata.as_deref());
        self.place(stamped, site, came, now)
    }

    /// The same for a stamp by the source's clock and, where it is one, as site time.
    fn place(&mut self, stamped: Option<Ns>, site: Option<Ns>, came: i64, now: &Now) -> i64 {
        let now = self.on_clock(now);
        let end = &self.end;
        let came = now.of_mono(came);
        let (at, changed) = self.stamps.place(
            stamped,
            site,
            came,
            end.as_ref().and_then(TimedIn::how_taken),
            |taken| end.as_ref()?.here(taken),
        );
        if changed {
            self.together.placed_anew(at, came);
        }
        now.to_mono(at)
    }

    /// A picture came out of the decoder.
    pub fn ready(&mut self, r: &Ready, now: &Now) {
        let now = self.on_clock(now);
        let on = |mono| now.of_mono(mono);
        self.together
            .seen_held(on(r.stamp), on(r.came), on(r.ready), r.held);
    }

    /// How long after its stamp a picture is given to the screen, in nanoseconds, from now
    /// on.
    pub fn follow(&mut self, now: &Now) -> i64 {
        let now = self.on_clock(now);
        if self.heard.is_some_and(|t| now.mono - t > SOUND_GONE) {
            self.no_sound();
        }
        self.together.follow(now.ns);
        self.together.show_ns().max(0)
    }

    /// A block of sound for the device: the `picked` of its channels at the level `gain`.
    /// `open` starts the output for the first one (`None`: there is none, and no sound).
    pub fn sound(
        &mut self,
        b: &Block,
        picked: &[u16],
        gain: f32,
        now: &Now,
        open: impl FnOnce() -> Option<TimedIn>,
    ) {
        // (The sound's receiving end looks at the time as it was read itself.)
        let read = now;
        let now = self.on_clock(now);
        if self.end.is_none() {
            self.end = open();
            self.told.0 = 0;
        }
        let Some(end) = &mut self.end else { return };
        let len = b.channels.iter().map(Vec::len).min().unwrap_or(0);
        if len == 0 || b.rate == 0 {
            return;
        }
        place(&mut self.rows, b.channels, picked, gain, &mut self.level);
        self.heard = Some(now.mono);
        let stamped = stamp_of(b.timestamp);
        let account = b
            .account
            .unwrap_or_else(|| self.counted.account(stamped, b.rate, len, read.ns));
        end.set_wait(self.settings.learn.wait);
        end.over(b.trip);
        end.arrived_at(&account, &self.rows, read.ns, read.clock);
        self.unheard
            .note(end.missing_samples(), account.rate, now.ns);
        if self
            .stamps
            .sound(stamped, account.taken_at(), end.how_taken())
        {
            self.together.source_was_set();
        }
        // On a wall: how long after it was taken this block is to be heard.
        if let Some(present) = b.present {
            let by_numbers = end.how_taken().is_some_and(|(by_numbers, _)| by_numbers);
            let delay = match b.present_site_us {
                // Both on the site's clock, and right: as exact as it is said.
                Some(us) if by_numbers => {
                    Some(Ns::from(us.saturating_sub(b.timestamp / 10)) * 1_000)
                }
                // (By the even run of its stamps, as pictures are placed off a wall: the
                // moment follows this block's own stamp, and one stamped late would make
                // all wait.)
                _ => end
                    .here(self.stamps.taken(stamped).unwrap_or(account.taken_at()))
                    .map(|taken| now.of_mono(present) - taken),
            };
            // (Out of range: a clock's step. The delay stays as it is.)
            if let Some(ns) = delay.filter(|d| (0..=MOST_AHEAD).contains(d)) {
                self.together.wall(ns as i64);
            }
        }
        self.together.with_sound(end, now.ns);
    }

    /// The feed was connected to (again): it may be another program by now.
    pub fn connected(&mut self) {
        self.counted.another_connection();
    }

    fn no_sound(&mut self) {
        self.heard = None;
        self.unheard = Unheard::default();
        self.together.sound_gone();
        self.stamps.sound_gone();
    }

    /// The output was stopped: the next block starts it again.
    pub fn stopped(&mut self) {
        self.no_sound();
        self.end = None;
        self.level = None;
    }

    /// Another feed: nothing learned of the one before it counts.
    pub fn new_feed(&mut self) {
        self.together = together(self.settings, &self.still);
        self.stamps = Stamps::default();
        self.counted = Counted::default();
    }

    /// The sound's figures for the status.
    pub fn figures(&self) -> Option<SoundStats> {
        let end = self.end.as_ref()?;
        let apart = self.together.apart().map(|a| (a.off_ns, a.too_far));
        let sound = SoundStats::of(end.played_ns()?, end.network_ns(), end.missing_samples());
        let dead = end.dead_moments();
        let sound = (sound.beside_pictures(apart))
            .unheard(self.unheard.told())
            .dead_for(dead.count, dead.longest_ms());
        Some(match end.plays() {
            Some(card) => {
                (sound.at_the_card(card.faults, card.stalls, card.falls)).silent_for(card.silent_ms)
            }
            None => sound,
        })
    }

    /// The sound that was missing since this was last told, for the log: every ten seconds
    /// at most.
    pub fn missed(&mut self, now: Instant) -> Option<String> {
        let missing = self.end.as_ref()?.missing_samples();
        let (before, said) = self.told;
        // (Counted from nothing for a new source.)
        if missing <= before {
            self.told.0 = missing;
            return None;
        }
        if said.is_some_and(|t| now.duration_since(t) < SAY_EVERY) {
            return None;
        }
        self.told = (missing, Some(now));
        Some(format!(
            "{} samples of sound were missing and covered; {}",
            missing - before,
            self.together.line()
        ))
    }
}

/// Nothing seen or heard yet. What comes late because `still` tells of a stop is not learned.
fn together(settings: Settings, still: &Arc<Still>) -> Together<()> {
    let mut together = Together::new(settings);
    together.excused_by(still.clone());
    together
}

/// The `picked` channels of a block for left and right (one picked, or a feed of one
/// channel: on both; a channel the feed hasn't: silent). A
/// new level is reached over the block.
fn place(
    rows: &mut [Vec<f32>; 2],
    from: &[Vec<f32>],
    picked: &[u16],
    gain: f32,
    level: &mut Option<f32>,
) {
    let len = from.iter().map(Vec::len).min().unwrap_or(0);
    let was = level.replace(gain).unwrap_or(gain);
    for (k, row) in rows.iter_mut().enumerate() {
        let channel = picked.get(k).or(picked.first()).and_then(|&c| {
            let alone = from.first().filter(|_| from.len() == 1);
            from.get(usize::from(c)).or(alone)
        });
        row.clear();
        match channel {
            Some(x) => row.extend(
                x[..len]
                    .iter()
                    .enumerate()
                    .map(|(i, x)| x * (was + (gain - was) * (i + 1) as f32 / len as f32)),
            ),
            None => row.resize(len, 0.0),
        }
    }
}

/// The device's side: fills its blocks. Lives on the device's sound thread.
pub struct Playing {
    out: TimedOut,
    /// The last stage: nothing leaves above its ceiling.
    last: Last,
    rows: [[f32; PIECE]; 2],
    /// The device's faults as last told to the playing end.
    faults: u64,
}

impl Playing {
    /// For a device of two channels at `rate` that had `faults` faults so far.
    pub fn new(out: TimedOut, rate: u32, faults: u64) -> Playing {
        Playing {
            out,
            last: Last::new(rate, 2, LastSettings::default()),
            rows: [[0.0; PIECE]; 2],
            faults,
        }
    }

    /// Adds the sound to `mix` (left and right side by side), whose first frame is heard
    /// `latency_ns` after `now`, read from `clock`. `faults`: how often the device's frames
    /// moved against the time so far.
    pub fn block_at(
        &mut self,
        mix: &mut [f32],
        latency_ns: i64,
        faults: u64,
        now: Ns,
        clock: Clock,
    ) {
        if faults != self.faults {
            self.faults = faults;
            self.out.card_fault();
        }
        // (The last stage holds the sound a little longer.)
        let latency_ns = latency_ns + self.last.delay_ns();
        self.out.add_at(mix, 2, latency_ns, now, clock);
        for piece in mix.chunks_mut(2 * PIECE) {
            let [left, right] = &mut self.rows;
            let frames = piece.as_chunks_mut::<2>().0;
            let n = frames.len();
            for ((f, l), r) in frames.iter().zip(left.iter_mut()).zip(right.iter_mut()) {
                (*l, *r) = (f[0], f[1]);
            }
            self.last.process(&mut [&mut left[..n], &mut right[..n]]);
            for ((f, l), r) in frames.iter_mut().zip(left.iter()).zip(right.iter()) {
                *f = [*l, *r];
            }
        }
    }
}

#[cfg(test)]
mod tests;
