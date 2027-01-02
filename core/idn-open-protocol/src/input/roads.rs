//! An input's two roads to a source that sends over two networks at once ([`crate::roads`]).
//!
//! Each road is a link session of its own. What comes over them is compared where it comes
//! in, before the input's inbox ([`Merge`]): the first copy of a picture or a block of sound
//! goes on, the second is counted and dropped. So nothing after it (the lateness learned,
//! the count of late pictures, the order) ever sees a second copy, and when one road goes
//! the other's copies simply are the first. With one road nothing is compared
//! ([`RoadTap`]).
//!
//! The session keeps one road to talk on; when that one falls silent or closes, the other
//! takes its place in the same session ([`Worker::take_over`]).

use super::session::{Patience, Quiet, Turn};
use super::*;
use crate::roads::{Offer, Way};
use idn_sound::time::Clock;
use std::sync::OnceLock;

/// How many of the last blocks of sound and pictures are remembered: as far as one road may
/// be behind the other (1.4 s of the shortest usual blocks, 4 s of pictures at 60 a second).
const SOUND_KEPT: usize = 2048;
const PICTURES_KEPT: usize = 256;

/// After this long with nothing taken, what comes is new whatever its stamps say: the
/// source's stamps were set back while a road had something missing.
const STILL: Duration = Duration::from_secs(1);

/// After this long with nothing taken, the other road isn't waited for: what one road has
/// goes on, with what is missing before it.
const OTHER_WAIT: Duration = Duration::from_millis(250);

/// How many messages of a road that is ahead wait at most ([`Verdict::Wait`]).
const HELD: usize = 128;

/// How long until a road that is missing is tried again, one that isn't to be had where both
/// needn't be, and one whose far end was another program or refused.
const RETRY: Duration = Duration::from_secs(2);
const RETRY_NONE: Duration = Duration::from_secs(15);
const RETRY_REFUSED: Duration = Duration::from_secs(60);

/// How long the second road's connecting may take, and its far end to say who it is.
const CONNECT: Duration = Duration::from_secs(2);
const GREETING: Duration = Duration::from_secs(5);

/// How long the source's metadata that came over one road waits for the other's copy, and how
/// many messages at most.
const TEXT_KEPT: Duration = Duration::from_secs(10);
const TEXTS_KEPT: usize = 64;

/// What one road brought, of pictures or of sound ([`RoadStats`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct RoadCounts {
    /// Taken from this road: it was the first to bring them.
    pub first: u64,
    /// Second copies, dropped: the other road had brought them already.
    pub duplicates: u64,
    /// Lost on this road: the other brought them and this one never did.
    pub lost: u64,
    /// Lost on the other road, and here only after something newer had been taken: dropped.
    pub too_late: u64,
    /// How far this road is behind the other where it is the second, in milliseconds,
    /// averaged: what the sound's safety margin must bear when the other goes.
    pub behind_ms: f64,
}

/// One of the two roads to a source that sends over two networks at once
/// ([`InputStats::roads`]). The counts are the session's.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RoadStats {
    /// The source's address on this network.
    pub source: SocketAddr,
    /// This machine's address there, and the interface's name (empty: as the system's
    /// routes chose it).
    pub local: Option<Ipv4Addr>,
    /// That interface's name.
    pub interface: String,
    /// It carries now.
    pub up: bool,
    /// What came over it of the pictures.
    pub pictures: RoadCounts,
    /// What came over it of the sound.
    pub sound: RoadCounts,
}

/// What tells a picture or a block of sound from the others of its source: the same on both
/// roads, as the source stamps it before it goes out on either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stamp {
    /// Sound with numbers: which samples of which clock.
    Samples {
        clock: Clock,
        rate: u32,
        first: i64,
        end: i64,
    },
    /// By the source's stamps; `part`: a picture's field, a block's length.
    Time {
        timestamp: i64,
        timecode: i64,
        part: u32,
    },
}

impl Stamp {
    /// The stamp of a message, and whether it is a picture that builds on the one before it
    /// (changed regions, a compressed picture that is no keyframe). `None`: not to be
    /// compared (it can't be read, or is of another kind).
    fn of(kind: MediaKind, f: &Frame) -> Option<(Stamp, bool)> {
        match kind {
            MediaKind::Video if f.kind == kind::VIDEO => {
                let h = VideoHeader::parse(&f.ext).ok()?;
                let leans = h.fourcc == crate::regions::FOURCC
                    || (Codec::from_fourcc(h.fourcc).is_some()
                        && hx::CompressedPacket::parse(&f.payload).is_ok_and(|p| !p.keyframe()));
                let stamp = Stamp::Time {
                    timestamp: h.timestamp,
                    timecode: h.timecode,
                    part: h.field_id,
                };
                Some((stamp, leans))
            }
            MediaKind::Audio if f.kind == kind::AUDIO => {
                let h = AudioHeader::parse(&f.ext).ok()?;
                // (Numbers of no known clock mean nothing beside others.)
                let numbered = h.account.filter(|a| a.clock.same_as(&a.clock));
                let stamp = match numbered {
                    Some(a) => Stamp::Samples {
                        clock: a.clock,
                        rate: a.rate,
                        first: a.first,
                        end: a.first.saturating_add(i64::from(h.samples)),
                    },
                    None => Stamp::Time {
                        timestamp: h.timestamp,
                        timecode: h.timecode,
                        part: h.samples,
                    },
                };
                Some((stamp, false))
            }
            _ => None,
        }
    }

    /// The samples from and to, where both are numbers of one clock.
    fn samples_beside(&self, other: &Stamp) -> Option<(i64, i64)> {
        match (self, other) {
            (
                Stamp::Samples {
                    clock,
                    rate,
                    first,
                    end,
                },
                Stamp::Samples {
                    clock: c, rate: r, ..
                },
            ) if clock == c && rate == r => Some((*first, *end)),
            _ => None,
        }
    }

    /// Whether it comes after `newest` by the source's own stamps. (Numbers of another clock
    /// can't be told apart so.)
    fn after(&self, newest: &Stamp) -> bool {
        match (self, newest) {
            (
                Stamp::Time {
                    timestamp,
                    timecode,
                    part,
                },
                Stamp::Time {
                    timestamp: t,
                    timecode: c,
                    part: p,
                },
            ) => (timestamp, timecode, part) > (t, c, p),
            _ => false,
        }
    }
}

/// What becomes of a copy ([`Lane::offer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The first: it goes on.
    Take,
    /// It goes on, but builds on a picture that never came.
    TakeBroken,
    /// Of a block of sound only what follows this many samples is new.
    TakeAfter(usize),
    /// Something between it and what was taken last is missing, and the other road, which is
    /// behind, is bringing it: to be offered again once that road has brought more. (A road
    /// that joins ahead of the other, or lost what the other has.)
    Wait,
    /// Had already, or too old.
    Drop,
}

/// One road's place in what was taken, and its counts.
#[derive(Debug, Default)]
struct Place {
    /// The last item (by its number in the log) that this road has brought too; `None`: it
    /// has just come, and may start anywhere.
    at: Option<u64>,
    counts: RoadCounts,
}

/// The pictures, or the sound, of a source on two roads: what was taken lately, in order, and
/// how far along it each road is. A road brings its messages in order, so a second copy is
/// found where the road is in the log, however far the road is behind and however the stamps
/// jump.
pub(super) struct Lane {
    /// Each item taken and when; the newest has the number `next - 1`.
    log: VecDeque<(Stamp, Instant)>,
    kept: usize,
    next: u64,
    roads: [Place; 2],
}

impl Lane {
    pub(super) fn new(kept: usize) -> Self {
        Lane {
            log: VecDeque::with_capacity(kept),
            kept,
            next: 0,
            roads: Default::default(),
        }
    }

    pub(super) fn counts(&self, road: usize) -> RoadCounts {
        self.roads[road].counts
    }

    /// The number of the oldest item remembered.
    fn oldest(&self) -> u64 {
        self.next - self.log.len() as u64
    }

    fn item(&self, n: u64) -> &(Stamp, Instant) {
        &self.log[(n - self.oldest()) as usize]
    }

    /// `road` starts (again): where it is isn't known.
    pub(super) fn came(&mut self, road: usize) {
        self.roads[road].at = None;
    }

    /// `road` is gone: what it still owed is lost on it.
    pub(super) fn left(&mut self, road: usize) {
        self.pass_over(road, self.next);
        self.came(road);
    }

    /// `road` goes on at item `to`: those before it that it didn't bring are lost on it.
    fn pass_over(&mut self, road: usize, to: u64) {
        let place = &mut self.roads[road];
        if let Some(at) = place.at {
            place.counts.lost += to.saturating_sub(at + 1);
        }
    }

    /// Whether what this road brought last is the last that was taken: what it brings now
    /// follows on that.
    fn at_head(&self, road: usize) -> bool {
        self.next
            .checked_sub(1)
            .is_some_and(|newest| self.roads[road].at == Some(newest))
    }

    /// A message with `stamp` came over `road` at `now`. `leans`: it builds on the message
    /// before it on the same road.
    pub(super) fn offer(
        &mut self,
        road: usize,
        stamp: Stamp,
        leans: bool,
        now: Instant,
    ) -> Verdict {
        let Some(&(newest, taken)) = self.log.back() else {
            return self.take(road, stamp, now);
        };
        if self.at_head(road) {
            return self.take(road, stamp, now);
        }
        if let Some(verdict) = self.copy(road, stamp, now) {
            return verdict;
        }
        // Not brought yet, by a road that isn't where the other one is. Is it newer than all
        // that was taken, and is it what follows on that?
        let placed = self.roads[road].at.is_some();
        let (new, follows) = match stamp
            .samples_beside(&newest)
            .zip(newest.samples_beside(&stamp))
        {
            Some(((first, _), (_, end))) => (first >= end, first == end),
            None => (stamp.after(&newest), placed),
        };
        let idle = now.saturating_duration_since(taken);
        if !new && idle < STILL {
            self.roads[road].counts.too_late += 1;
            return Verdict::Drop;
        }
        // The other road is behind this one and brings what is missing between.
        let other_brings = self.roads[1 - road].at.is_some();
        if (leans || !follows) && other_brings && idle < OTHER_WAIT {
            return Verdict::Wait;
        }
        self.take(road, stamp, now);
        if leans {
            Verdict::TakeBroken
        } else {
            Verdict::Take
        }
    }

    /// Looks for `stamp` among what was taken since this road's place: a second copy, or
    /// sound of which a part was taken. `None`: nothing of it was.
    fn copy(&mut self, road: usize, stamp: Stamp, now: Instant) -> Option<Verdict> {
        let oldest = self.oldest();
        let place = self.roads[road].at;
        let from = place.map_or(oldest, |at| (at + 1).max(oldest));
        let found = |n: &u64| {
            let (taken, _) = self.item(*n);
            match taken
                .samples_beside(&stamp)
                .zip(stamp.samples_beside(taken))
            {
                // (Its first sample is in it.)
                Some(((first, end), (s, _))) => first <= s && s < end,
                None => *taken == stamp,
            }
        };
        // A road that has just come: the newest that fits.
        let n = if place.is_some() {
            (from..self.next).find(found)
        } else {
            (from..self.next).rev().find(found)
        }?;
        // How far it reaches: joined sound may cover several blocks of the other road's, or a
        // part of one.
        let mut done = n;
        let mut rest = None;
        if let Stamp::Samples { end, .. } = stamp {
            let mut reached = None;
            for k in n..self.next {
                let Some((first, e)) = self.item(k).0.samples_beside(&stamp) else {
                    break;
                };
                // (Only what goes on from one to the next.)
                if reached.is_some_and(|r| r != first) || first >= end {
                    break;
                }
                reached = Some(e);
                if e > end {
                    // Its end is inside this one, which the road goes on with.
                    done = k.wrapping_sub(1);
                    break;
                }
                done = k;
            }
            rest = reached.filter(|r| *r < end);
        }
        self.pass_over(road, n);
        let behind = now.saturating_duration_since(self.item(n).1);
        let place = &mut self.roads[road];
        // (Before the first item of all: its place stays unknown.)
        place.at = (done != u64::MAX).then_some(done);
        match (rest, stamp) {
            (
                Some(reached),
                Stamp::Samples {
                    clock,
                    rate,
                    first,
                    end,
                },
            ) => {
                // The rest is new only at the head; else what follows was taken from a later
                // block, and it is too old.
                if done + 1 != self.next {
                    place.counts.too_late += 1;
                    return Some(Verdict::Drop);
                }
                let rest = Stamp::Samples {
                    clock,
                    rate,
                    first: reached,
                    end,
                };
                self.take(road, rest, now);
                Some(Verdict::TakeAfter((reached - first) as usize))
            }
            _ => {
                let c = &mut place.counts;
                c.duplicates += 1;
                c.behind_ms += (behind.as_secs_f64() * 1000.0 - c.behind_ms) / 8.0;
                Some(Verdict::Drop)
            }
        }
    }

    fn take(&mut self, road: usize, stamp: Stamp, now: Instant) -> Verdict {
        self.pass_over(road, self.next);
        if self.log.len() >= self.kept {
            self.log.pop_front();
        }
        self.log.push_back((stamp, now));
        self.roads[road].at = Some(self.next);
        self.roads[road].counts.first += 1;
        self.next += 1;
        Verdict::Take
    }
}

/// A message, and what [`Lane::offer`] goes by.
struct Item {
    f: Frame,
    stamp: Stamp,
    leans: bool,
}

/// Where the messages of a road go: as they came, or `true`: it builds on a picture that
/// never came.
type On<'a> = &'a mut dyn FnMut(Result<Frame, FrameError>, bool);

/// The pictures, or the sound: a [`Lane`], and the messages of the road that is ahead while
/// they wait for the other.
struct Side {
    lane: Lane,
    held: VecDeque<Item>,
    /// Whose they are.
    holder: usize,
}

impl Side {
    fn new(kept: usize) -> Self {
        Side {
            lane: Lane::new(kept),
            held: VecDeque::new(),
            holder: 0,
        }
    }

    fn came(&mut self, road: usize) {
        self.let_go(road);
        self.lane.came(road);
    }

    fn left(&mut self, road: usize) {
        self.let_go(road);
        self.lane.left(road);
    }

    fn let_go(&mut self, road: usize) {
        if self.holder == road {
            self.held.clear();
        }
    }

    /// `item` came over `road` at `now`.
    fn pass(&mut self, road: usize, item: Item, now: Instant, on: On) {
        if self.held.is_empty() || self.holder != road {
            if let Some(item) = self.offer(road, item, now, on) {
                self.hold(road, item);
            } else if !self.held.is_empty() {
                self.go_on(now, on);
            }
        } else {
            // (Behind those of its road that wait.)
            self.hold(road, item);
            self.go_on(now, on);
        }
    }

    fn hold(&mut self, road: usize, item: Item) {
        if self.held.is_empty() {
            self.holder = road;
        }
        if self.holder != road {
            // (Both wait, for each other: as one road came anew. One is enough.)
            self.lane.roads[road].counts.too_late += 1;
            return;
        }
        if self.held.len() >= HELD {
            self.held.pop_front();
            self.lane.roads[road].counts.too_late += 1;
        }
        self.held.push_back(item);
    }

    /// Those that wait, as far as their turn has come.
    fn go_on(&mut self, now: Instant, on: On) {
        while let Some(item) = self.held.pop_front() {
            if let Some(item) = self.offer(self.holder, item, now, on) {
                self.held.push_front(item);
                return;
            }
        }
    }

    /// Hands `item` on if it is to; gives it back if it is to wait.
    fn offer(&mut self, road: usize, item: Item, now: Instant, on: On) -> Option<Item> {
        match self.lane.offer(road, item.stamp, item.leans, now) {
            Verdict::Take => on(Ok(item.f), false),
            Verdict::TakeBroken => on(Ok(item.f), true),
            Verdict::TakeAfter(n) => {
                if let Some(rest) = after(&item.f, n) {
                    on(Ok(rest), false);
                }
            }
            Verdict::Wait => return Some(item),
            Verdict::Drop => {}
        }
        None
    }
}

/// Who a road leads to and whether it carries.
#[derive(Debug, Clone)]
struct About {
    source: SocketAddr,
    local: Option<Ipv4Addr>,
    interface: String,
    up: bool,
}

/// Two roads made one, where their media comes in.
pub(super) struct Merge {
    pictures: Mutex<Side>,
    sound: Mutex<Side>,
    about: Mutex<[Option<About>; 2]>,
    /// The roads that carry now.
    up: AtomicUsize,
    /// One road alone is as it should be (two only where they are to be had).
    one_will_do: bool,
}

impl Merge {
    /// With the session's own road, number 0, to the source at `source`.
    pub(super) fn new(source: SocketAddr, one_will_do: bool) -> Self {
        Merge {
            pictures: Mutex::new(Side::new(PICTURES_KEPT)),
            sound: Mutex::new(Side::new(SOUND_KEPT)),
            about: Mutex::new([
                Some(About {
                    source,
                    local: None,
                    interface: String::new(),
                    up: true,
                }),
                None,
            ]),
            up: AtomicUsize::new(1),
            one_will_do,
        }
    }

    /// `road` starts, over `way` to the source at `source`.
    fn came(&self, road: usize, source: SocketAddr, way: &Way) {
        self.pictures.lock_ok().came(road);
        self.sound.lock_ok().came(road);
        self.about.lock_ok()[road] = Some(About {
            source,
            local: Some(way.from),
            interface: way.interface.clone(),
            up: false,
        });
        self.set_up(road, true);
    }

    /// `road` is gone.
    fn left(&self, road: usize) {
        self.pictures.lock_ok().left(road);
        self.sound.lock_ok().left(road);
        self.set_up(road, false);
    }

    /// Whether `road` carries.
    fn set_up(&self, road: usize, up: bool) {
        let mut about = self.about.lock_ok();
        if let Some(a) = &mut about[road] {
            a.up = up;
        }
        let n = about.iter().flatten().filter(|a| a.up).count();
        self.up.store(n, Ordering::Relaxed);
    }

    fn up(&self) -> usize {
        self.up.load(Ordering::Relaxed)
    }

    /// Hands `on` what came over `road` at `now`, if it is the first copy; with `true` when
    /// it builds on a picture that never came; and what waited for it. `on` is called with
    /// the lane held, so that what one road hands on never overtakes the other's.
    pub(super) fn pass(
        &self,
        road: usize,
        kind: MediaKind,
        f: Result<Frame, FrameError>,
        now: Instant,
        on: On,
    ) {
        let side = match kind {
            MediaKind::Audio => &self.sound,
            _ => &self.pictures,
        };
        let f = match f {
            Ok(f) => f,
            // The other road has it.
            Err(_) if self.up() > 1 => {
                side.lock_ok().lane.roads[road].counts.lost += 1;
                return;
            }
            Err(e) => return on(Err(e), false),
        };
        match Stamp::of(kind, &f) {
            Some((stamp, leans)) => {
                let item = Item { f, stamp, leans };
                side.lock_ok().pass(road, item, now, on);
            }
            None => on(Ok(f), false),
        }
    }

    /// Both roads' figures; none while one is as it should be.
    pub(super) fn stats(&self) -> Vec<RoadStats> {
        let about = self.about.lock_ok().clone();
        if self.one_will_do && about.iter().flatten().count() < 2 {
            return Vec::new();
        }
        about
            .into_iter()
            .enumerate()
            .filter_map(|(road, a)| {
                let a = a?;
                Some(RoadStats {
                    source: a.source,
                    local: a.local,
                    interface: a.interface,
                    up: a.up,
                    pictures: self.pictures.lock_ok().lane.counts(road),
                    sound: self.sound.lock_ok().lane.counts(road),
                })
            })
            .collect()
    }
}

/// The block of sound `f` without its first `n` samples: a road over Wi-Fi brings several
/// blocks joined into one, of which the other road may have brought the first ones.
fn after(f: &Frame, n: usize) -> Option<Frame> {
    let mut h = AudioHeader::parse(&f.ext).ok()?;
    let float = h.fourcc == crate::media::FOURCC_IDF3;
    let mut channels = if float {
        crate::media::idf3_decode(&h, &f.payload)
    } else {
        crate::media::fowt_decode(&h, &f.payload)
    }
    .ok()?;
    if n >= h.samples as usize || channels.iter().any(|c| c.len() <= n) {
        return None;
    }
    for c in &mut channels {
        c.drain(..n);
    }
    // (In 100 ns, as the stamps are.)
    let later = (n as i64).saturating_mul(10_000_000) / i64::from(h.sample_rate.max(1));
    if h.timecode != crate::frame::TIMECODE_SYNTHESIZE {
        h.timecode = h.timecode.saturating_add(later);
    }
    h.timestamp = h.timestamp.saturating_add(later);
    h.samples -= n as u32;
    h.account = h.account.map(|a| a.skip(n));
    Some(Frame {
        kind: f.kind,
        scrambled: f.scrambled,
        version: f.version,
        ext: h.encode(),
        payload: if float {
            crate::media::idf3_encode(&channels)
        } else {
            crate::media::fowt_encode(&channels)
        },
    })
}

/// Where a link's reader finds out that its link is one of two roads: empty, and one look at
/// it for each message, as long as it is the only one.
#[derive(Clone, Default)]
pub(crate) struct RoadTap(Arc<OnceLock<(Arc<Merge>, usize)>>);

impl RoadTap {
    /// The link is `merge`'s `road` from now on.
    pub(super) fn join(&self, merge: Arc<Merge>, road: usize) {
        let _ = self.0.set((merge, road));
    }

    pub(super) fn get(&self) -> Option<(&Merge, usize)> {
        self.0.get().map(|(m, road)| (&**m, *road))
    }
}

/// The source's metadata on two roads: that of the road the session talks on is handed on as
/// it comes; the other's waits for its copy there, and is handed on when that road has gone
/// without having brought it.
#[derive(Default)]
pub(super) struct Texts {
    /// Handed on, the second road's copy not in yet; and the second road's, not handed on.
    told: VecDeque<(Instant, String)>,
    waiting: VecDeque<(Instant, u16, String)>,
}

impl Texts {
    fn forget_old(&mut self, now: Instant) {
        let old = |t: &Instant| now.saturating_duration_since(*t) >= TEXT_KEPT;
        while self.told.front().is_some_and(|(t, _)| old(t)) || self.told.len() > TEXTS_KEPT {
            self.told.pop_front();
        }
        while self.waiting.front().is_some_and(|(t, ..)| old(t)) || self.waiting.len() > TEXTS_KEPT
        {
            self.waiting.pop_front();
        }
    }

    /// `xml` was handed on.
    pub(super) fn told(&mut self, xml: &str, now: Instant) {
        self.forget_old(now);
        match self.waiting.iter().position(|(_, _, x)| x == xml) {
            Some(i) => {
                self.waiting.remove(i);
            }
            None => self.told.push_back((now, xml.to_owned())),
        }
    }

    /// `xml`, of `kind`, came over the second road.
    pub(super) fn second(&mut self, kind: u16, xml: &str, now: Instant) {
        self.forget_old(now);
        match self.told.iter().position(|(_, x)| x == xml) {
            Some(i) => {
                self.told.remove(i);
            }
            None => self.waiting.push_back((now, kind, xml.to_owned())),
        }
    }

    /// The first road is gone: what only the second brought, in order.
    pub(super) fn left_over(&mut self, now: Instant) -> Vec<(u16, String)> {
        self.forget_old(now);
        self.told.clear();
        self.waiting.drain(..).map(|(_, k, x)| (k, x)).collect()
    }
}

/// A second road just connected.
pub(super) struct NewRoad {
    pub(super) addr: SocketAddr,
    pub(super) way: Way,
    pub(super) link: crate::link::LinkClient,
}

/// The road beside the one the session talks on.
pub(super) struct Second {
    link: crate::link::LinkClient,
    /// Its control connection, among [`Worker::conns`].
    conn: u32,
    addr: SocketAddr,
    way: Option<Way>,
    quiet: Quiet,
    since: Instant,
    /// Its far end is the program the session is with, and was asked for its streams.
    known: bool,
    /// The colours last said over it.
    color: Option<control::Element>,
}

/// A session's roads.
pub(super) struct Roads {
    /// Says which sessions are this receiver's (`x_idn_road`), and which session a road
    /// connected in the background was for.
    pub(super) id: u64,
    /// Where else the source can be reached.
    offer: Option<Offer>,
    merge: Option<Arc<Merge>>,
    /// The number of the road the session talks on (the other's is `1 - main`), and the way
    /// it takes, if it was chosen here.
    main: usize,
    way: Option<Way>,
    pub(super) second: Option<Second>,
    /// A second road is being connected; the next try.
    trying: bool,
    next: Instant,
    /// What the application was last told ([`InputEvent::Networks`]).
    said: Option<u8>,
    texts: Texts,
}

impl Roads {
    pub(super) fn new() -> Self {
        Roads {
            id: u64::from_le_bytes(crate::random::secure_random::<8>()),
            offer: None,
            merge: None,
            main: 0,
            way: None,
            second: None,
            trying: false,
            next: Instant::now(),
            said: None,
            texts: Texts::default(),
        }
    }

    /// Whether `conn` is the second road's control connection.
    pub(super) fn is_second(&self, conn: u32) -> bool {
        self.second.as_ref().is_some_and(|s| s.conn == conn)
    }

    /// The second road can stand in for the first now: its far end is known, and it is
    /// heard.
    fn second_lives(&self) -> bool {
        self.second
            .as_ref()
            .is_some_and(|s| s.known && !s.quiet.silent() && s.link.close_reason().is_none())
    }

    /// The session's media comes over two roads (a picture late on one may have come over
    /// the other).
    pub(super) fn two(&self) -> bool {
        self.second.as_ref().is_some_and(|s| s.known)
    }

    /// What its session leaves behind as it ends: the second road's connection, its reader's
    /// media belonging to no session from now on.
    pub(super) fn end(&mut self) -> Option<u32> {
        let s = self.second.take()?;
        s.link.ended.store(true, Ordering::Release);
        Some(s.conn)
    }
}

impl Worker {
    /// `x_idn_roads`: the source sends over two networks, and says where it can be reached.
    pub(super) fn on_roads_offer(&mut self, e: &control::Element) {
        if !self.cfg.two_networks || self.session.link.is_none() {
            return;
        }
        let Some(offer) = Offer::parse(e) else {
            return;
        };
        let roads = &mut self.session.roads;
        if roads.offer.as_ref() != Some(&offer) {
            roads.offer = Some(offer);
            roads.next = Instant::now();
        }
    }

    /// The second road looked after, and connected where it is missing.
    pub(super) fn mind_the_roads(&mut self, now: Instant) {
        // (One network: nothing more than this look.)
        if self.session.roads.offer.is_none() {
            return;
        }
        if self.two_wanted() {
            self.mind_the_second(now);
            self.try_second(now);
        } else {
            self.drop_second("not used now", RETRY);
        }
    }

    /// Whether this session's media can come over two roads: on a link, not on multicast or
    /// through this machine's rings, and every picture of it (one in N is counted by each of
    /// the sender's sessions for itself: the two would be different pictures).
    fn two_wanted(&self) -> bool {
        let s = &self.session;
        s.link.is_some()
            && s.multicast.is_none()
            && s.machine.is_none()
            && s.peer_instance.is_some()
            && self.cfg.picture_every.is_none()
            && self.routing != Some(self.active)
    }

    /// Connects the second road in the background, when there is none.
    fn try_second(&mut self, now: Instant) {
        let roads = &mut self.session.roads;
        if roads.second.is_some() || roads.trying || now < roads.next || self.session.bye.is_some()
        {
            return;
        }
        let (Some(offer), Some(SocketAddr::V4(at)), Some(link), Some(lc)) = (
            roads.offer.clone(),
            self.finding.last_addr,
            &self.session.link,
            self.linking.cfg.clone(),
        ) else {
            return;
        };
        roads.trying = true;
        roads.next = now + RETRY;
        // The first road's media noted from now on, before the second's comes: its first
        // copies are found again.
        let main = roads.main;
        let merge = roads.merge.get_or_insert_with(|| {
            let merge = Arc::new(Merge::new(SocketAddr::V4(at), offer.auto));
            link.tap.join(merge.clone(), main);
            *self.queue.roads.lock_ok() = Some(merge.clone());
            merge
        });
        let (id, merge, road) = (roads.id, merge.clone(), 1 - main);
        let from = roads.way.as_ref().map(|w| w.from);
        let (tx, secure) = (self.tx.clone(), self.cfg.secure.clone());
        let (sink, ended, tap) = self.link_sink();
        tap.join(merge, road);
        let connecting = move || -> io::Result<NewRoad> {
            let none = || io::Error::new(io::ErrorKind::NotFound, "no second network to it");
            let from = from
                .or_else(|| idn_common::net::local_v4_towards(*at.ip()))
                .ok_or_else(none)?;
            let links = crate::roads::links_to_go_by();
            let way = offer
                .way(*at.ip(), from, &links, idn_common::net::local_v4_towards)
                .ok_or_else(none)?;
            let addr = SocketAddr::from((way.to, at.port()));
            let mut link = crate::link::connect_from(
                way.from,
                addr,
                &lc,
                secure.as_ref(),
                Limits::default(),
                sink,
                CONNECT,
            )?;
            (link.ended, link.tap) = (ended, tap);
            Ok(NewRoad { addr, way, link })
        };
        let spawned = std::thread::Builder::new()
            .name("idn-second-road".into())
            .spawn(move || {
                let _ = tx.send(Incoming::Road(id, Box::new(connecting())));
            });
        if spawned.is_err() {
            self.session.roads.trying = false;
        }
    }

    /// A second road was connected for the session whose roads are number `id`, or wasn't.
    pub(super) fn on_road(&mut self, id: u64, r: io::Result<NewRoad>) {
        if id != self.session.roads.id {
            return; // (Another session by now: the link closes when dropped.)
        }
        self.session.roads.trying = false;
        let auto = self.session.roads.offer.as_ref().is_some_and(|o| o.auto);
        let started = match r {
            Ok(n) if self.two_wanted() && self.session.roads.second.is_none() => {
                self.start_second(n)
            }
            Ok(_) => return,
            Err(e) => Err(e),
        };
        if let Err(e) = started {
            let wait = match e.kind() {
                io::ErrorKind::NotFound if auto => RETRY_NONE,
                io::ErrorKind::PermissionDenied => RETRY_REFUSED,
                _ => RETRY,
            };
            self.session.roads.next = Instant::now() + wait;
            self.say_networks(1, format!("running on one network: {e}"));
        }
    }

    /// The receiver's side of the start on a second road: who this is; its streams are asked
    /// for once the far end has said that it is the session's source
    /// ([`second_said`](Self::second_said)).
    fn start_second(&mut self, n: NewRoad) -> io::Result<()> {
        let refused = |why: &str| {
            n.link.close(crate::link::code::DONE, why);
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                why.to_owned(),
            ))
        };
        let same = self.session.link.as_ref().is_some_and(|l| {
            l.peer_fingerprint == n.link.peer_fingerprint && l.mode.name() == n.link.mode.name()
        });
        if !same {
            return refused("another machine is at the source's second address");
        }
        let mut sock = n.link.control.try_clone()?;
        super::connect::prepare_control(&sock)?;
        self.link_policy(&n.link, &sock)?;
        for xml in [self.version_said(), control::ndi_identify(&self.full_name)] {
            send_text(&mut sock, kind::CONTROL, &xml)?;
        }
        let conn = self.read_control(&sock, Vec::new())?;
        self.conns.insert(conn, sock);
        let now = Instant::now();
        self.session.roads.second = Some(Second {
            link: n.link,
            conn,
            addr: n.addr,
            way: Some(n.way),
            quiet: Quiet::new(now, Patience::set()),
            since: now,
            known: false,
            color: None,
        });
        Ok(())
    }

    /// A control message of the second road. Only what concerns the road itself is acted on:
    /// all else comes over the first too.
    pub(super) fn on_second_text(&mut self, f: &Frame) {
        let Ok(xml) = f.text_payload() else {
            return;
        };
        let e = parse_element(xml);
        let name = e.as_ref().map_or("", |e| e.name.as_str());
        match (name, &e) {
            ("ndi_version", Some(e)) => self.second_said(e),
            ("x_idn_ping", Some(e)) => {
                let pong = crate::ext::pong_for(e);
                self.send_second(kind::CONTROL, &pong);
            }
            ("x_idn_bye", Some(e)) => {
                let bye = crate::ext::parse_bye(e);
                self.session.bye.get_or_insert(bye);
            }
            ("x_idn_refused", Some(e)) => {
                let why = e.attr("reason").unwrap_or("no reason given");
                self.drop_second(&format!("refused by the source: {why}"), RETRY_REFUSED);
            }
            ("x_idn_color", Some(e)) => {
                if let Some(s) = &mut self.session.roads.second {
                    s.color = Some(e.clone());
                }
            }
            ("ndi_identify" | "ndi_capabilities" | "ndi_routing" | "ndi_multicast_v2", _) => {}
            (n, _) if n.starts_with("x_idn_") => {}
            _ => self.session.roads.texts.second(f.kind, xml, Instant::now()),
        }
    }

    /// The second road's far end says who it is: the program the session is with is asked for
    /// the same streams as on the first road; another one is left.
    fn second_said(&mut self, e: &control::Element) {
        let with = self.session.peer_instance.as_deref();
        if with.is_none() || e.attr("x_idn_instance") != with {
            let why = "another program is at the source's second address";
            return self.drop_second(why, RETRY_REFUSED);
        }
        let roads = &mut self.session.roads;
        let road = 1 - roads.main;
        let (Some(s), Some(merge)) = (&mut roads.second, &roads.merge) else {
            return;
        };
        let addr = s.addr;
        s.known = true;
        if let Some(way) = &s.way {
            merge.came(road, addr, way);
        }
        let streams = self.streams_asked(addr, true, true);
        for xml in [
            control::ndi_video(self.video.quality),
            streams,
            control::ndi_tally(self.tally.0, self.tally.1),
        ] {
            self.send_second(kind::CONTROL, &xml);
        }
        let over = self.road_name(road);
        self.say_networks(2, format!("running on two networks: {over} too"));
    }

    /// The second road's silence, as the first's is minded.
    fn mind_the_second(&mut self, now: Instant) {
        let road = 1 - self.session.roads.main;
        let Some(s) = &mut self.session.roads.second else {
            return;
        };
        if !s.known && now.saturating_duration_since(s.since) >= GREETING {
            return self.drop_second("nothing said there", RETRY);
        }
        let Second { link, quiet, .. } = s;
        let turn = quiet.turn(now, false, || (link.heard(), link.round_trip()));
        match turn {
            Turn::Wait | Turn::Restarted => {}
            Turn::Say => {
                let xml = control::ndi_tally(self.tally.0, self.tally.1);
                self.send_second(kind::CONTROL, &xml);
            }
            Turn::Heard => self.road_carries(road, true),
            Turn::Ask => self.road_carries(road, false),
            Turn::Gone => self.drop_second("no answer over it", RETRY),
        }
    }

    /// `road` carries (again), or fell silent.
    fn road_carries(&mut self, road: usize, up: bool) {
        let Some(merge) = self.session.roads.merge.clone() else {
            return;
        };
        if !self.session.roads.two() {
            return; // (Not under way yet.)
        }
        merge.set_up(road, up);
        let over = self.road_name(road);
        if up && merge.up() == 2 {
            self.say_networks(2, format!("running on two networks: {over} is back"));
        } else if !up {
            self.say_networks(1, format!("running on one network: {over} is silent"));
        }
    }

    /// The second road's control connection ended.
    pub(super) fn second_closed(&mut self) {
        let why = self
            .session
            .roads
            .second
            .as_ref()
            .and_then(|s| s.link.close_reason())
            .unwrap_or_else(|| "closed by the source".into());
        self.drop_second(&why, RETRY);
    }

    /// Lets go of the second road (`why`), to be tried again after `wait`.
    fn drop_second(&mut self, why: &str, wait: Duration) {
        let road = 1 - self.session.roads.main;
        let Some(conn) = self.session.roads.end() else {
            return;
        };
        if let Some(c) = self.conns.remove(&conn) {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
        let roads = &mut self.session.roads;
        roads.next = Instant::now() + wait;
        if let Some(merge) = &roads.merge {
            merge.left(road);
        }
        // (A source that has said goodbye goes from both.)
        if self.session.bye.is_none() {
            let over = self.road_name(road);
            self.say_networks(1, format!("running on one network: {over}: {why}"));
        }
    }

    /// The road the session talks on is silent or closed (`why`) and the other carries: that
    /// one takes its place. The session goes on as it is, its media too. `keep`: the first
    /// one stays as the second, in case it is heard again.
    pub(super) fn take_over(&mut self, why: &str, keep: bool) -> bool {
        if !self.session.roads.second_lives() || self.session.bye.is_some() {
            return false;
        }
        let roads = &mut self.session.roads;
        let Some(s) = roads.second.take() else {
            return false;
        };
        let road = roads.main;
        roads.main = 1 - road;
        let way = std::mem::replace(&mut roads.way, s.way);
        self.session.link_late_seen = s.link.late_frames();
        let quiet = std::mem::replace(&mut self.session.quiet, s.quiet);
        let link = self.session.link.replace(s.link);
        let conn = std::mem::replace(&mut self.active, s.conn);
        let addr = self.finding.last_addr.replace(s.addr);
        let epoch = self.intake.media_epoch.load(Ordering::Relaxed);
        *self.intake.sender_ip.lock_ok() = Some((s.addr.ip(), epoch));
        // Said over the other road and not over this one.
        if let Some(e) = &s.color
            && self.session.ext.has("color")
        {
            self.session
                .color
                .get_or_insert_with(Default::default)
                .apply_x_idn_color(e);
        }
        let now = Instant::now();
        for (kind, xml) in self.session.roads.texts.left_over(now) {
            self.emit(InputEvent::Metadata { kind, xml });
        }
        self.report.next_ping = now; // (Its round trip.)
        if let (Some(link), Some(addr)) = (link, addr) {
            self.session.roads.second = Some(Second {
                link,
                conn,
                addr,
                way,
                quiet,
                since: now,
                known: true,
                color: None,
            });
        }
        if let Some(merge) = &self.session.roads.merge {
            merge.set_up(road, false);
        }
        if keep {
            let over = self.road_name(road);
            self.say_networks(1, format!("running on one network: {over}: {why}"));
        } else {
            self.drop_second(why, RETRY);
        }
        true
    }

    /// A message for the source on both roads: what each of its sessions with this input must
    /// know.
    pub(super) fn send_both(&mut self, k: u16, xml: &str) {
        self.send_active(k, xml);
        self.send_second(k, xml);
    }

    /// A message on the second road, once there is one to the source.
    pub(super) fn send_second(&mut self, k: u16, xml: &str) {
        if let Some(s) = &self.session.roads.second
            && s.known
            && let Some(c) = self.conns.get_mut(&s.conn)
        {
            let _ = send_text(c, k, xml);
        }
    }

    /// The source's metadata `xml` was handed on: its copy over the second road isn't to be.
    pub(super) fn text_told(&mut self, xml: &str) {
        let roads = &mut self.session.roads;
        if roads.second.is_some() {
            roads.texts.told(xml, Instant::now());
        }
    }

    /// How `road` is called: its interface and the source's address there.
    fn road_name(&self, road: usize) -> String {
        let about = self
            .session
            .roads
            .merge
            .as_ref()
            .and_then(|m| m.about.lock_ok()[road].clone());
        match about {
            Some(a) if a.interface.is_empty() => format!("the network to {}", a.source.ip()),
            Some(a) => format!("{} to {}", a.interface, a.source.ip()),
            None => "the second network".into(),
        }
    }

    /// Tells the application on how many networks it runs, when that changed. (Where one will
    /// do, not before there were two.)
    fn say_networks(&mut self, up: u8, text: String) {
        let roads = &self.session.roads;
        let one_will_do = roads.offer.as_ref().is_some_and(|o| o.auto);
        if up < 2 && one_will_do && roads.said.is_none() {
            return;
        }
        if self.session.roads.said.replace(up) != Some(up) {
            self.emit(InputEvent::Networks { up, text });
        }
    }
}

#[cfg(test)]
mod tests;
