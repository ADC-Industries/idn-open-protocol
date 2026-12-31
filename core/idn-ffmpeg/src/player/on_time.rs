//! What is read and decoded, handed over at its time by a thread of its own: a file read
//! from a share or a disk that wakes up may keep the reading thread waiting for longer than
//! a sound block, and the blocks decoded before still go out on time. (One thread did both:
//! 300 ms of sound lay ready while a read held it.)

use super::*;
use idn_open_protocol::api::{AudioOptions, timestamp_at, timestamp_now};
use idn_open_protocol::audio::pace::SiteRate;
use idn_open_protocol::ptp::mono_ns;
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
        ctl: Arc<Control>,
        file: Facts,
    ) -> io::Result<Self> {
        let due = at.clone();
        let thread = std::thread::Builder::new()
            .name("idn-file-out".into())
            .spawn(move || {
                let _on = steps::enter(ctl.stop.clone());
                run(&due, &ctl, &file, |item, goes| {
                    send(&out, &ctl, item, goes);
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
/// item and what goes with it, with nothing held.
fn run(at: &OnTime, ctl: &Control, file: &Facts, mut send: impl FnMut(Item, Goes)) {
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
        let tc = g.tc0 + k.0 * 10;
        g.last_tc = g.last_tc.max(tc);
        // (Looked at with the clock moved for it, where it was.)
        let now = g.clock.elapsed();
        let paced_by = g.clock.source_name();
        let goes = Goes {
            timecode: tc,
            by_site: paced_by == "site",
            due: g.due_mono(k.0, now, mono_ns()),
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

fn send(out: &Output, ctl: &Control, item: Item, goes: Goes) {
    #[cfg(not(all(feature = "gpu", target_os = "linux")))]
    let _ = ctl;
    let timecode = Some(goes.timecode);
    // (The time now is what notes how far site time is from the system's clock, once a second:
    // without it these stamps would step when the site clock goes.)
    timestamp_now();
    let timestamp = Some(timestamp_at(goes.due));
    match item {
        Item::Video(Sent { mut frame, precise }) => {
            (frame.timecode, frame.timestamp) = (timecode, timestamp);
            let _ = match precise {
                Some(p) => out.send_planes_precise(frame, p),
                None => out.send_planes(frame),
            };
        }
        #[cfg(all(feature = "gpu", target_os = "linux"))]
        Item::VideoGpu(mut f, pic) => {
            (f.timecode, f.timestamp) = (timecode, timestamp);
            if out.gpu_only() {
                let _ = out.send_planes_gpu_only(f, pic);
                return;
            }
            let hand = ctl.gpu.lock_ok().clone();
            if let Some(hand) = hand {
                // Someone needs the samples since it was queued: read back, once.
                let kept = Default::default();
                match crate::gpu_planes::read_back(&f.planes, &pic, &hand, &kept) {
                    Ok(planes) => {
                        f.planes = Arc::new(planes);
                        let _ = out.send_planes(f);
                    }
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("player: reading a picture back: {e}"))
                    }
                }
            }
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
                    ..Default::default()
                },
            );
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
            audio: None,
            coded: None,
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
            run(&a, &c, &FILE, |_, goes| {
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
}
