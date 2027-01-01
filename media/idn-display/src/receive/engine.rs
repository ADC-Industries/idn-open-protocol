//! The receiving thread's side of picture and sound on the sound engine
//! ([`crate::together`]): the sound goes by its numbers into the card's playing end, and
//! pictures wait here until their moment comes, both by one delay.

use super::card::Card;
use super::{Config, Latest, Link, Picture, block_index};
use crate::timing::{LEAD_SLACK, ns_between, shifted};
use crate::together::{MOST_AHEAD_NS, Settings, Stamps, Together, for_the_wall, wall_delay};
use idn_audio::timed::{self, TimedIn};
use idn_common::sync::LockOk as _;
use idn_display_proto::proto::SoundStats;
use idn_open_protocol::audio::site_time;
use idn_open_protocol::input::{AudioIn, Input};
use idn_sound::counted::{Counted, stamp_of};
use idn_sound::moment::Moments;
use idn_sound::still::{Still, StillSettings};
use idn_sound::time::{Clock, Ns};
use idn_sound::unheard::Unheard;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How early a wall's sound is handed over: at once. It waits for its moment in the
/// engine's ring, where its own lateness is known, and not in the input.
pub(super) const SOUND_EARLY: Duration = Duration::from_secs(10);

/// The receiving thread looks at its other work at least this often.
const LOOK_EVERY: Duration = Duration::from_millis(200);
/// And this often while pictures come: that it stood still is seen by a look that comes late.
const LOOK_SOON: Duration = Duration::from_millis(20);
/// Without a picture for this long, none come.
const NO_PICTURES: Duration = Duration::from_secs(1);
/// What the receiving thread does with one thing that came is never taken for standing still
/// up to this long, in nanoseconds: that is the time it needs.
const AT_WORK_NS: i64 = 1_000_000_000;

/// The time as the engine reads it.
struct Now {
    /// What pictures and their delay go by. (Not by another clock that is read for one
    /// moment: all that waits would be shown at once.)
    now: Ns,
    /// As it was read: the sound's receiving end looks at that itself.
    read: (Ns, Clock),
    /// The same moment on this machine's clock.
    instant: Instant,
}

/// A source's picture and sound on their way to the screen and the card.
pub(super) struct Engine {
    together: Together<Picture>,
    /// When the receiving thread stood still: what came meanwhile was not late on its way.
    still: Arc<Still>,
    /// When the last picture was ready.
    last_picture: Option<Instant>,
    stamps: Stamps,
    /// Numbers for sound that comes without.
    counted: Counted,
    /// Whether the sound arrives and nothing of it is heard.
    unheard: Unheard,
    /// Where the sound goes: the open card's playing end.
    end: Option<TimedIn>,
    /// The channels played, one row for each of the card's outputs, and their level.
    rows: Vec<Vec<f32>>,
    level: Option<f32>,
    /// The time as it is read ([`Engine::now`]).
    moments: Moments,
    /// Pictures wait here for their moment: not for games (the newest at once), and not
    /// in a wall, whose pictures the input holds.
    pictures: bool,
    /// The screen's refreshes are read: pictures are queued with their moment. Otherwise
    /// they are handed over so that the next refresh is about their moment.
    by_refresh: bool,
    lead_ns: i64,
    /// The status line is asked for, and when it was last said.
    say: bool,
    said: Option<Instant>,
    /// When the state was last told how long pictures wait.
    told: Option<Instant>,
}

impl Engine {
    pub(super) fn new(cfg: &Config) -> Engine {
        let mut settings = Settings::default();
        settings.learn = settings.learn.just_started();
        if let Some(refresh) = cfg.lead.and_then(|l| l.checked_sub(LEAD_SLACK)) {
            settings.refresh_ns = refresh.as_nanos() as i64;
        }
        if let Some(ms) = idn_common::switches::value("IDN_DISPLAY_SCREEN_MS")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
        {
            settings.screen_ns = (ms.clamp(0.0, 500.0) * 1e6) as i64;
        }
        let number = |name| {
            let v = idn_common::switches::value(name)?;
            v.trim().parse::<u32>().ok()
        };
        if let Some(ms) = number("IDN_DISPLAY_WAIT_MS") {
            settings.most_wait_ns = i64::from(ms.min(10_000)) * 1_000_000;
        }
        if let Some(mb) = number("IDN_DISPLAY_WAIT_MB") {
            settings.most_bytes = (mb.clamp(16, 65_536) as usize).saturating_mul(1_000_000);
        }
        if let Some(ms) = number("IDN_DISPLAY_APART_MS") {
            settings.apart_ns = i64::from(ms) * 1_000_000;
        }
        if let Some(s) = number("IDN_DISPLAY_APART_S") {
            settings.apart_for_ns = i64::from(s) * 1_000_000_000;
        }
        let still = Arc::new(Still::new(StillSettings::of_a_thread()));
        let mut together = Together::new(settings);
        together.excused_by(still.clone());
        Engine {
            together,
            still,
            last_picture: None,
            stamps: Stamps::default(),
            counted: Counted::default(),
            unheard: Unheard::default(),
            end: None,
            rows: Vec::new(),
            level: None,
            moments: Moments::default(),
            pictures: !cfg.game && cfg.sync.is_none(),
            by_refresh: cfg.lead.is_some(),
            lead_ns: cfg
                .lead
                .map_or(settings.refresh_ns / 2, |l| l.as_nanos() as i64),
            say: idn_common::switches::on("IDN_SOUND_STATUS_FAST"),
            said: None,
            told: None,
        }
    }

    /// The time now, by the engine's clock and by this machine's.
    fn now(&mut self) -> Now {
        let mono = idn_open_protocol::ptp::mono_ns();
        // (While sound plays, by the clock that goes by.)
        let read = match &mut self.end {
            Some(end) => end.read_at(mono),
            None => timed::at(mono),
        };
        let instant = Instant::now();
        let moment = self.moments.take(read.0, read.1, mono);
        if moment.anew {
            self.together.begin_again();
            self.stamps = Stamps::default();
        }
        Now {
            now: moment.now,
            read,
            instant,
        }
    }

    /// Whether pictures wait here for their moment ([`Engine::picture`]).
    pub(super) fn takes_pictures(&self) -> bool {
        self.pictures
    }

    /// A picture ready to be drawn, stamped `timestamp` by its source, that arrived at
    /// `received`.
    pub(super) fn picture(
        &mut self,
        timestamp: i64,
        metadata: Option<&str>,
        received: Instant,
        picture: Picture,
    ) {
        let Now { now, instant, .. } = self.now();
        self.last_picture = Some(instant);
        let came = now - ns_between(received, instant).max(0);
        let end = &self.end;
        let (at, changed) = self.stamps.place(
            stamp_of(timestamp),
            site_time(timestamp, metadata),
            came,
            end.as_ref().and_then(TimedIn::how_taken),
            |taken| end.as_ref()?.here(taken),
        );
        if changed {
            self.together.placed_anew(at, came);
        }
        let bytes = picture.bytes();
        self.together.picture(at, came, now, picture, bytes);
    }

    /// The receiving thread is awake again, whatever for: what it does until the next
    /// [`Engine::hand_over`] is its work.
    pub(super) fn awake(&mut self) {
        let now = self.now().now;
        self.still.called(now, AT_WORK_NS);
    }

    /// Hands over the pictures whose moment has come, `woken` called for them. Gives how
    /// long nothing needs handing over: the thread sleeps no longer than that, and says when
    /// it is [`awake`](Engine::awake).
    pub(super) fn hand_over(&mut self, latest: &Latest, woken: &impl Fn()) -> Duration {
        let Now { now, instant, .. } = self.now();
        self.together.follow(now);
        let mut any = false;
        while let Some((at, picture)) = self.together.due(now, self.lead_ns) {
            any = true;
            if self.by_refresh {
                let ahead = (at - now).clamp(-MOST_AHEAD_NS, MOST_AHEAD_NS);
                latest.put_timed(shifted(instant, ahead), picture);
            } else {
                latest.put(picture);
            }
        }
        if any {
            woken();
        }
        let come = |t: Instant| instant.saturating_duration_since(t) < NO_PICTURES;
        let every = match self.last_picture.is_some_and(come) {
            true => LOOK_SOON,
            false => LOOK_EVERY,
        };
        let most = every.as_nanos() as Ns;
        let wait =
            (self.together.next(self.lead_ns)).map_or(most, |at| (at - now).clamp(0, most)) as i64;
        self.still.called(now, wait);
        Duration::from_nanos(wait as u64)
    }

    /// A block of sound for the card's playing end, and once a second what is said of it.
    /// False if no card is open.
    pub(super) fn sound(
        &mut self,
        a: &AudioIn,
        card: Option<&Card>,
        input: &Input,
        link: &Link,
        said: &mut Option<Instant>,
    ) -> bool {
        if !card.is_some_and(|c| c.end(&mut self.end)) {
            return false;
        }
        let len = a.channels.iter().map(Vec::len).min().unwrap_or(0);
        if len == 0 || a.header.sample_rate == 0 {
            return true;
        }
        let chosen = link.sound.lock_ok().clone();
        let have = a.source_channels();
        place(
            &mut self.rows,
            &a.channels,
            have.as_deref(),
            chosen.as_ref(),
            &mut self.level,
        );
        if let Some(end) = &self.end {
            end.numbered_by(a.account.map(|account| account.clock));
        }
        let Now { now, read, instant } = self.now();
        let Some(end) = &mut self.end else {
            return false;
        };
        end.lay_here(ns_between(a.read, instant).clamp(0, Ns::from(i64::MAX)) as i64);
        let stamped = stamp_of(a.header.timestamp);
        let account = a.account.unwrap_or_else(|| {
            self.counted
                .account(stamped, a.header.sample_rate, len, read.0)
        });
        end.set_wait(*link.net_wait.lock_ok());
        end.over(a.trip);
        end.arrived_at(&account, &self.rows, read.0, read.1);
        self.unheard.note(end.missing_samples(), account.rate, now);
        if self
            .stamps
            .sound(stamped, account.taken_at(), end.how_taken())
        {
            self.together.source_was_set();
        }
        // In a wall: how long after it was taken this block is to be heard.
        if let Some(present) = a.present_at {
            let site = site_time(a.header.timestamp, a.header.metadata.as_deref()).is_some();
            let by_numbers = end.how_taken().is_some_and(|(by_numbers, _)| by_numbers);
            // Both on the site's clock, and right: as exact as it is said.
            let said = (a.present_site_us.filter(|_| site && by_numbers))
                .map(|us| Ns::from(us.saturating_sub(a.header.timestamp / 10)) * 1_000);
            let at = now + ns_between(instant, present);
            // (By the even run of its stamps, as pictures are placed off a wall: the moment
            // follows this block's own stamp, and one stamped late would make all wait.)
            let taken = self.stamps.taken(stamped).unwrap_or(account.taken_at());
            if let Some(ns) = wall_delay(said, at, end.here(taken)) {
                self.together.wall(ns);
            }
        }
        self.together.with_sound(end, now);
        if said.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            *said = Some(instant);
            self.status(a, input, link);
        }
        true
    }

    /// The sound's figures in what was seen, and to a wall what the sound needs.
    fn status(&mut self, a: &AudioIn, input: &Input, link: &Link) {
        let Some(end) = &mut self.end else { return };
        let sound = SoundStats::of(
            end.played_ns().unwrap_or(0),
            end.network_ns(),
            end.missing_samples(),
        );
        let apart = self.together.apart().map(|a| (a.off_ns, a.too_far));
        let dead = end.dead_moments();
        let mut sound = (sound.beside_pictures(apart))
            .unheard(self.unheard.told())
            .dead_for(dead.count, dead.longest_ms());
        if let Some(card) = end.plays() {
            sound = (sound.at_the_card(card.faults, card.stalls, card.falls))
                .silent_for(card.silent_ms);
        }
        link.seen.lock_ok().sound = Some(sound);
        if a.present_at.is_some()
            && let Some(need) = end.need()
        {
            input.set_sync_sound(Some(for_the_wall(&need, *link.hold.lock_ok())));
        }
    }

    /// The pictures wait for the network as it is set now. (The sound hears of it with its
    /// next block, which comes after this.)
    pub(super) fn follow_wait(&mut self, link: &Link) {
        let wait = *link.net_wait.lock_ok();
        let now = self.now().now;
        self.together.set_wait(wait, now);
    }

    /// Once a second: how long pictures wait here, in what was seen.
    pub(super) fn tell(&mut self, link: &Link) {
        if self.pictures
            && self
                .told
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.told = Some(Instant::now());
            link.seen.lock_ok().waits = self.together.waits();
        }
    }

    /// Once a second, where asked for: the delay and what it is made of.
    pub(super) fn say(&mut self, source: &str) {
        if self.say
            && self
                .said
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.said = Some(Instant::now());
            idn_common::err_line!("idn-display: {source}: {}", self.together.line());
        }
    }

    /// The source was connected to (again): it may be another program by now.
    pub(super) fn connected(&mut self) {
        self.counted.another_connection();
    }

    /// The sound stopped, or its card went away.
    pub(super) fn sound_gone(&mut self) {
        self.together.sound_gone();
        self.stamps.sound_gone();
        if let Some(end) = &self.end {
            end.go_over();
        }
        self.unheard = Unheard::default();
    }
}

/// The channels of a block (`from`, holding the source's channels `have`) for the card's
/// outputs from the first on: those `chosen`, in order, at their level, or left and right.
/// An output whose channel isn't there is silent. A new level is reached over the block.
fn place(
    rows: &mut Vec<Vec<f32>>,
    from: &[Vec<f32>],
    have: Option<&[u16]>,
    chosen: Option<&(Vec<u16>, f32)>,
    level: &mut Option<f32>,
) {
    let len = from.iter().map(Vec::len).min().unwrap_or(0);
    let to = chosen.map_or(1.0, |c| c.1);
    let was = level.replace(to).unwrap_or(to);
    // (Two at least: a single row would play on both outputs.)
    let outputs = chosen.map_or(2, |c| c.0.len()).max(2);
    rows.resize_with(outputs, Vec::new);
    for (k, row) in rows.iter_mut().enumerate() {
        let channel = match chosen {
            Some((c, _)) => c.get(k).and_then(|&c| block_index(c, have)),
            None => Some(k),
        };
        row.clear();
        match channel.and_then(|i| from.get(i)) {
            Some(x) if was == to => row.extend(x[..len].iter().map(|x| x * to)),
            Some(x) => row.extend(
                x[..len]
                    .iter()
                    .enumerate()
                    .map(|(i, x)| x * (was + (to - was) * (i + 1) as f32 / len as f32)),
            ),
            None => row.resize(len, 0.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Channels go to the outputs they were chosen for, one that isn't there leaves its
    /// output silent, and a new level is reached without a step.
    #[test]
    fn channels_are_placed_on_their_outputs() {
        let from = vec![vec![1.0f32; 4], vec![2.0; 4]];
        let (mut rows, mut level) = (Vec::new(), None);
        place(&mut rows, &from, None, None, &mut level);
        assert_eq!(rows, from);
        // A source of one channel: on the first output only.
        place(&mut rows, &from[..1], None, None, &mut level);
        assert_eq!(rows, [vec![1.0; 4], vec![0.0; 4]]);
        // Chosen 9, 4 and 7 of a block that holds 4 and 9.
        let chosen = (vec![9, 4, 7], 1.0);
        place(&mut rows, &from, Some(&[4, 9]), Some(&chosen), &mut level);
        assert_eq!(rows, [vec![2.0; 4], vec![1.0; 4], vec![0.0; 4]]);
        // Half the level: over the block, then as it is.
        let chosen = (vec![0], 0.5);
        place(&mut rows, &from, None, Some(&chosen), &mut level);
        assert_eq!(rows, [vec![0.875, 0.75, 0.625, 0.5], vec![0.0; 4]]);
        place(&mut rows, &from, None, Some(&chosen), &mut level);
        assert_eq!(rows[0], [0.5; 4]);
    }
}
