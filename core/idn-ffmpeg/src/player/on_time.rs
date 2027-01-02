//! What is read and decoded, handed over at its time by a thread of its own: a file read
//! from a share or a disk that wakes up may keep the reading thread waiting for longer than
//! a sound block, and the blocks decoded before still go out on time. (One thread did both:
//! 300 ms of sound lay ready while a read held it.)

use super::*;
use crate::places::{Place, RATE};
use idn_open_protocol::api::{AudioOptions, SendError, timestamp_at, timestamp_now};
use idn_open_protocol::audio::pace::SiteRate;
use idn_open_protocol::node::clock::{SoundClock, sound_clock};
use idn_open_protocol::ptp::mono_ns;
use idn_open_protocol::samples::Samples;
use idn_sound::time::{Account, Clock};
use std::collections::BTreeMap;
use std::sync::Condvar;
use std::thread::JoinHandle;

/// A queued item: its media time (µs) and its kind, 0 a picture, 1 sound.
pub(super) type Key = (i64, u8);

/// The longest sleep before what is next is looked at again (something due sooner may come
/// in meanwhile).
const LOOK: Duration = Duration::from_millis(5);
/// The longest wait with nothing to hand over.
const IDLE: Duration = Duration::from_millis(20);

/// What waits for its time, shared by the thread that reads and decodes and the one that
/// hands over. Both hold it for moments only. (`changed`: something to hand over, for the
/// second; `room`: something went out, for the first.)
pub(super) struct OnTime {
    pub(super) state: Mutex<Due>,
    pub(super) changed: Condvar,
    pub(super) room: Condvar,
}

/// What waits, and the clock that says when it goes.
pub(super) struct Due {
    /// Decoded media by media time (µs), and compressed pictures waiting for theirs. (The
    /// reading keeps it bounded: [`Play::run`].)
    pub(super) queue: BTreeMap<Key, Item>,
    /// The clock: media time `media0` (µs) is shown at `wall0`, a time of `clock`, once
    /// started. `clock` runs at the site clock's rate while this machine's is usable,
    /// else at this machine's own ([`SiteRate`]): the file plays at the site's rate.
    pub(super) clock: SiteRate,
    pub(super) wall0: Duration,
    pub(super) media0: i64,
    pub(super) started: bool,
    pub(super) paused: bool,
    /// Nothing handed over yet: the clock starts with the first item.
    pub(super) first: bool,
    /// Paused and moved (a seek): the picture at the new place is shown once.
    pub(super) show: bool,
    /// The file starts again elsewhere: nothing goes until it is ready.
    pub(super) held: bool,
    /// The earliest picture still at the download helpers: none after it goes before it.
    pub(super) downloading: Option<i64>,
    /// Late pictures in a row sent without their planes (the sound keeping its time).
    late_run: u32,
    /// Timecode = tc0 + media time (µs) × 10, kept increasing across loops and seeks.
    pub(super) tc0: i64,
    pub(super) last_tc: i64,
    /// The file's first timestamp (µs), for the position said.
    pub(super) start_us: i64,
    /// An item taken from the queue is on its way out.
    pub(super) sending: bool,
    /// The player ended.
    over: bool,
}

/// What the hand-over knows of the file.
#[derive(Clone, Copy)]
pub(super) struct Facts {
    /// A picture's length (µs).
    pub(super) period: i64,
    pub(super) sound: bool,
    pub(super) looped: bool,
}

/// What goes out with an item.
#[derive(Clone, Copy, Debug)]
struct Goes {
    timecode: i64,
    /// Site time paced it.
    by_site: bool,
    /// The moment it was due, on this machine's monotonic clock (ns): what it is stamped
    /// with, however late it goes.
    due: i64,
    /// Sound's place on the sound clock's timeline, where that clock has a name.
    account: Option<Account>,
}

/// What the hand-over does next.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Nothing to hand over until something changes.
    Idle,
    /// The next is due in this long.
    Wait(Duration),
    /// This one now; the clock was pushed back by so much for it.
    Go(Key, Duration),
    /// This picture without its planes: too late to be shown.
    Bare(Key),
}

impl OnTime {
    pub(super) fn new(tc0: i64, paused: bool, start_us: i64) -> Arc<Self> {
        Arc::new(OnTime {
            state: Mutex::new(Due {
                queue: BTreeMap::new(),
                clock: SiteRate::new(),
                wall0: Duration::ZERO,
                media0: 0,
                started: false,
                paused,
                first: true,
                show: false,
                held: false,
                downloading: None,
                late_run: 0,
                tc0,
                last_tc: 0,
                start_us,
                sending: false,
                over: false,
            }),
            changed: Condvar::new(),
            room: Condvar::new(),
        })
    }

    pub(super) fn put(&self, k: Key, item: Item) {
        // (One it replaces is freed with the lock let go.)
        let _was = self.state.lock_ok().queue.insert(k, item);
        self.changed.notify_all();
    }
}

impl Due {
    /// Media time now (µs), once the clock started: `media0` and the clock's time since
    /// `wall0`.
    pub(super) fn now_media(&mut self) -> i64 {
        self.media0 + self.clock.since(self.wall0).as_micros() as i64
    }

    /// The clock starts here, with media time `t`.
    pub(super) fn start_at(&mut self, t: i64) {
        self.wall0 = self.clock.elapsed();
        self.media0 = t;
        self.started = true;
    }

    /// The clock's time at which media time `t` (µs) is due.
    fn due_at(&self, t: i64) -> Duration {
        self.wall0 + Duration::from_micros((t - self.media0).max(0) as u64)
    }

    /// The moment media time `t` (µs) was due on this machine's monotonic clock (ns), at a
    /// moment that is `mono` on it and `now` on the player's. Pictures and sound have the one
    /// answer for the same media time, whichever of them is late: stamped as they were sent, a
    /// picture that came late out of the decoder was that much later than its sound for every
    /// receiver, and none could tell.
    fn due_mono(&self, t: i64, now: Duration, mono: i64) -> i64 {
        let ns = |d: Duration| d.as_nanos().min(i64::MAX as u128) as i64;
        // (Media time from before the clock started or went on again lies before `wall0`.)
        let since = (t - self.media0).saturating_mul(1_000);
        let ago = ns(now).saturating_sub(ns(self.wall0).saturating_add(since));
        mono.saturating_sub(ago)
    }

    /// An item of media time `t` (µs), due at `due` on this machine's monotonic clock: as it
    /// goes out, and for sound its place on the timeline of `clock`.
    ///
    /// The numbers of an output's sound only go on. After a seek, and with the next item of a
    /// list, the new sound may be due while the last block sent before still plays. That one is
    /// heard to its end: as much of the new sound is left out, and the rest waits in the queue
    /// for its own time (`None`). So it stays with its picture, and a receiver has no hole.
    fn placed(
        &mut self,
        t: i64,
        item: Item,
        due: i64,
        places: &mut Places,
        clock: Option<SoundClock>,
    ) -> Option<(Item, Option<Account>)> {
        let named = |c: &SoundClock| !matches!(c.clock, Clock::Unlocked | Clock::Counted(_));
        let (Item::Audio(a, _), Some(c)) = (&item, clock.filter(named)) else {
            return Some((item, None));
        };
        let n = a.channels.first().map_or(0, |c| c.len());
        match places.after(due, n, &c) {
            Place::At(first) => Some((item, Some(Account::taken(first, RATE, c.clock)))),
            Place::Taken(over) => {
                if over < n {
                    // (Its AAC frame is the whole block's sound: the rest goes as samples.)
                    let rest = a.channels.iter().map(|c| Samples::from(&c[over..]));
                    let rest = Item::Audio(AudioBlock::shared(RATE, rest.collect()), None);
                    let later = over as i64 * 1_000_000 / i64::from(RATE);
                    self.queue.insert((t + later, 1), rest);
                }
                None
            }
        }
    }

    fn first_of(&self, kind: u8) -> Option<Key> {
        self.queue.keys().find(|k| k.1 == kind).copied()
    }

    fn next(&mut self, file: &Facts) -> Step {
        if self.held {
            return Step::Idle;
        }
        if self.paused {
            // The first picture when starting paused, or the one a seek moved to.
            if (self.first || self.show)
                && let Some(k) = self.first_of(0)
            {
                self.start_at(k.0);
                (self.first, self.show) = (false, false);
                return Step::Go(k, Duration::ZERO);
            }
            return Step::Idle;
        }
        if !self.started || self.first {
            return Step::Idle;
        }
        let Some(mut k) = self.queue.keys().next().copied() else {
            return Step::Idle;
        };
        // An earlier picture still downloading goes first; sound goes at its time (held
        // behind a slow download it left gaps in a switcher program's sound).
        if k.1 == 0 && self.downloading.is_some_and(|p| p <= k.0) {
            match self.first_of(1) {
                Some(s) => k = s,
                None => return Step::Idle,
            }
        }
        let due = self.due_at(k.0);
        let wait = self.clock.until(due);
        if !wait.is_zero() {
            return Step::Wait(wait.min(LOOK));
        }
        // Late by four frames or more (a real stall, not the usual work): the clock waits
        // rather than the late pictures going out together. Smaller lateness is left
        // alone: correcting it each time made the clock drift (12 ms a second in software
        // decoding).
        let late = self.now_media() - k.0;
        let mut pushed = Duration::ZERO;
        if late > 4 * file.period {
            // With sound, the sound keeps time: a picture this late goes without its
            // planes (the clock waiting for it left a gap as long in the sound) — unless
            // pictures have been late for a second running (decoding slower than the
            // file): then the clock waits after all.
            if k.1 == 0 && file.sound && (self.late_run as i64) < 1_000_000 / file.period.max(1) {
                self.late_run += 1;
                return Step::Bare(k);
            }
            pushed = Duration::from_micros(late as u64);
            self.wall0 += pushed;
        }
        if k.1 == 0 {
            self.late_run = 0;
        }
        Step::Go(k, pushed)
    }
}

/// The thread that hands over; ended, and waited for, when dropped.
pub(super) struct HandingOver {
    at: Arc<OnTime>,
    thread: Option<JoinHandle<()>>,
}

impl HandingOver {
    pub(super) fn start(
        at: Arc<OnTime>,
        out: Arc<Output>,
        places: Arc<Mutex<Places>>,
        ctl: Arc<Control>,
        file: Facts,
    ) -> io::Result<Self> {
        let due = at.clone();
        let thread = std::thread::Builder::new()
            .name("idn-file-out".into())
            .spawn(move || {
                let _on = steps::enter(ctl.stop.clone());
                let mut said = false;
                run(&due, &places, &ctl, &file, |item, goes| {
                    if let Err(e) = send(&out, &ctl, item, goes) {
                        ctl.status.lock_ok().video_errors += 1;
                        // (The first alone: what refuses one picture may refuse them all.)
                        if !std::mem::replace(&mut said, true) {
                            idn_open_protocol::log::log(&format!(
                                "player: a picture couldn't be handed over: {e}"
                            ));
                        }
                    }
                });
            })?;
        Ok(HandingOver {
            at,
            thread: Some(thread),
        })
    }

    /// Whether it ended by itself (a panic): nothing goes out any more.
    pub(super) fn gone(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for HandingOver {
    fn drop(&mut self) {
        self.at.state.lock_ok().over = true;
        self.at.changed.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Hands over what is due, in order, until the player ends or is stopped: `send` gets the
/// item and what goes with it, with nothing held. `places`: where the output's sound has got to.
fn run(
    at: &OnTime,
    places: &Mutex<Places>,
    ctl: &Control,
    file: &Facts,
    mut send: impl FnMut(Item, Goes),
) {
    let mut g = at.state.lock_ok();
    loop {
        // (Stopped while a read hangs: the next item may play into this output by now.)
        if g.over || ctl.stop.load(Ordering::Relaxed) {
            return;
        }
        steps::step();
        let (k, pushed, bare) = match g.next(file) {
            Step::Idle => {
                g = at.changed.wait_timeout_ok(g, IDLE).0;
                continue;
            }
            // (A sleep, not a wait on `changed`: more exact on some systems.)
            Step::Wait(d) => {
                drop(g);
                std::thread::sleep(d);
                g = at.state.lock_ok();
                continue;
            }
            Step::Go(k, pushed) => (k, pushed, false),
            Step::Bare(k) => (k, Duration::ZERO, true),
        };
        let Some(item) = g.queue.remove(&k) else {
            continue;
        };
        // (Looked at with the clock moved for it, where it was.)
        let now = g.clock.elapsed();
        let due = g.due_mono(k.0, now, mono_ns());
        let placed = g.placed(k.0, item, due, &mut places.lock_ok(), sound_clock());
        let Some((item, account)) = placed else {
            at.room.notify_all();
            continue;
        };
        let tc = g.tc0 + k.0 * 10;
        g.last_tc = g.last_tc.max(tc);
        let paced_by = g.clock.source_name();
        let goes = Goes {
            timecode: tc,
            by_site: paced_by == "site",
            due,
            account,
        };
        g.sending = true;
        drop(g);
        let item = if bare {
            without_planes(item)
        } else {
            Some(item)
        };
        let went = item.is_some();
        if let Some(item) = item {
            send(item, goes);
        }
        g = at.state.lock_ok();
        g.sending = false;
        {
            // (Under the queue's lock: a pause said meanwhile stays said.)
            let mut st = ctl.status.lock_ok();
            st.late_pictures += u64::from(bare);
            st.shifted += pushed;
            if went {
                st.paced_by = paced_by;
                // Within the file, from its start: a looped file's media time keeps growing
                // across passes.
                st.position = Duration::from_micros(play_control::file_position(
                    k.0,
                    g.start_us,
                    st.duration.map(|d| d.as_micros() as u64),
                    file.looped,
                ));
                if !matches!(st.state, PlayerState::Failed(_)) {
                    st.state = if g.paused {
                        PlayerState::Paused
                    } else {
                        PlayerState::Playing
                    };
                }
            }
        }
        at.room.notify_all();
    }
}

/// A picture too late to be shown: its compressed form alone, if it has one.
fn without_planes(mut item: Item) -> Option<Item> {
    if let Item::Video(s) = &mut item {
        s.frame.planes = Arc::default();
        s.precise = None;
        s.frame.coded.as_ref()?;
    }
    Some(item)
}

/// What sending a picture came to; an output that closes takes none, which is no fault.
pub(super) fn sent(r: Result<(), SendError>) -> io::Result<()> {
    match r {
        Ok(()) | Err(SendError::Closed) => Ok(()),
        Err(e) => Err(io::Error::other(e)),
    }
}

/// `item` handed to the output; an error is a picture that didn't go out.
fn send(out: &Output, ctl: &Control, item: Item, goes: Goes) -> io::Result<()> {
    #[cfg(not(all(feature = "gpu", target_os = "linux")))]
    let _ = ctl;
    let timecode = Some(goes.timecode);
    // (The time now is what notes how far site time is from the system's clock, once a second:
    // without it these stamps would step when the site clock goes.)
    timestamp_now();
    let timestamp = Some(timestamp_at(goes.due));
    match item {
        Item::Video(mut s) => {
            (s.frame.timecode, s.frame.timestamp) = (timecode, timestamp);
            sent(s.go(out))
        }
        #[cfg(all(feature = "gpu", target_os = "linux"))]
        Item::VideoGpu(mut k) => {
            (k.frame.timecode, k.frame.timestamp) = (timecode, timestamp);
            let now = ctl.gpu.lock_ok().clone();
            k.send(out, now.as_ref())
        }
        Item::Audio(a, coded) => {
            let _ = out.send_audio(
                a,
                AudioOptions {
                    timecode,
                    timestamp,
                    coded,
                    // Paced by site time (its stopwatch, §C.3): said in its clock mark.
                    paced_by_site: goes.by_site,
                    account: goes.account,
                    ..Default::default()
                },
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound() -> Item {
        Item::Audio(AudioBlock::new(48_000, vec![vec![0.0; 480]]), None)
    }

    fn picture() -> Item {
        let frame = PlanarFrame {
            layout: Fourcc::Shq2,
            width: 16,
            height: 16,
            planes: Arc::default(),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
        };
        Item::Video(frame.into())
    }

    const FILE: Facts = Facts {
        period: 40_000,
        sound: true,
        looped: false,
    };

    /// A hand-over of `at` on a thread; what it hands over (its timecode and when) comes
    /// out of the channel.
    fn over(
        at: &Arc<OnTime>,
    ) -> (
        Arc<Control>,
        std::sync::mpsc::Receiver<(i64, Instant)>,
        JoinHandle<()>,
    ) {
        let status = PlayerStatus::first(false, None, None, Err("off".into()));
        let ctl = Control::new(status, Arc::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let (a, c) = (at.clone(), ctl.clone());
        let t = std::thread::spawn(move || {
            run(&a, &Mutex::default(), &c, &FILE, |_, goes| {
                let _ = tx.send((goes.timecode, Instant::now()));
            });
        });
        (ctl, rx, t)
    }

    /// Nothing is read any more (a share that hangs): what was decoded goes out all the
    /// same, in order and none before its time, and a stop ends it at once.
    #[test]
    fn a_read_that_hangs_holds_back_nothing_decoded() {
        let at = OnTime::new(0, false, 0);
        for k in (0..10).rev() {
            at.put((k * 10_000, 1), sound());
        }
        let began = Instant::now();
        {
            let mut g = at.state.lock_ok();
            g.start_at(0);
            g.first = false;
        }
        let (ctl, rx, t) = over(&at);
        for k in 0..10i64 {
            let (tc, when) = rx.recv_timeout(Duration::from_secs(10)).expect("went out");
            assert_eq!(tc, k * 100_000);
            // (Its clock may run at the site's rate: a hair faster than this machine's.)
            let due = began + Duration::from_micros(k as u64 * 9_900);
            assert!(when >= due, "{k} too soon");
        }
        assert_eq!(ctl.status.lock_ok().state, PlayerState::Playing);
        let asked = Instant::now();
        ctl.stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert!(asked.elapsed() < Duration::from_secs(2));
    }

    /// An earlier picture still downloading holds back the pictures after it, not the sound.
    #[test]
    fn a_download_holds_back_pictures_not_sound() {
        let at = OnTime::new(0, false, 0);
        at.put((10, 0), picture());
        at.put((20, 1), sound());
        let mut g = at.state.lock_ok();
        g.start_at(0);
        g.first = false;
        g.downloading = Some(5);
        std::thread::sleep(Duration::from_millis(1));
        assert_eq!(g.next(&FILE), Step::Go((20, 1), Duration::ZERO));
        g.queue.remove(&(20, 1));
        assert_eq!(g.next(&FILE), Step::Idle);
        g.downloading = None;
        assert_eq!(g.next(&FILE), Step::Go((10, 0), Duration::ZERO));
    }

    /// Far too late: a picture goes without its planes and the clock runs on; sound pushes
    /// the clock back.
    #[test]
    fn a_late_picture_goes_bare_and_late_sound_moves_the_clock() {
        let at = OnTime::new(0, false, 0);
        at.put((0, 0), picture());
        at.put((1, 1), sound());
        let mut g = at.state.lock_ok();
        g.start_at(0);
        g.first = false;
        // (Media time 10 s now.)
        g.media0 = 10_000_000;
        assert_eq!(g.next(&FILE), Step::Bare((0, 0)));
        g.queue.remove(&(0, 0));
        let was = g.wall0;
        let Step::Go((1, 1), pushed) = g.next(&FILE) else {
            panic!("the sound goes");
        };
        assert!(pushed >= Duration::from_secs(9));
        assert_eq!(g.wall0, was + pushed);
        assert!(without_planes(picture()).is_none());
    }

    /// On pretend time: the stamp of a picture and that of the sound of the same media time
    /// are the same moment, however late either goes, over starts and seeks, the seam of a
    /// loop, a clock pushed back and a pause; and stamps are as far apart as the media is.
    #[test]
    fn a_picture_and_its_sound_are_stamped_alike_however_late_they_go() {
        let at = OnTime::new(0, false, 0);
        let mut g = at.state.lock_ok();
        const MS: i64 = 1_000_000;
        // This machine's clock is far from the player's.
        const APART: i64 = 7_000_000 * MS;
        // `t` (µs) handed over `late` ms after it was due.
        let stamp = |g: &Due, t: i64, late: i64| {
            let due = g.wall0.as_nanos() as i64 + (t - g.media0) * 1_000;
            let now = due + late * MS;
            g.due_mono(t, Duration::from_nanos(now as u64), now + APART)
        };
        // (Where each start finds the player's clock, in ms, and the media time it is at.)
        for (wall, media) in [
            (3, 0),
            (1_234, 1_400_000),
            (50_017, 7_250_000),
            (90_001, 40),
        ] {
            (g.wall0, g.media0) = (Duration::from_millis(wall), media);
            let mut last = None;
            // (Pictures of 30 a second; at a loop's seam the media time goes on.)
            for k in 0..400i64 {
                let t = media + k * 33_333;
                let late = [0, 34, 3, 120, 67][k as usize % 5];
                let picture = stamp(&g, t, late);
                assert_eq!(picture, stamp(&g, t, k % 3), "picture {k}");
                if let Some(was) = last {
                    assert_eq!(picture - was, 33_333_000, "picture {k}");
                }
                last = Some(picture);
            }
            // The clock waited for a late picture: both are that much later from there on.
            let was = stamp(&g, media + 500_000, 0);
            g.wall0 += Duration::from_millis(34);
            assert_eq!(stamp(&g, media + 500_000, 0) - was, 34 * MS);
            // After a pause at 600 ms: a picture that was late then, and its sound.
            g.media0 = media + 600_000;
            g.wall0 += Duration::from_secs(5);
            let t = media + 580_000;
            assert_eq!(stamp(&g, t, 25), stamp(&g, t, 21));
            assert_eq!(stamp(&g, media + 600_000, 0) - stamp(&g, t, 21), 20 * MS);
        }
    }

    /// Paused, only the picture asked for goes; held (a seek under way), nothing.
    #[test]
    fn paused_or_held() {
        let at = OnTime::new(0, true, 0);
        at.put((0, 1), sound());
        at.put((40, 0), picture());
        let mut g = at.state.lock_ok();
        g.held = true;
        assert_eq!(g.next(&FILE), Step::Idle);
        g.held = false;
        assert_eq!(g.next(&FILE), Step::Go((40, 0), Duration::ZERO));
        g.queue.remove(&(40, 0));
        assert_eq!(g.next(&FILE), Step::Idle);
    }

    const MS: i64 = 1_000_000;

    /// What goes out: the sound, its AAC, when it was due, and its account.
    type Went = (AudioBlock, Option<CodedAudio>, i64, Option<Account>);

    /// An output's clips on pretend time: this machine's clock and the players' read alike,
    /// and the sound clock, `named` so, is 1000 s ahead of them.
    struct Clips {
        named: Clock,
        places: Places,
        /// The account of what goes on where the last block that went out ends.
        next: Option<Account>,
    }

    impl Clips {
        fn on(named: Clock) -> Clips {
            Clips {
                named,
                places: Places::default(),
                next: None,
            }
        }

        /// A clip whose media time `media` (µs) is due at `wall` ms.
        fn clip(media: i64, wall: u64) -> Arc<OnTime> {
            let at = OnTime::new(0, false, 0);
            at.state.lock_ok().runs_from(media, wall);
            at
        }

        /// Sound of media time `t` (µs) at its time, `n` samples of it, `late` ms after it was
        /// due.
        fn sound(&mut self, at: &OnTime, t: i64, n: usize, late: i64) -> Option<Went> {
            let coded = CodedAudio {
                data: vec![0],
                config: vec![0x11, 0x90],
                samples: 1024,
                channels: 1,
                sample_rate: RATE,
            };
            let item = Item::Audio(AudioBlock::new(RATE, vec![vec![0.5; n]]), Some(coded));
            self.goes(at, t, item, late)
        }

        fn goes(&mut self, at: &OnTime, t: i64, item: Item, late: i64) -> Option<Went> {
            let mut g = at.state.lock_ok();
            let now = g.wall0.as_nanos() as i64 + (t - g.media0) * 1_000 + late * MS;
            let due = g.due_mono(t, Duration::from_nanos(now as u64), now);
            let clock = SoundClock {
                mapping: idn_open_protocol::ptp::Mapping {
                    mono_ns: 0,
                    site_ns: 1_000_000_000_000,
                    rate: 1.0,
                },
                clock: self.named,
            };
            let (item, account) = g.placed(t, item, due, &mut self.places, Some(clock))?;
            let Item::Audio(a, coded) = item else {
                panic!("sound");
            };
            self.next = account.map(|by| by.skip(a.channels[0].len()));
            Some((a, coded, due, account))
        }

        /// What was put back into the queue, at its own time.
        fn rest(&mut self, at: &OnTime) -> (i64, Went) {
            let (k, item) = at.state.lock_ok().queue.pop_first().expect("the rest");
            assert_eq!(k.1, 1);
            (k.0, self.goes(at, k.0, item, 0).expect("has room now"))
        }
    }

    impl Due {
        /// The clock started, or went on again, at `wall` ms with media time `media`.
        fn runs_from(&mut self, media: i64, wall: u64) {
            (self.media0, self.wall0) = (media, Duration::from_millis(wall));
        }
    }

    /// The media time (µs) of AAC block `k`.
    fn aac(k: i64) -> i64 {
        k * 1024 * 1_000_000 / i64::from(RATE)
    }

    /// By the numbers every block begins where the one before ends, however late it is handed
    /// over, also across the seam of a loop, where a pass's last block is cut short. After a
    /// pause the numbers are as much further on as it was long.
    #[test]
    fn a_clip_s_sound_is_numbered_from_block_to_block() {
        let mut clips = Clips::on(Clock::Site(7));
        let at = Clips::clip(0, 40);
        for k in 0..100 {
            let was = clips.next;
            let (_, coded, due, account) =
                (clips.sound(&at, aac(k), 1024, [0, 3, 12][k as usize % 3])).expect("room");
            let account = account.expect("a named clock");
            assert_eq!((account.rate, account.added_ns), (RATE, 0));
            assert!(coded.is_some(), "its AAC goes along");
            assert!(was.is_none_or(|n| n == account), "block {k}");
            // (It is taken when it is due.)
            let off = account.earliest() - 1_000_000_000_000 - i128::from(due);
            assert!(off.abs() < 30_000, "block {k}: {off} ns");
        }
        // The pass ends 500 samples into its last block; the next goes on from there.
        let seam = aac(100) + 500 * 1_000_000 / i64::from(RATE);
        let was = clips.next;
        let (_, _, _, last) = clips.sound(&at, aac(100), 500, 0).expect("room");
        assert_eq!(last, was);
        for k in 0..50 {
            let was = clips.next;
            let (_, _, _, account) = clips.sound(&at, seam + aac(k), 1024, 0).expect("room");
            assert_eq!(account, was, "block {k} of the second pass");
        }
        // Paused inside the last block, for 5 s.
        let (next, t) = (clips.next.expect("numbered"), seam + aac(50));
        let stopped = 40 + (t / 1_000) as u64 - 8;
        at.state.lock_ok().runs_from(t - 8_000, stopped + 5_000);
        let (_, _, _, account) = clips.sound(&at, t, 1024, 0).expect("room");
        let on = account.expect("numbered").first - next.first;
        // (The pause began on a whole millisecond here.)
        assert!((on - 5 * i64::from(RATE)).abs() <= 48, "{on}");
    }

    /// New sound that is due while the last block still plays, after a seek or as the next
    /// clip of a list begins: the part that block has no room for is left out, and the rest
    /// goes at its own time, as samples, right after it. What lies in that block whole doesn't
    /// go at all. New sound that is due later goes whole, and the time between is left out of
    /// the numbers.
    #[test]
    fn numbers_never_go_back_at_a_seek_or_from_clip_to_clip() {
        // (A seek moves the one clip's clock; another clip has its own.)
        for another in [false, true] {
            let mut clips = Clips::on(Clock::Own(3));
            let first = Clips::clip(0, 0);
            let begin = clips.sound(&first, 0, 1024, 0).expect("room").3;
            let end = clips.next;
            let at = if another {
                Clips::clip(70_000_000, 5)
            } else {
                first.state.lock_ok().runs_from(70_000_000, 5);
                first
            };
            // 10 ms and 10 ms: due 5 and 15 ms after the last one, which ends at 21.3.
            assert!(clips.sound(&at, 70_000_000, 480, 0).is_none());
            assert!(at.state.lock_ok().queue.is_empty(), "nothing is left of it");
            assert!(clips.sound(&at, 70_010_000, 480, 0).is_none());
            let (t, (a, coded, due, account)) = clips.rest(&at);
            assert_eq!(t, 70_010_000 + 304 * 1_000_000 / 48_000);
            assert_eq!(a.channels[0].len(), 480 - 304);
            assert!(coded.is_none(), "its AAC would be the whole block");
            assert!((due - 21_333_333).abs() < 1_000, "{due}");
            assert_eq!(account, end);
            let was = clips.next;
            let (a, coded, _, account) = clips.sound(&at, 70_020_000, 480, 0).expect("room");
            assert_eq!((a.channels[0].len(), coded.is_some()), (480, true));
            assert_eq!(account, was, "and on from there");
            // 300 ms after the first block began: a gap as long as it is.
            at.state.lock_ok().runs_from(20_000_000, 300);
            let (a, _, _, account) = clips.sound(&at, 20_000_000, 480, 0).expect("room");
            assert_eq!(a.channels[0].len(), 480);
            let on = |a: Option<Account>| a.expect("numbered").first;
            assert_eq!(on(account) - on(begin), 300 * 48);
        }
    }

    /// Without a clock that has a name there is no account, and every block goes as it is.
    #[test]
    fn a_clock_without_a_name_numbers_nothing() {
        for named in [Clock::Unlocked, Clock::Counted(1)] {
            let mut clips = Clips::on(named);
            let at = Clips::clip(0, 0);
            for t in [0, 5_000] {
                let (a, coded, _, account) = clips.sound(&at, t, 1024, 0).expect("goes");
                assert_eq!((a.channels[0].len(), coded.is_some()), (1024, true));
                assert_eq!(account, None);
            }
        }
    }

    /// At a receiver on the same clock, each block half a millisecond on its way: measured from
    /// its first second on, over a pause, a seek and the next clip, each of the last two into the
    /// block before. None of it is left out or placed anew, and what is missing in the ring is
    /// the pause alone.
    #[test]
    fn a_receiver_plays_a_clip_by_its_numbers() {
        use idn_sound::ends::{Grade, NetIn};
        let (writer, reader) = idn_sound::ring::ring(1 << 19);
        let mut net = NetIn::new(
            RATE,
            vec![writer],
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let site = Clock::Site(7);
        let mut clips = Clips::on(site);
        let mut taken: Vec<Account> = Vec::new();
        let mut take = |a: &AudioBlock, due: i64, account: Option<Account>| {
            let account = account.expect("numbered");
            let now = 1_000_000_000_000 + i128::from(due) + 500_000;
            net.arrived(&account, &a.channels, now, site);
            if account.first - taken.first().map_or(account.first, |a| a.first) > 48_000 {
                assert_eq!(net.grade(), Some(Grade::Measured));
            }
            taken.push(account);
        };
        // (Each stretch: the media time and the moment in ms it begins at, two seconds long;
        // the last block of one begins 1984 ms after it and ends 2005.33 ms after it.)
        let mut at = Clips::clip(0, 0);
        for (media, wall, new) in [
            (0, 0, false),
            (2_005_334, 2_305, false),
            (60_000_000, 4_300, false),
            (0, 6_295, true),
        ] {
            if new {
                at = Clips::clip(media, wall);
            } else {
                at.state.lock_ok().runs_from(media, wall);
            }
            for k in 0..94 {
                match clips.sound(&at, media + aac(k), 1024, 0) {
                    Some((a, _, due, account)) => take(&a, due, account),
                    None => {
                        let (_, (a, _, due, account)) = clips.rest(&at);
                        take(&a, due, account);
                    }
                }
            }
        }
        assert_eq!((net.left_out(), net.dropped(), net.taken_anew()), (0, 0, 0));
        let (from, to) = (taken[0].first, clips.next.expect("numbered").first);
        let mut missing = Vec::new();
        reader.missing(from, (to - from) as usize, &mut missing);
        assert_eq!(missing.len(), 1, "{missing:?}");
        let pause = missing[0].end - missing[0].start;
        assert!((pause - 300 * 48).abs() <= 48, "{pause}");
    }
}
