//! An output's sound to its receivers: one thread sends every block to all of them, and to
//! the multicast stream, and waits for none; where that is too much for one, further threads
//! take some of the receivers ([`crew`]). Pictures have the receivers' own threads
//! (`session`), so a picture that takes long to encode or to write holds up no sound.
//!
//! A path has two halves: the session opens it, keeps the pictures' ([`Path`]) and gives the
//! sound's ([`SoundWay`]) to its [`SoundSide`]. As the path changes ([`PathChange`]) the sound
//! goes on over the old one until the next is open; then the session takes the old half back
//! and gives the new. While the sound has no path its blocks are kept, for as long as sound
//! may wait ([`sound_wait`]), and go out in order on the next one.
//!
//! The two paths whose writes can wait (the control connection, multi-TCP) have a small
//! thread per receiver that writes ([`SoundWriter`]).

use super::bundle::{Bundle, SLOW_PATH_MS};
use super::*;
use idn_common::pause::Pause;
use idn_common::rt::{Ask, spawn_sound_thread};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::thread::{JoinHandle, Thread};

mod crew;
#[cfg(test)]
mod tests;

use crew::{Crew, Sides};

/// The longest sound waits for a receiver that is behind, by default
/// (`IDN_SOUND_WAIT_MS`).
const SOUND_WAIT: Duration = Duration::from_millis(500);

/// The longest sound waits, where it has to: for a path to open, or for a write on one that
/// can block; past it the oldest goes. `IDN_SOUND_WAIT_MS` (50-5000), else [`SOUND_WAIT`];
/// read once per process.
fn sound_wait() -> Duration {
    static WAIT: OnceLock<Duration> = OnceLock::new();
    *WAIT.get_or_init(|| {
        sound_wait_from(idn_common::switches::value("IDN_SOUND_WAIT_MS").as_deref())
    })
}

/// [`sound_wait`] from the setting's text, if any.
fn sound_wait_from(said: Option<&str>) -> Duration {
    said.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(SOUND_WAIT, |ms| Duration::from_millis(ms.clamp(50, 5000)))
}

/// Blocks the sound's queue has room for from the start (500 ms of 32 samples at 48 kHz are
/// 750): the thread that hands them over doesn't wait for memory.
const ROOM: usize = 1024;

/// A receiver with more blocks than this to get, its path just open, gets them after the others
/// have their new one.
const FEW: usize = 2;

/// Kept blocks each such receiver gets in a turn at least, however little of the block's time is
/// left: one more than come.
const KEPT_LEAST: usize = 2;

/// How long a turn without a block goes on with kept ones: the next block doesn't wait longer.
const SPELL: Duration = Duration::from_micros(250);

/// Blocks that wait for the threads that send them are nearly all gone with this much left...
const NEARLY_EMPTY: Duration = Duration::from_millis(10);

/// ...and when they weren't for so long, further threads or not, the threads don't catch up:
/// every receiver would have its sound late for good...
const BEHIND_FOR: Duration = Duration::from_secs(1);

/// ...so all but the newest go: one gap.
const KEPT_BEHIND: Duration = Duration::from_millis(5);

/// No block left out for so long: the threads keep up again.
const KEEPS_UP: Duration = Duration::from_secs(10);

/// How often an encrypted multicast group is looked after when no sound comes.
const GROUP_LOOK: Duration = Duration::from_millis(200);

/// A path that took this long to open, a few frames, goes on from the newest picture, and the
/// sound from what comes then, unless it went on over the path before.
const CONNECTED_LATE: Duration = Duration::from_millis(100);

/// The longest a path change waits for the sound handed to a QUIC connection to leave.
const LET_GO: Duration = Duration::from_millis(200);

/// The least a packet of sound to a receiver holds, ms (0: each block as it comes): what it
/// asked (`x_idn_audio_ms`), at least `SLOW_PATH_MS` on a slow path. (This machine's rings
/// take the blocks as they come.)
pub(super) fn bundle_ms(asked: u32, slow_path: bool) -> u32 {
    if slow_path {
        asked.max(SLOW_PATH_MS)
    } else {
        asked
    }
}

/// Things in their order with how long each plays, bounded by that. What plays for no time (a
/// message among the sound) is never dropped.
struct Timed<T> {
    q: VecDeque<(Duration, T)>,
    held: Duration,
}

impl<T> Default for Timed<T> {
    fn default() -> Self {
        Timed {
            q: VecDeque::new(),
            held: Duration::ZERO,
        }
    }
}

impl<T> Timed<T> {
    /// Puts `x` last; the oldest go until all that waits plays for `most` at most (a block
    /// longer than that waits alone). Gives how many went.
    fn put(&mut self, len: Duration, x: T, most: Duration) -> u64 {
        let gone = self.make_room(most.saturating_sub(len));
        self.held += len;
        self.q.push_back((len, x));
        gone
    }

    /// Drops the oldest until what waits plays for `most` at most; how many went.
    fn make_room(&mut self, most: Duration) -> u64 {
        let mut gone = 0;
        while self.held > most
            && let Some(i) = self.q.iter().position(|(len, _)| !len.is_zero())
            && let Some((len, _)) = self.q.remove(i)
        {
            self.held = self.held.saturating_sub(len);
            gone += 1;
        }
        gone
    }

    /// Puts `earlier`, in its order, before everything that waits.
    fn put_before(&mut self, earlier: Vec<(Duration, T)>) {
        for (len, x) in earlier.into_iter().rev() {
            self.held += len;
            self.q.push_front((len, x));
        }
    }

    fn take(&mut self) -> Option<T> {
        let (len, x) = self.q.pop_front()?;
        self.held = self.held.saturating_sub(len);
        Some(x)
    }

    fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    fn len(&self) -> usize {
        self.q.len()
    }

    fn clear(&mut self) {
        self.q.clear();
        self.held = Duration::ZERO;
    }
}

/// An output's sound: what waits to be sent, the receivers it goes to, and its thread.
#[derive(Default)]
pub(super) struct SoundOut {
    waiting: BoostMutex<Handed<Arc<MediaFrame>>>,
    /// Replaced whole when a receiver comes or goes: the thread takes the list as it is.
    members: BoostMutex<Arc<Vec<Arc<SoundSide>>>>,
    changed: AtomicBool,
    stop: AtomicBool,
    thread: OnceLock<Thread>,
    worker: Mutex<Option<JoinHandle<()>>>,
    turns: Arc<Turns>,
    /// How many threads send it.
    threads: AtomicUsize,
}

/// How the threads keep up, since the output started. A turn is from taking a block until the
/// way of every receiver has it.
#[derive(Default)]
struct Turns {
    /// Those that took longer than their block plays.
    late: AtomicU64,
    /// The longest, ns.
    worst: AtomicU64,
}

impl Turns {
    /// A turn that took `took`, with a block that plays for `len` (zero: no sound in it, not
    /// counted). `late`: whether the block was late with a thread before; it counts once.
    fn note(&self, took: Duration, len: Duration, late: &AtomicBool) {
        if len.is_zero() {
            return;
        }
        if took > len && !late.swap(true, Ordering::Relaxed) {
            self.late.fetch_add(1, Ordering::Relaxed);
        }
        let ns = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        self.worst.fetch_max(ns, Ordering::Relaxed);
    }

    /// How many were late, and the longest.
    fn seen(&self) -> (u64, Duration) {
        (
            self.late.load(Ordering::Relaxed),
            Duration::from_nanos(self.worst.load(Ordering::Relaxed)),
        )
    }
}

/// Blocks handed to a thread and not yet sent, and how many went lost there since the thread
/// last looked.
struct Handed<T> {
    blocks: Timed<T>,
    lost: u64,
    /// Since when there was never [`NEARLY_EMPTY`] or less left.
    behind: Option<Instant>,
}

impl<T> Default for Handed<T> {
    fn default() -> Self {
        Handed {
            blocks: Timed::default(),
            lost: 0,
            behind: None,
        }
    }
}

impl<T> Handed<T> {
    /// Puts `x`, which plays for `len`, last; what waits for longer than sound may goes.
    fn put(&mut self, len: Duration, x: T) {
        self.lost += self.blocks.put(len, x, sound_wait());
    }

    /// The next block, how many were left out before it, and how much still waits. (Blocks wait
    /// here for no receiver, only for the thread: where that doesn't catch up, all but the newest
    /// are left out.)
    fn take(&mut self, now: Instant) -> (Option<T>, u64, Duration) {
        let mut next = self.blocks.take();
        let newest = self.blocks.q.back().map_or(Duration::ZERO, |(len, _)| *len);
        if self.blocks.held <= NEARLY_EMPTY.max(newest) {
            self.behind = None;
        } else if now.saturating_duration_since(*self.behind.get_or_insert(now)) >= BEHIND_FOR {
            self.behind = None;
            self.lost += 1 + self.blocks.make_room(KEPT_BEHIND.max(newest));
            next = self.blocks.take();
        }
        (next, std::mem::take(&mut self.lost), self.blocks.held)
    }
}

/// What the log is told about blocks left out because the threads can't keep up: once as it
/// starts, and once it is over.
#[derive(Default)]
struct Behind {
    /// The last block left out, while it goes on.
    last: Option<Instant>,
    lost: u64,
}

impl Behind {
    /// `lost` more were left out by `now`; gives a line to log, if there is one.
    fn note(&mut self, lost: u64, now: Instant, name: &str, threads: usize) -> Option<String> {
        if lost > 0 {
            self.lost += lost;
            let goes_on = self.last.replace(now).is_some();
            return (!goes_on).then(|| {
                format!(
                    "sound of {name:?}: this machine can't send it to all its receivers in time \
                     (by {threads} of its threads): blocks are left out"
                )
            });
        }
        let last = self.last?;
        if now.saturating_duration_since(last) < KEEPS_UP {
            return None;
        }
        self.last = None;
        let lost = std::mem::take(&mut self.lost);
        Some(format!(
            "sound of {name:?}: sent in time again; {lost} blocks were left out"
        ))
    }
}

impl SoundOut {
    /// Starts the thread, which sends to `group` (the multicast stream's sound) too, and
    /// looks after its key. Without it (a routing source) sound handed over goes nowhere.
    /// `name`: the output's, for the log.
    pub(super) fn start(
        self: &Arc<Self>,
        name: &str,
        cache: Arc<EncodeCache>,
        group: Option<GroupSound>,
    ) -> io::Result<()> {
        self.start_with(name, cache, group, crew::sound_threads())
    }

    /// [`start`](Self::start), with `most` threads at most.
    fn start_with(
        self: &Arc<Self>,
        name: &str,
        cache: Arc<EncodeCache>,
        group: Option<GroupSound>,
        most: usize,
    ) -> io::Result<()> {
        crate::log::later_ready();
        self.waiting.lock_ok().blocks.q.reserve(ROOM);
        let (own, name) = (self.clone(), name.to_owned());
        let line = Line {
            sides: Default::default(),
            cache,
            group,
            crew: Crew::new(most, self.turns.clone()),
        };
        let run = move || own.run(line, &name);
        let worker = spawn_sound_thread("idn-sound-out", Ask::AtOnce, run)?;
        let _ = self.thread.set(worker.thread().clone());
        *self.worker.lock_ok() = Some(worker);
        Ok(())
    }

    /// Ends the threads, and waits for them.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
        idn_common::worker::join_taken(&self.worker);
    }

    /// Hands over a block of sound: at once, whatever any receiver is doing. (With the
    /// threads held up for longer than sound may wait, the oldest goes.)
    pub(super) fn push(&self, f: Arc<MediaFrame>) {
        if self.thread.get().is_none() {
            return;
        }
        let len = sound_len(&f);
        self.waiting.lock_ok().put(len, f);
        self.wake();
    }

    fn wake(&self) {
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    /// The threads' turns that took longer than their block plays, and the longest turn.
    pub(super) fn turns(&self) -> (u64, Duration) {
        self.turns.seen()
    }

    /// How many threads send it now (0 on a routing source).
    pub(super) fn threads(&self) -> usize {
        self.threads.load(Ordering::Relaxed)
    }

    /// Takes in a receiver, until what this gives is dropped.
    pub(super) fn join(self: &Arc<Self>, side: Arc<SoundSide>) -> SoundMember {
        self.change(|sides| sides.push(side.clone()));
        SoundMember {
            out: self.clone(),
            side,
        }
    }

    fn change(&self, with: impl FnOnce(&mut Vec<Arc<SoundSide>>)) {
        // (Two receivers at once: each changes what the other left.)
        let _old = {
            let mut m = self.members.lock_ok();
            let mut sides = Vec::clone(&**m);
            with(&mut sides);
            std::mem::replace(&mut *m, Arc::new(sides))
        };
        self.look();
    }

    /// The thread has something to look at besides blocks: receivers that came or went, a path.
    fn look(&self) {
        self.changed.store(true, Ordering::Release);
        self.wake();
    }

    fn run(&self, mut line: Line, name: &str) {
        // (Blocks that come without a break: a real-time thread must let go of its CPU.)
        let mut pause = Pause::new();
        let mut behind = Behind::default();
        // (A turn without a block only once something is due, or changed: with one after every
        // block every receiver was gone over twice.)
        let (mut due, mut look) = (None, true);
        while !self.stop.load(Ordering::Acquire) {
            pause.turn();
            let (block, lost, waits) = self.waiting.lock_ok().take(Instant::now());
            let taken = Instant::now();
            // (After the block is taken: whoever joined before it was handed over gets it.)
            if self.changed.swap(false, Ordering::AcqRel) {
                line.sides = self.members.lock_ok().clone();
                line.crew.take_in(&line.sides);
                // (A path given: what is kept for it goes, by the thread that has the receiver.)
                line.crew.look();
                look = true;
            }
            if block.is_none() && !look {
                rest(due);
                look = true;
                continue;
            }
            due = line.turn(taken, block.as_ref(), lost);
            look = false;
            if let Some(f) = &block {
                let (took, len) = (taken.elapsed(), sound_len(f));
                self.turns.note(took, len, line.crew.late());
                // (Receivers that come to this thread may bring blocks with them.)
                look = line.crew.mind(&line.cache, len, took, waits);
            }
            let threads = line.crew.threads();
            self.threads.store(threads, Ordering::Relaxed);
            let lost = lost + line.crew.left_out();
            if let Some(said) = behind.note(lost, taken, name, threads) {
                crate::log::log_later(said);
            }
        }
    }
}

/// Until something is `due`, or the thread is woken.
fn rest(due: Option<Duration>) {
    match due {
        Some(t) => std::thread::park_timeout(t),
        None => std::thread::park(),
    }
}

/// A receiver's place among those the sound goes to. Dropped, whatever ended its session, it
/// gets no more, and its paths are let go.
pub(super) struct SoundMember {
    out: Arc<SoundOut>,
    side: Arc<SoundSide>,
}

impl std::ops::Deref for SoundMember {
    type Target = SoundSide;

    fn deref(&self) -> &SoundSide {
        &self.side
    }
}

impl SoundMember {
    /// The receiver's path changes from here on (`now`). With `goes_on` the sound stays on the
    /// one it has until the next is open; else that is taken back at once, and the sound kept.
    pub(super) fn change(&self, goes_on: bool, now: Instant) -> PathChange<'_> {
        if !goes_on {
            self.side.take_back();
        }
        PathChange {
            member: self,
            goes_on,
            started: now,
            late: false,
        }
    }

    /// The sound goes by `way` from now on: what was kept for it at once, or, after a path
    /// that took long to open (`late`), only what comes from now on.
    pub(super) fn give(&self, way: SoundWay, late: bool) -> io::Result<()> {
        self.side.give(way, late)?;
        self.out.look();
        Ok(())
    }
}

impl Drop for SoundMember {
    fn drop(&mut self) {
        self.side.end();
        self.out
            .change(|sides| sides.retain(|s| !Arc::ptr_eq(s, &self.side)));
    }
}

/// A receiver's path changing: one owner of the sound's half at a time, and never sound on two
/// paths. The session opens the next path, says so ([`opened`](Self::opened)), closes the old
/// one, then gives the sound the new ([`give`](Self::give)). Dropped before (no path could be
/// opened: the session ends), the sound stays where it is.
pub(super) struct PathChange<'a> {
    member: &'a SoundMember,
    goes_on: bool,
    started: Instant,
    late: bool,
}

impl PathChange<'_> {
    /// The next path is open: the sound leaves the old one, which may be closed now, and is
    /// kept until [`give`](Self::give). Whether opening took so long that the pictures go on
    /// from the newest.
    pub(super) fn opened(&mut self, now: Instant) -> bool {
        if self.goes_on {
            self.member.take_back();
        }
        self.late = now.saturating_duration_since(self.started) >= CONNECTED_LATE;
        self.late
    }

    /// The sound goes by `way`. (Kept since a path that took long to open was begun, it would
    /// come as a burst of late sound: only what comes now goes then. What went on over the old
    /// path is not late.)
    pub(super) fn give(self, way: SoundWay) -> io::Result<()> {
        self.member.give(way, self.late && !self.goes_on)
    }
}

/// What the sound's thread goes over each turn: the multicast stream, this machine's sound
/// ring, and every receiver, or its share of them.
struct Line {
    /// Every receiver.
    sides: Sides,
    cache: Arc<EncodeCache>,
    group: Option<GroupSound>,
    crew: Crew,
}

impl Line {
    /// Sends `block`, if one came, to everybody (`lost` before it were dropped), the other
    /// threads' receivers by them, and to this thread's what is due by `now`. Gives how long
    /// nothing more is; `None`: until there is something new.
    fn turn(
        &mut self,
        now: Instant,
        block: Option<&Arc<MediaFrame>>,
        lost: u64,
    ) -> Option<Duration> {
        let began = Instant::now();
        let mut due = None;
        let (mut in_group, mut group_lost) = (false, false);
        if let Some(group) = &mut self.group {
            if let Some(g) = &group.group {
                // (Here and nowhere else: an output with sound alone changes its key too.)
                g.tick();
                due = Some(GROUP_LOOK);
            }
            if let Some(f) = block {
                // (A fault in it, a bug, is this block's alone.)
                let send = || group.send(f, &self.cache);
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(send)) {
                    Ok(None) => {}
                    Ok(Some(true)) => in_group = true,
                    Ok(Some(false)) | Err(_) => group_lost = true,
                }
            }
        }
        // Once for all of them, and only while one of them may take it there.
        let rings = &self.cache.machine;
        let ring = block
            .filter(|f| !f.audio.is_empty() && f.hx_audio.is_none())
            .filter(|_| rings.is_live() && self.sides.iter().any(|s| s.near()))
            .and_then(|f| rings.sound(f));
        if block.is_some() && rings.sound_wanted() {
            // (One of their own threads makes it.)
            for s in self.sides.iter().filter(|s| s.near()) {
                s.trouble.frames.poke();
            }
        }
        let block = block.map(|f| Block {
            n: self.crew.number(),
            f,
            ring,
            in_group,
        });
        let missed = Missed {
            all: lost,
            group: group_lost.into(),
            here: 0,
        };
        if let Some(b) = block {
            self.crew.hand_out(b, missed, began);
        }
        let until = began + block.map_or(SPELL, |b| sound_len(b.f) / 2);
        let sides = self.crew.own().unwrap_or(&self.sides);
        let next = serve_all(0, sides, now, block, missed, &self.cache, until);
        sooner(due, next)
    }
}

/// The sooner of two times something is due, where it is.
fn sooner(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// A turn of thread `me` for each of `sides`: `block` (`missed` before it) and what is due by
/// `now`; then, to those whose path was just opened, what is kept for them, a block each in turn and
/// until `until` at most, so that nobody's new block waits for another's old ones. Gives when
/// the next is due.
fn serve_all(
    me: usize,
    sides: &[Arc<SoundSide>],
    now: Instant,
    block: Option<Block>,
    missed: Missed,
    cache: &EncodeCache,
    until: Instant,
) -> Option<Duration> {
    let mut due = None;
    let mut with_kept: Vec<&SoundSide> = Vec::new();
    for side in sides {
        let began = block.map(|_| Instant::now());
        if let Some((next, more)) = guarded(side, || side.serve(me, now, block, missed, cache)) {
            due = sooner(due, next);
            if more {
                with_kept.push(side);
            }
        }
        if let Some(t) = began {
            let ns = u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX);
            side.spent.fetch_add(ns, Ordering::Relaxed);
        }
    }
    let mut each = 0;
    while !with_kept.is_empty() && (each < KEPT_LEAST || Instant::now() < until) {
        with_kept.retain(|side| guarded(side, || side.send_kept(me, now, cache)).unwrap_or(false));
        each += 1;
    }
    if with_kept.is_empty() {
        due
    } else {
        Some(Duration::ZERO)
    }
}

/// `work` for `side`; `None`: an internal error, which ends its sound. (One receiver's fault is
/// not the others'.)
fn guarded<T>(side: &SoundSide, work: impl FnOnce() -> T) -> Option<T> {
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).ok();
    if done.is_none() {
        side.trouble
            .say("its sound ended by an internal error".into());
        side.end();
    }
    done
}

/// A block of sound in its turn.
#[derive(Clone, Copy)]
struct Block<'a> {
    /// Its number: a receiver that changes threads gets none twice by that.
    n: u64,
    f: &'a Arc<MediaFrame>,
    /// Its place in the sound ring: its number, the generation the ring came with.
    ring: Option<(u64, u64)>,
    /// It went out on the multicast stream.
    in_group: bool,
}

/// Blocks that didn't go out since the one before.
#[derive(Clone, Copy, Default)]
struct Missed {
    /// To nobody, in any way.
    all: u64,
    /// On the multicast stream: they couldn't be sent.
    group: u64,
    /// To one thread's receivers, but for those that have them from the stream or a ring.
    here: u64,
}

/// The multicast stream's sound (§6.4), from a socket of its own that never waits.
pub(super) struct GroupSound {
    pub(super) sock: UdpSocket,
    pub(super) to: SocketAddr,
    pub(super) id: u32,
    pub(super) seq: u16,
    pub(super) packets: udp::Packets,
    /// Where the stream is encrypted (§E.17).
    pub(super) group: Option<Arc<crate::mcast::Group>>,
    pub(super) sent: Arc<McSent>,
    pub(super) demand: Arc<BoostMutex<(usize, usize)>>,
    /// As the stream's sound is sent: not scrambled (§6.4.2).
    pub(super) wants: Wants,
}

/// The sound's place among the multicast streams.
const GROUP_STREAM: usize = 2;

impl GroupSound {
    /// `f` on the stream, while some receiver is on it. Whether it went there; `None`: nobody is
    /// on it, or there is nothing to send.
    fn send(&mut self, f: &Arc<MediaFrame>, cache: &EncodeCache) -> Option<bool> {
        let (high, low) = *self.demand.lock_ok();
        if high + low == 0 {
            return None;
        }
        let m = sound_message(f, &self.wants, cache)?;
        let sent = match &self.group {
            // (Any receiver may be on it: in the form they all take.)
            None => self
                .packets
                .send_message(
                    &self.sock,
                    self.to,
                    &m,
                    self.id,
                    &mut self.seq,
                    udp::Form::Ndi,
                )
                .map(|()| m.len()),
            // Signed, packetised a little smaller, then sealed (§E.17.3, §E.17.4), in the short
            // form, which every receiver on it takes (§E.33).
            Some(g) => {
                let stream = GROUP_STREAM as u8;
                let m = g.sign_message(stream, &m);
                if g.test_drop(&m) {
                    return Some(true);
                }
                let size = udp::NDI_DATA_PACKET - crate::mcast::OVERHEAD;
                let sealed: Vec<Vec<u8>> = udp::packetize_short(&m, self.id, &mut self.seq, size)
                    .iter()
                    .map(|p| g.seal(stream, p))
                    .collect();
                crate::transport::send_batch(&self.sock, self.to, &sealed).map(|()| m.len())
            }
        };
        if let Ok(bytes) = sent {
            self.sent.message(GROUP_STREAM, bytes);
            self.sent.frame([false, false, true]);
        }
        Some(sent.is_ok())
    }
}

/// The sound's half of a path, as the session opened it.
pub(super) enum SoundWay {
    /// On the control connection (§1.6), by the receiver's writer there.
    Control,
    Link(Arc<crate::link::LinkMedia>),
    Squic(Arc<crate::squic::SquicSender>),
    /// QUIC (chapter 2): the sound's stream, fed without the pictures' driver.
    Quic(crate::quic::client::StreamSender),
    Udp(Box<UdpSound>),
    /// Multi-TCP (§6.2): the sound's two connections.
    Tcp([TcpStream; 2]),
    /// The multicast stream carries it: nothing is sent to this receiver.
    Multicast,
    /// For a test: whether the message was taken.
    #[cfg(test)]
    Test(Box<dyn FnMut(Bytes) -> bool + Send>),
}

/// UDP's sound (§6.3), from a socket of its own that never waits.
pub(super) struct UdpSound {
    sock: UdpSocket,
    to: SocketAddr,
    id: u32,
    seq: u16,
    packets: udp::Packets,
    /// How its messages are cut.
    form: udp::Form,
    failing_since: Option<Instant>,
}

impl UdpSound {
    /// To `to`, as message stream `id`, its messages cut in `form`.
    pub(super) fn new(to: SocketAddr, id: u32, form: udp::Form) -> io::Result<Self> {
        let sock = UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
        sock.set_nonblocking(true)?;
        let _ = socket2::SockRef::from(&sock).set_send_buffer_size(1 << 20);
        Ok(UdpSound {
            sock,
            to,
            id,
            seq: 0,
            packets: Default::default(),
            form,
            failing_since: None,
        })
    }

    /// Sends `m`: whether it went. A transient error (no room in the socket's buffer, a
    /// moment without a route) loses this one; an error that lasts [`UDP_FAILING`] is one.
    fn send(&mut self, m: &[u8], now: Instant) -> io::Result<bool> {
        match self
            .packets
            .send_message(&self.sock, self.to, m, self.id, &mut self.seq, self.form)
        {
            Ok(()) => {
                self.failing_since = None;
                Ok(true)
            }
            Err(e) => {
                let since = *self.failing_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= UDP_FAILING {
                    return Err(e);
                }
                Ok(false)
            }
        }
    }
}

/// The sound's half of a path, in use.
enum Way {
    /// By [`Side::control`].
    Control,
    Link(Arc<crate::link::LinkMedia>),
    Squic(Arc<crate::squic::SquicSender>),
    Quic(crate::quic::client::StreamSender),
    Udp(Box<UdpSound>),
    Tcp(Arc<SoundWriter>),
    Multicast,
    #[cfg(test)]
    Test(Box<dyn FnMut(Bytes) -> bool + Send>),
}

impl Way {
    /// Whether it still takes sound. (On one that failed nothing more is put: it goes on the
    /// next, if the path is just changing; else the session ends.)
    fn takes(&self) -> bool {
        match self {
            Way::Tcp(w) => !w.stopped(),
            _ => true,
        }
    }
}

/// Why a receiver's sound can't go on, for its session, which ends by it.
struct Trouble {
    why: BoostMutex<Option<String>>,
    /// The same of the path alone: forgotten when the next one takes over.
    path: BoostMutex<Option<String>>,
    /// The session waits here for its pictures.
    frames: Arc<FrameQueue>,
}

impl Trouble {
    fn say(&self, why: String) {
        self.why.lock_ok().get_or_insert(why);
        self.frames.poke();
    }

    fn say_path(&self, why: String) {
        self.path.lock_ok().get_or_insert(why);
        self.frames.poke();
    }
}

/// Writes a whole message, waiting as long as that takes.
pub(super) type Sink = Box<dyn FnMut(&[u8]) -> io::Result<()> + Send>;

/// Where a receiver is, for its sound.
#[derive(Clone, Copy, Default)]
pub(super) struct Whereabouts {
    /// Over Wi-Fi or a tunnel: blocks are joined.
    pub(super) slow_path: bool,
    /// On this machine (§E.26).
    pub(super) this_machine: bool,
}

/// One receiver's sound: what it wants, the path it takes now, and what is kept while it has
/// none. Used by the sound's thread, which waits for nothing here, and by the session, which
/// opens and closes the paths.
pub(super) struct SoundSide {
    client: Arc<ClientShared>,
    /// As the reader hears them.
    wants: Arc<Mutex<Option<Wants>>>,
    trouble: Arc<Trouble>,
    at: Whereabouts,
    /// The longest its sound waits ([`sound_wait`]).
    most: Duration,
    /// Sound came and there is no path for it.
    needs: AtomicBool,
    /// It could take this machine's rings and wants sound.
    near: AtomicBool,
    /// How long its blocks took to send since the threads' work was last looked at, ns.
    spent: AtomicU64,
    /// The control connection, until its writer has it.
    sink: Mutex<Option<Sink>>,
    s: BoostMutex<Side>,
}

/// What of a [`SoundSide`] changes.
#[derive(Default)]
struct Side {
    way: Option<Way>,
    ended: bool,
    /// It had a path: what is lost from then on counts. (What a receiver misses while its first
    /// is opened is no loss, as with its pictures.)
    begun: bool,
    /// Its last path was the multicast stream: what goes out there it has.
    joined: bool,
    /// Blocks on their way out, joined as they will be sent: none for longer than a turn
    /// while there is a path.
    kept: Timed<Arc<MediaFrame>>,
    bundle: Bundle,
    /// When what the bundle holds goes on its own.
    due: Option<Instant>,
    /// What it asked of sound, once it did (`heard`); `f32`, `aac`: asked, but only sent
    /// when it may be.
    wants: Wants,
    heard: bool,
    f32: bool,
    aac: bool,
    /// Its extensions that matter here: `audio-f32`, `audio-account`, `machine`.
    ext: (bool, bool, bool),
    control: Option<Arc<SoundWriter>>,
    /// This machine's rings (§E.26): the generation offered to it, and the one its sound
    /// comes from (told with `x_idn_machine_from`).
    offered: Option<u64>,
    switched: Option<u64>,
    /// The timecode of the last sound sent over the connection, told where the sound leaves
    /// it: the receiver plays the rings' after that.
    sent_after: Option<i64>,
    /// The thread that sends to it, and the number of the last block that it had from one, or
    /// that was before its time.
    thread: usize,
    last: u64,
}

impl SoundSide {
    /// For the receiver of `client`, whose wants are heard in `wants`, whose session waits on
    /// `frames`, and whose control connection is written by `sink`.
    pub(super) fn new(
        client: Arc<ClientShared>,
        wants: Arc<Mutex<Option<Wants>>>,
        frames: Arc<FrameQueue>,
        sink: Sink,
        at: Whereabouts,
    ) -> SoundSide {
        SoundSide {
            client,
            wants,
            trouble: Arc::new(Trouble {
                why: Default::default(),
                path: Default::default(),
                frames,
            }),
            at,
            most: sound_wait(),
            needs: AtomicBool::new(false),
            near: AtomicBool::new(false),
            spent: AtomicU64::new(0),
            sink: Mutex::new(Some(sink)),
            s: Default::default(),
        }
    }

    fn near(&self) -> bool {
        self.near.load(Ordering::Relaxed)
    }

    /// One turn for this receiver by thread `me`: `block` (`missed` before it), and what is due.
    /// Gives when it wants a turn again, and whether more is kept than goes out here
    /// ([`send_kept`](Self::send_kept)).
    fn serve(
        &self,
        me: usize,
        now: Instant,
        block: Option<Block>,
        missed: Missed,
        cache: &EncodeCache,
    ) -> (Option<Duration>, bool) {
        let mut g = self.s.lock_ok();
        let s = &mut *g;
        // (Another thread's by now: that one has all that is to be sent to it.)
        if s.ended || s.thread != me {
            return (None, false);
        }
        // (What it had by the thread before this one.)
        let block = block.filter(|b| b.n > s.last);
        let missed = if block.is_some() {
            missed
        } else {
            Missed::default()
        };
        if !self.take_in(s, now, block, missed, cache) {
            return (None, false);
        }
        let mut more = false;
        if !s.way.as_ref().is_some_and(Way::takes) {
            if !s.kept.is_empty() {
                self.needs.store(true, Ordering::Release);
                self.trouble.frames.poke();
            }
        } else if s.kept.len() > FEW {
            more = true;
        } else {
            while let Some(f) = s.kept.take() {
                self.send(s, &f, now, cache);
            }
        }
        (s.due.map(|d| d.saturating_duration_since(now)), more)
    }

    /// `block` and what is due put behind what is on its way out, where it goes over the path.
    /// Whether the receiver wants sound.
    fn take_in(
        &self,
        s: &mut Side,
        now: Instant,
        block: Option<Block>,
        missed: Missed,
        cache: &EncodeCache,
    ) -> bool {
        if let Some(b) = block {
            s.last = b.n;
        }
        self.look(s);
        if !s.heard {
            return false;
        }
        let near = self.at.this_machine
            && s.wants.audio
            && s.ext.2
            && !self.client.machine_refused.load(Ordering::Relaxed)
            && !matches!(s.way, Some(Way::Multicast));
        self.near.store(near, Ordering::Relaxed);
        if !near {
            // (Taken again later, the rings are handed over to again.)
            s.switched = None;
        }
        if !s.wants.audio {
            s.forget();
            return false;
        }
        self.missed(s, missed);
        match block {
            // Off the multicast stream and not yet on the next path: the stream brought it.
            Some(b) if s.way.is_none() && s.joined && b.in_group => {}
            // (What a path gave back still goes out below: nothing old is left lying.)
            Some(b) if near && self.through_ring(s, b, now, cache) => {}
            Some(b) => {
                let least = bundle_ms(s.wants.audio_ms.unwrap_or(0), self.at.slow_path);
                if least == 0 && s.due.is_none() {
                    // (Nothing joined, nothing held.)
                    self.keep(s, b.f.clone());
                } else {
                    for f in s.bundle.take(b.f.clone(), least) {
                        self.keep(s, f);
                    }
                    s.due = s.bundle.wait().map(|w| now + w);
                }
            }
            // Nothing for a while: sound held for joining goes now.
            None if s.due.is_some_and(|d| d <= now) => {
                s.due = None;
                if let Some(f) = s.bundle.flush() {
                    self.keep(s, f);
                }
            }
            None => {}
        }
        true
    }

    /// Counts what of `m` this receiver, which wants sound, didn't get.
    fn missed(&self, s: &Side, m: Missed) {
        let n = m.all
            + match &s.way {
                _ if s.switched.is_some() => 0,
                Some(Way::Multicast) => m.group,
                _ => m.here,
            };
        if n > 0 {
            left_out(&self.client, n);
        }
    }

    /// Sends the oldest block kept, by thread `me`, while there is a path; whether there are
    /// more.
    fn send_kept(&self, me: usize, now: Instant, cache: &EncodeCache) -> bool {
        let mut g = self.s.lock_ok();
        let s = &mut *g;
        if s.ended || s.thread != me || !s.way.as_ref().is_some_and(Way::takes) {
            return false;
        }
        if let Some(f) = s.kept.take() {
            self.send(s, &f, now, cache);
        }
        !s.kept.is_empty()
    }

    /// `f` put behind what is on its way out: the oldest goes when that is too much.
    fn keep(&self, s: &mut Side, f: Arc<MediaFrame>) {
        let gone = s.kept.put(sound_len(&f), f, self.most);
        self.lost(s, gone);
    }

    /// Counts `n` blocks the receiver won't get.
    fn lost(&self, s: &Side, n: u64) {
        if n > 0 && s.begun {
            left_out(&self.client, n);
        }
    }

    /// What the receiver wants now. (Not while somebody else has a hand on it: as last seen,
    /// until the next block.)
    fn look(&self, s: &mut Side) {
        if let Some(e) = self.client.ext.try_lock_ok() {
            s.ext = (e.has("audio-f32"), e.has("audio-account"), e.has("machine"));
        }
        if let Some(now) = self.wants.try_lock_ok()
            && let Some(w) = now.as_ref()
        {
            let same = s.heard
                && (s.wants.audio, s.wants.audio_ms, s.f32, s.aac)
                    == (w.audio, w.audio_ms, w.audio_f32, w.aac)
                && s.wants.channels == w.channels;
            if !same {
                s.wants = Wants {
                    audio: w.audio,
                    audio_ms: w.audio_ms,
                    channels: w.channels.clone(),
                    ..Default::default()
                };
                (s.heard, s.f32, s.aac) = (true, w.audio_f32, w.aac);
            }
        }
        s.wants.audio_f32 = s.f32 && s.ext.0;
        s.wants.account = s.ext.1;
    }

    /// Whether the receiver has block `b` from this machine's sound ring (§E.26). The first one
    /// it is to take there, once it took the rings, is told on the control connection
    /// (`x_idn_machine_from`), after everything that goes over the connection.
    fn through_ring(&self, s: &mut Side, b: Block, now: Instant, cache: &EncodeCache) -> bool {
        debug_assert!(has_sound(b.f));
        let Some((seq, since)) = b.ring else {
            return false;
        };
        let taken = self.client.machine_ok.load(Ordering::Relaxed);
        // (A sound ring made after the ones it opened: not until it opened that too.)
        let Some(generation) = s.offered.filter(|g| *g == taken && since <= *g) else {
            return false;
        };
        if s.switched == Some(generation) {
            return true;
        }
        let Some(control) = s.control.clone() else {
            return false;
        };
        // (Nor while the sound before it waits for another connection than the one it is told
        // on: the receiver waits a moment only for the last block there.)
        let clear = match &s.way {
            None => false,
            Some(Way::Tcp(w)) => w.is_idle(),
            Some(_) => true,
        };
        if !clear || !s.kept.is_empty() {
            return false;
        }
        s.due = None;
        if let Some(held) = s.bundle.flush() {
            self.send(s, &held, now, cache);
        }
        let after = match s.sent_after {
            Some(t) => format!(r#" sound_after="{t}""#),
            None => String::new(),
        };
        control.hand_over(&format!(
            r#"<x_idn_machine_from gen="{generation}" sound="{seq}"{after}/>"#
        ));
        s.switched = Some(generation);
        true
    }

    /// `f` over the path there is. Never waits.
    fn send(&self, s: &mut Side, f: &Arc<MediaFrame>, now: Instant, cache: &EncodeCache) {
        // AAC only to a receiver getting compressed video (§E.19.2).
        s.wants.aac = s.aac && self.client.coded.load(Ordering::Relaxed);
        if matches!(s.way, None | Some(Way::Multicast)) {
            s.sent_after = None;
            return;
        }
        let Some(m) = sound_message(f, &s.wants, cache) else {
            return;
        };
        let bytes = m.len();
        let went = match &mut s.way {
            Some(Way::Link(l)) => l.send(false, m),
            Some(Way::Squic(q)) => q.send(false, m),
            Some(Way::Quic(q)) => q.send(m),
            Some(Way::Udp(u)) => match u.send(&m, now) {
                Ok(went) => went,
                Err(e) => {
                    self.trouble.say_path(e.to_string());
                    false
                }
            },
            // (Counted by the writer, as they go.)
            Some(Way::Tcp(w)) => {
                w.sound(f, m, self.most);
                s.sent_after = said_time(f);
                return;
            }
            Some(Way::Control) => {
                s.sent_after = said_time(f);
                if let Some(w) = &s.control {
                    w.sound(f, m, self.most);
                }
                return;
            }
            Some(Way::Multicast) | None => return,
            #[cfg(test)]
            Some(Way::Test(t)) => t(m),
        };
        if went {
            count_sound(&self.client, bytes);
            s.sent_after = said_time(f);
        } else {
            left_out(&self.client, 1);
        }
    }

    /// The writer of the control connection, started when first needed. Called by the session
    /// only.
    fn control(&self) -> io::Result<Arc<SoundWriter>> {
        if let Some(w) = self.s.lock_ok().control.clone() {
            return Ok(w);
        }
        let sink = self.sink.lock_ok().take();
        let sink = sink.ok_or_else(|| io::Error::other("no writer for the connection"))?;
        let trouble = self.trouble.clone();
        let failed = move |why| trouble.say(why);
        let w = SoundWriter::start("idn-sound-ctl", self.client.clone(), failed, sink)?;
        self.s.lock_ok().control = Some(w.clone());
        Ok(w)
    }

    fn give(&self, way: SoundWay, late: bool) -> io::Result<()> {
        let way = match way {
            SoundWay::Control => {
                self.control()?;
                Way::Control
            }
            SoundWay::Tcp(mut pair) => {
                let mut seq = 0;
                let sink: Sink =
                    Box::new(move |m: &[u8]| tcp::write_striped(&mut pair, m, &mut seq));
                let trouble = self.trouble.clone();
                let failed = move |why| trouble.say_path(why);
                let client = self.client.clone();
                Way::Tcp(SoundWriter::start("idn-sound-tcp", client, failed, sink)?)
            }
            SoundWay::Link(l) => Way::Link(l),
            SoundWay::Squic(q) => Way::Squic(q),
            SoundWay::Quic(q) => Way::Quic(q),
            SoundWay::Udp(u) => Way::Udp(u),
            SoundWay::Multicast => Way::Multicast,
            #[cfg(test)]
            SoundWay::Test(t) => Way::Test(t),
        };
        // (The old one, taken back, is done with what it had to say.)
        *self.trouble.path.lock_ok() = None;
        let mut s = self.s.lock_ok();
        s.joined = matches!(way, Way::Multicast);
        if late || s.joined {
            let gone = s.forget();
            self.lost(&s, gone);
        }
        s.begun = true;
        s.way = Some(way);
        Ok(())
    }

    /// Takes the sound's half of the path back, before the path changes: once this returns
    /// nothing more goes on it. What comes meanwhile, and what the path hadn't taken yet, is
    /// kept for the next. On the control connection, which stays, the sound that a hand-over to
    /// this machine's rings names is written before that all the same, and not kept. Called by
    /// the session, which waits here for a write that is under way.
    fn take_back(&self) {
        let (way, control) = {
            let mut s = self.s.lock_ok();
            (s.way.take(), s.control.clone())
        };
        let unsent = match way {
            Some(Way::Control) => control.map(|w| w.take_back()).unwrap_or_default(),
            Some(Way::Tcp(w)) => {
                let unsent = w.take_back();
                w.stop();
                unsent
            }
            // (The connection may be closed right after.)
            Some(Way::Link(l)) => let_go(|| l.failed().is_none() && l.sound_waiting() > 0),
            Some(Way::Squic(q)) => let_go(|| q.failed().is_none() && q.sound_waiting() > 0),
            Some(Way::Quic(q)) => let_go(|| q.waiting() > 0),
            _ => Vec::new(),
        };
        let mut s = self.s.lock_ok();
        s.kept.put_before(unsent);
        let gone = s.kept.make_room(self.most);
        self.lost(&s, gone);
    }

    /// This machine's rings (§E.26) offered to the receiver as `generation`, with the
    /// message `xml`: its sound comes over the connection until it takes them. False where
    /// that can't be sent.
    pub(super) fn offer(&self, generation: u64, xml: &str) -> bool {
        let Ok(control) = self.control() else {
            return false;
        };
        let mut s = self.s.lock_ok();
        (s.offered, s.switched) = (Some(generation), None);
        control.text(xml);
        true
    }

    /// Whether sound waits for a path to be opened; asked once.
    pub(super) fn needs_path(&self) -> bool {
        self.needs.swap(false, Ordering::AcqRel)
    }

    /// Why its sound can't go on, whatever its path, once it can't.
    pub(super) fn failed(&self) -> Option<String> {
        self.trouble.why.lock_ok().clone()
    }

    /// Why its sound can't go on over the path it has, once it can't.
    pub(super) fn path_failed(&self) -> Option<String> {
        self.trouble.path.lock_ok().clone()
    }

    /// For a test: its sound can't go on, by its path alone (`path`) or whatever the path.
    #[cfg(test)]
    pub(super) fn fails(&self, path: bool, why: &str) {
        if path {
            self.trouble.say_path(why.into());
        } else {
            self.trouble.say(why.into());
        }
    }

    /// Waits until the sound that waits for the control connection is written, as long as
    /// sound may wait at most: it goes before the next picture there.
    pub(super) fn sound_first(&self) {
        let control = self.s.lock_ok().control.clone();
        if let Some(w) = control {
            w.idle(self.most);
        }
    }

    /// The session has ended: nothing more is sent or kept.
    fn end(&self) {
        let (way, control) = {
            let mut s = self.s.lock_ok();
            s.ended = true;
            s.forget();
            (s.way.take(), s.control.take())
        };
        self.near.store(false, Ordering::Relaxed);
        if let Some(Way::Tcp(w)) = &way {
            w.stop();
        }
        if let Some(w) = control {
            w.stop();
        }
    }
}

impl Side {
    /// Drops what is kept; how many blocks that were (what is held to be joined as one).
    fn forget(&mut self) -> u64 {
        let held = u64::from(self.due.is_some());
        let gone = held + self.kept.make_room(Duration::ZERO);
        self.bundle = Bundle::default();
        self.due = None;
        gone
    }
}

/// `f`'s time, unless it was left to the library: then it names no block.
fn said_time(f: &MediaFrame) -> Option<i64> {
    Some(f.timecode).filter(|&t| t != crate::frame::TIMECODE_SYNTHESIZE)
}

/// Waits while `busy`, at most [`LET_GO`]; nothing comes back from such a path.
fn let_go(busy: impl Fn() -> bool) -> Vec<(Duration, Arc<MediaFrame>)> {
    let end = Instant::now() + LET_GO;
    while busy() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
    }
    Vec::new()
}

/// A block of sound of `bytes` sent to a receiver, in its totals.
fn count_sound(client: &ClientShared, bytes: usize) {
    let t = &client.totals;
    t.audio_frames.fetch_add(1, Ordering::Relaxed);
    t.audio_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
}

/// Counts `n` blocks that don't go out to a receiver: its own, and in the output's totals.
fn left_out(client: &ClientShared, n: u64) {
    client.audio_dropped.fetch_add(n, Ordering::Relaxed);
    client.totals.audio_dropped.fetch_add(n, Ordering::Relaxed);
}

/// The thread that writes one receiver's sound to a connection whose writes can wait, and
/// what waits for it: at most so much sound as may wait ([`sound_wait`]), then the oldest
/// goes.
struct SoundWriter {
    client: Arc<ClientShared>,
    thread: OnceLock<Thread>,
    s: BoostMutex<Writing>,
}

#[derive(Default)]
struct Writing {
    items: Timed<Item>,
    /// A write is under way.
    writing: bool,
    stop: bool,
    /// The session's thread, waiting for a write to end.
    waiter: Option<Thread>,
}

enum Item {
    /// A block, and its message.
    Sound(Arc<MediaFrame>, Bytes),
    /// A message among the sound, in its order.
    Text(Bytes),
    /// The one that names the last block of sound before it (`x_idn_machine_from`): that is
    /// written first, whatever happens to the path.
    HandOver(Bytes),
}

impl Writing {
    /// Whether a hand-over waits here, and the sound before it.
    fn hands_over(&self) -> bool {
        let mut items = self.items.q.iter();
        items.any(|(_, i)| matches!(i, Item::HandOver(_)))
    }

    /// No write is under way any more.
    fn done(&mut self) {
        self.writing = false;
        if let Some(t) = self.waiter.take() {
            t.unpark();
        }
    }
}

impl SoundWriter {
    /// Its thread, named `name`, writing to `sink`; `failed` is told why once that can't go on.
    fn start(
        name: &str,
        client: Arc<ClientShared>,
        failed: impl FnOnce(String) + Send + 'static,
        sink: Sink,
    ) -> io::Result<Arc<SoundWriter>> {
        let w = Arc::new(SoundWriter {
            client,
            thread: OnceLock::new(),
            s: Default::default(),
        });
        let own = w.clone();
        let t = spawn_sound_thread(name, Ask::AtOnce, move || own.run(failed, sink))?;
        let _ = w.thread.set(t.thread().clone());
        Ok(w)
    }

    fn run(&self, failed: impl FnOnce(String), mut sink: Sink) {
        let mut pause = Pause::new();
        loop {
            pause.turn();
            let item = {
                let mut s = self.s.lock_ok();
                s.done();
                if s.stop {
                    return;
                }
                let item = s.items.take();
                s.writing = item.is_some();
                item
            };
            let Some(item) = item else {
                std::thread::park();
                continue;
            };
            let (Item::Sound(_, m) | Item::Text(m) | Item::HandOver(m)) = &item;
            if let Err(e) = sink(m) {
                if matches!(item, Item::Sound(..)) {
                    left_out(&self.client, 1);
                }
                // (Said before the write counts as over: whoever waits for that knows. What
                // still waits stays, for the next path.)
                failed(e.to_string());
                let mut s = self.s.lock_ok();
                s.stop = true;
                s.done();
                return;
            }
            if matches!(item, Item::Sound(..)) {
                count_sound(&self.client, m.len());
            }
        }
    }

    fn put(&self, len: Duration, item: Item, most: Duration) {
        let gone = {
            let mut s = self.s.lock_ok();
            if s.stop {
                // (It failed just now: this block is lost.)
                u64::from(!len.is_zero())
            } else {
                s.items.put(len, item, most)
            }
        };
        if gone > 0 {
            left_out(&self.client, gone);
        }
        self.wake();
    }

    fn wake(&self) {
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    /// Queues block `f`, as message `m`; the oldest go when more than `most` would wait.
    fn sound(&self, f: &Arc<MediaFrame>, m: Bytes, most: Duration) {
        self.put(sound_len(f), Item::Sound(f.clone(), m), most);
    }

    /// Queues the control message `xml`: after the sound queued before it.
    fn text(&self, xml: &str) {
        let m = Frame::text(kind::CONTROL, 0, xml).encode();
        self.put(Duration::ZERO, Item::Text(m.into()), Duration::MAX);
    }

    /// As [`text`](Self::text), for the message that names the last block before it.
    fn hand_over(&self, xml: &str) {
        let m = Frame::text(kind::CONTROL, 0, xml).encode();
        self.put(Duration::ZERO, Item::HandOver(m.into()), Duration::MAX);
    }

    /// The sound not written yet, once no write is under way (one ends by the connection's
    /// write timeout at the latest). Sound before a hand-over isn't given back: it is written,
    /// then the hand-over, before this returns.
    fn take_back(&self) -> Vec<(Duration, Arc<MediaFrame>)> {
        let mut unsent = Vec::new();
        {
            let mut s = self.s.lock_ok();
            let items = std::mem::take(&mut s.items);
            let last = (items.q.iter()).rposition(|(_, i)| matches!(i, Item::HandOver(_)));
            for (i, (len, item)) in items.q.into_iter().enumerate() {
                match item {
                    Item::Sound(f, _) if last.is_none_or(|last| i > last) => unsent.push((len, f)),
                    item => {
                        s.items.put(len, item, Duration::MAX);
                    }
                }
            }
        }
        let most = crate::transport::WRITE_TIMEOUT + Duration::from_secs(1);
        self.wait(most, |s| !s.writing && (s.stop || !s.hands_over()));
        unsent
    }

    /// Whether nothing waits here nor is being written.
    fn is_idle(&self) -> bool {
        let s = self.s.lock_ok();
        !s.writing && s.items.is_empty()
    }

    /// Whether it writes no more (its connection failed).
    fn stopped(&self) -> bool {
        self.s.lock_ok().stop
    }

    /// Waits until nothing waits here nor is being written, `most` at most.
    fn idle(&self, most: Duration) {
        self.wait(most, |s| !s.writing && (s.stop || s.items.is_empty()));
    }

    fn wait(&self, most: Duration, over: impl Fn(&Writing) -> bool) {
        let end = Instant::now() + most;
        loop {
            {
                let mut s = self.s.lock_ok();
                if over(&s) {
                    s.waiter = None;
                    return;
                }
                s.waiter = Some(std::thread::current());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::park_timeout(left);
        }
    }

    /// Ends the thread, after the write that is under way: not waited for.
    fn stop(&self) {
        {
            let mut s = self.s.lock_ok();
            s.stop = true;
            s.items.clear();
        }
        self.wake();
    }
}
