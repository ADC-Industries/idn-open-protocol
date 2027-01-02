//! The threads an output's sound is sent by: the first, and further ones while that has too much
//! to do (`idn-sound-out-2` and on). Each has its share of the receivers. How many there are
//! follows from what was measured: the part of the time its blocks play that a thread is busy.
//!
//! The first thread takes every block, does what is done once for all receivers (the multicast
//! stream, this machine's ring), hands the block to the others and sends it to its own share. It
//! waits for none of them: each has a queue of its own, bounded as the output's is, and what one
//! has to leave out only its receivers miss.
//!
//! The blocks are numbered, and a receiver knows its thread and the last one it had. As it changes
//! threads, what the old one still has for it goes into the receiver's own queue, and the new one
//! goes on from there: so it gets no block twice, and misses none, by that.

use super::*;

/// More threads, once one of them is busy for more than this part of its blocks' time.
const FULL: f64 = 0.5;

/// As many, then, that each is busy for about this part.
const AIM: f64 = 0.4;

/// One fewer, once the others would be busy for no more than this part with all of it...
const SPARE: f64 = 0.3;

/// ...at so many looks in a row. (Well below [`FULL`], and a while: receivers don't go back and
/// forth.)
const CALM: u32 = 10;

/// While the number stays, receivers change threads only where the fullest and the emptiest are
/// further apart than this part.
const UNEVEN: f64 = 0.15;

/// What the first thread does besides its receivers is worth giving those to another from this
/// part on.
const OWN: f64 = 0.05;

/// How much sound goes by between two looks at that.
const LOOK: Duration = Duration::from_secs(1);

/// And while the blocks wait ([`BEHIND`]): before any is left out.
const LOOK_SOON: Duration = Duration::from_millis(100);

/// So much sound waiting for a thread is no unevenness of its source any more.
const BEHIND: Duration = Duration::from_millis(20);

/// The most threads for one output's sound by default, on a machine of any size.
const THREADS: usize = 8;

/// The most threads that may be set (`IDN_SOUND_THREADS`).
const THREADS_SET: usize = 32;

/// The most threads one output's sound is sent by: `IDN_SOUND_THREADS` (1-32), else half the
/// machine's cores ([`THREADS`] at most): they run before everything else. Read once per process.
pub(super) fn sound_threads() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        sound_threads_from(
            idn_common::switches::value("IDN_SOUND_THREADS").as_deref(),
            cores,
        )
    })
}

/// [`sound_threads`] from the setting's text, if any, on a machine with `cores`.
pub(super) fn sound_threads_from(said: Option<&str>, cores: usize) -> usize {
    said.and_then(|v| v.trim().parse::<usize>().ok())
        .map_or((cores / 2).clamp(1, THREADS), |n| n.clamp(1, THREADS_SET))
}

/// What a receiver costs, the thread it is with, and it.
type Costed = (f64, (usize, Arc<SoundSide>));

/// Receivers, as a thread goes over them.
pub(super) type Sides = Arc<Vec<Arc<SoundSide>>>;

/// A block for a further thread.
#[derive(Clone)]
struct Job {
    n: u64,
    f: Arc<MediaFrame>,
    ring: Option<(u64, u64)>,
    in_group: bool,
    /// When the first thread took the block.
    taken: Instant,
    /// Whether it was late with one of the threads.
    late: Arc<AtomicBool>,
}

impl Job {
    fn block(&self) -> Block<'_> {
        Block {
            n: self.n,
            f: &self.f,
            ring: self.ring,
            in_group: self.in_group,
        }
    }
}

/// A further thread's work.
struct Lane {
    /// Which of the threads it is; the first is 0.
    me: usize,
    work: BoostMutex<Work>,
    cache: Arc<EncodeCache>,
    turns: Arc<Turns>,
}

#[derive(Default)]
struct Work {
    jobs: Handed<Job>,
    /// What didn't go out at all, or not on the multicast stream, before the oldest of them.
    missed: Missed,
    /// The one it is at, and what its receivers missed before that.
    at: Option<(Job, Missed)>,
    /// Its receivers.
    sides: Sides,
    /// Something may be due for one of them: a turn, also without a block.
    look: bool,
    /// How many it left out since the first thread last asked.
    left_out: u64,
    /// How long it was busy since the last look, and how long the blocks of that play.
    busy: Duration,
    played: Duration,
    stop: bool,
}

impl Lane {
    fn run(&self) {
        let mut pause = Pause::new();
        let (mut due, mut look) = (None, false);
        loop {
            pause.turn();
            let now = Instant::now();
            let (at, sides) = {
                let mut w = self.work.lock_ok();
                if w.stop {
                    return;
                }
                look |= std::mem::take(&mut w.look);
                let (job, here, _) = w.jobs.take(now);
                if let Some(job) = job {
                    let missed = std::mem::take(&mut w.missed);
                    w.at = Some((job, Missed { here, ..missed }));
                    w.left_out += here;
                }
                (w.at.clone(), w.sides.clone())
            };
            if let Some((job, missed)) = at {
                let len = sound_len(&job.f);
                let (block, until) = (Some(job.block()), now + len / 2);
                due = serve_all(self.me, &sides, now, block, missed, &self.cache, until);
                self.turns.note(job.taken.elapsed(), len, &job.late);
                let mut w = self.work.lock_ok();
                w.at = None;
                w.busy += now.elapsed();
                w.played += len;
                look = false;
            } else if look {
                let (none, until) = (Missed::default(), now + SPELL);
                due = serve_all(self.me, &sides, now, None, none, &self.cache, until);
                look = false;
            } else {
                // (Receivers that leave meanwhile aren't held on to.)
                drop(sides);
                rest(due);
                look = true;
            }
        }
    }
}

/// A further thread. Dropped, it ends, after the block it is at.
struct Helper {
    lane: Arc<Lane>,
    worker: Option<JoinHandle<()>>,
}

impl Helper {
    /// Starts the output's thread `me`.
    fn start(me: usize, cache: &Arc<EncodeCache>, turns: &Arc<Turns>) -> io::Result<Helper> {
        let lane = Arc::new(Lane {
            me,
            work: Default::default(),
            cache: cache.clone(),
            turns: turns.clone(),
        });
        lane.work.lock_ok().jobs.blocks.q.reserve(ROOM);
        let own = lane.clone();
        let name = format!("idn-sound-out-{}", me + 1);
        let worker = spawn_sound_thread(&name, Ask::AtOnce, move || own.run())?;
        Ok(Helper {
            lane,
            worker: Some(worker),
        })
    }

    fn wake(&self) {
        if let Some(w) = &self.worker {
            w.thread().unpark();
        }
    }

    /// Hands it a block, before which its receivers missed `missed`. Gives how much waits for
    /// it, and how many it left out since this was last asked.
    fn hand(&self, job: Job, missed: Missed) -> (Duration, u64) {
        let said = {
            let mut w = self.lane.work.lock_ok();
            w.missed.all += missed.all;
            w.missed.group += missed.group;
            w.jobs.put(sound_len(&job.f), job);
            (w.jobs.blocks.held, std::mem::take(&mut w.left_out))
        };
        self.wake();
        said
    }

    /// Its receivers are `sides` from now on.
    fn has(&self, sides: &Sides) {
        // (What goes by this goes once the lock is open again.)
        let _old = std::mem::replace(&mut self.lane.work.lock_ok().sides, sides.clone());
    }

    /// It looks what is due, also without a block.
    fn look(&self) {
        self.lane.work.lock_ok().look = true;
        self.wake();
    }

    /// `side` is thread `to`'s from now on, `last` being the newest block handed out.
    fn give_up(&self, side: &SoundSide, to: usize, last: u64) {
        // (Held all the while: nothing goes from the queue unseen.)
        let w = self.lane.work.lock_ok();
        let at = w.at.iter().map(|(job, missed)| (job, *missed));
        let jobs = (w.jobs.blocks.q.iter()).map(|(_, job)| (job, Missed::default()));
        let still = Missed {
            here: w.jobs.lost,
            ..w.missed
        };
        let cache = &self.lane.cache;
        guarded(side, || {
            side.move_to(to, last, at.chain(jobs), still, cache)
        });
    }

    /// How long it was busy since this was last asked, and how long the blocks of that play.
    fn took(&self) -> (Duration, Duration) {
        let mut w = self.lane.work.lock_ok();
        (std::mem::take(&mut w.busy), std::mem::take(&mut w.played))
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.lane.work.lock_ok().stop = true;
        self.wake();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl SoundSide {
    /// Thread `to` sends to it from now on, from the block after `last`. What the one before had
    /// left for it (`jobs`, and `missed` besides) is put into its own queue.
    fn move_to<'a>(
        &self,
        to: usize,
        last: u64,
        jobs: impl Iterator<Item = (&'a Job, Missed)>,
        missed: Missed,
        cache: &EncodeCache,
    ) {
        let mut g = self.s.lock_ok();
        let s = &mut *g;
        let now = Instant::now();
        for (job, before) in jobs {
            if !s.ended && job.n > s.last {
                self.take_in(s, now, Some(job.block()), before, cache);
            }
        }
        if !s.ended && s.heard && s.wants.audio {
            self.missed(s, missed);
        }
        (s.thread, s.last) = (to, last);
    }
}

/// How the receivers are shared out among the threads, as the first thread keeps it.
pub(super) struct Crew {
    /// The threads started so far besides the first. (One with no share any more sleeps.)
    others: Vec<Helper>,
    /// Each thread's receivers, the first's first. None: nobody was taken in yet.
    pub(super) shares: Vec<Sides>,
    /// The most threads there may be.
    most: usize,
    turns: Arc<Turns>,
    /// The number of the last block, and whether that was late with a thread.
    n: u64,
    late: Arc<AtomicBool>,
    /// The most that waits for one of the others.
    waits: Duration,
    /// How many blocks they left out since this was last asked.
    left_out: u64,
    /// Of the first thread since the last look: how long its blocks play, how long it was busy.
    played: Duration,
    busy: Duration,
    /// Looks in a row at which one thread fewer would have done.
    calm: u32,
}

impl Crew {
    /// The first thread alone; `most` threads at most.
    pub(super) fn new(most: usize, turns: Arc<Turns>) -> Crew {
        Crew {
            others: Vec::new(),
            shares: Vec::new(),
            most,
            turns,
            n: 0,
            late: Arc::default(),
            waits: Duration::ZERO,
            left_out: 0,
            played: Duration::ZERO,
            busy: Duration::ZERO,
            calm: 0,
        }
    }

    /// How many threads send.
    pub(super) fn threads(&self) -> usize {
        self.shares.len().max(1)
    }

    /// The first thread's own receivers, once anybody was taken in.
    pub(super) fn own(&self) -> Option<&Sides> {
        self.shares.first()
    }

    /// Whether the last block was late with a thread.
    pub(super) fn late(&self) -> &AtomicBool {
        &self.late
    }

    /// How many blocks the other threads left out since this was last asked.
    pub(super) fn left_out(&mut self) -> u64 {
        std::mem::take(&mut self.left_out)
    }

    /// The receivers are `all` now: those that stay keep their thread, a new one goes to the
    /// thread with the fewest, from the next block on.
    pub(super) fn take_in(&mut self, all: &Sides) {
        if self.shares.len() <= 1 {
            self.shares = vec![all.clone()];
            return;
        }
        let has = |v: &[Arc<SoundSide>], s: &Arc<SoundSide>| v.iter().any(|x| Arc::ptr_eq(x, s));
        let mut shares: Vec<Vec<Arc<SoundSide>>> = (self.shares.iter())
            .map(|v| v.iter().filter(|s| has(all, s)).cloned().collect())
            .collect();
        for s in all.iter() {
            if !shares.iter().any(|v| has(v, s))
                && let Some((i, fewest)) = (shares.iter_mut().enumerate()).min_by_key(|x| x.1.len())
            {
                let mut new = s.s.lock_ok();
                (new.thread, new.last) = (i, self.n);
                fewest.push(s.clone());
            }
        }
        self.share(shares);
    }

    /// The shares are `next` from now on.
    fn share(&mut self, next: Vec<Vec<Arc<SoundSide>>>) {
        self.shares = next.into_iter().map(Arc::new).collect();
        let none = Sides::default();
        for (i, h) in self.others.iter().enumerate() {
            h.has(self.shares.get(i + 1).unwrap_or(&none));
        }
    }

    /// The other threads look what is due for their receivers, also without a block.
    pub(super) fn look(&self) {
        for h in self.others.iter().take(self.threads() - 1) {
            h.look();
        }
    }

    /// The next block's number.
    pub(super) fn number(&mut self) -> u64 {
        self.n += 1;
        match Arc::get_mut(&mut self.late) {
            Some(late) => *late.get_mut() = false,
            None => self.late = Arc::default(),
        }
        self.n
    }

    /// Hands `b` to the other threads, for their shares. (`missed` before it; it was `taken`
    /// then.)
    pub(super) fn hand_out(&mut self, b: Block, missed: Missed, taken: Instant) {
        self.waits = Duration::ZERO;
        for (h, sides) in self.others.iter().zip(self.shares.iter().skip(1)) {
            if sides.is_empty() {
                continue;
            }
            let job = Job {
                n: b.n,
                f: b.f.clone(),
                ring: b.ring,
                in_group: b.in_group,
                taken,
                late: self.late.clone(),
            };
            let (waits, left_out) = h.hand(job, missed);
            self.waits = self.waits.max(waits);
            self.left_out += left_out;
        }
    }

    /// The first thread was busy for `busy` with a block that plays for `len`, and `behind` still
    /// waits for it. Now and then: whether there are as many threads as it takes. Gives whether
    /// receivers changed threads.
    pub(super) fn mind(
        &mut self,
        cache: &Arc<EncodeCache>,
        len: Duration,
        busy: Duration,
        behind: Duration,
    ) -> bool {
        self.played += len;
        self.busy += busy;
        let behind = behind.max(self.waits) >= BEHIND;
        let look = if behind { LOOK_SOON } else { LOOK };
        if self.played < look {
            return false;
        }
        let now = self.threads();
        let busy = std::mem::take(&mut self.busy);
        let mut took = vec![(busy, std::mem::take(&mut self.played))];
        took.extend(self.others.iter().take(now - 1).map(Helper::took));
        let loads: Vec<f64> = took
            .iter()
            .map(|(busy, played)| part(*busy, *played))
            .collect();
        let played: Vec<Duration> = took.iter().map(|(_, played)| *played).collect();
        let costs = costs(&self.shares, &played);
        let own: f64 = costs.first().map_or(0.0, |c| c.iter().sum::<f64>());
        let own = (loads[0] - own).max(0.0);
        let alone: Vec<bool> = (costs.iter().enumerate())
            .map(|(i, c)| alone(c, if i == 0 { own } else { 0.0 }))
            .collect();
        // (No more threads than receivers that take any time, and the first for its own work.)
        let some = costs.iter().flatten().filter(|c| **c > 0.0).count() + usize::from(own > OWN);
        let n = threads(&loads, &alone, self.most.min(some), &mut self.calm);
        if n != now {
            self.share_out(cache, n, &costs, own, 0.0)
        } else if n > 1 && loads.iter().any(|l| *l > FULL) {
            self.share_out(cache, n, &costs, own, UNEVEN)
        } else {
            false
        }
    }

    /// Shares the receivers out among `n` threads by what each costs (`costs`, as the shares are
    /// now; `own`: what the first thread does besides), as few of them moved as that takes;
    /// while the threads are within `least` of each other none is. Whether any was.
    pub(super) fn share_out(
        &mut self,
        cache: &Arc<EncodeCache>,
        mut n: usize,
        costs: &[Vec<f64>],
        own: f64,
        least: f64,
    ) -> bool {
        while self.others.len() + 1 < n {
            match Helper::start(self.others.len() + 1, cache, &self.turns) {
                Ok(h) => self.others.push(h),
                Err(e) => {
                    crate::log::log_later(format!("sound: no further thread to send it: {e}"));
                    self.most = self.others.len() + 1;
                    n = self.most;
                }
            }
        }
        // (Each with the thread it is with.)
        let mut next: Vec<Vec<Costed>> = (self.shares.iter().zip(costs).enumerate())
            .map(|(i, (v, c))| {
                let with = |(c, s): (&f64, &Arc<SoundSide>)| (*c, (i, s.clone()));
                c.iter().zip(v.iter()).map(with).collect()
            })
            .collect();
        let over = next.split_off(n.min(next.len()));
        let fewer = !over.is_empty();
        next.resize_with(n, Vec::new);
        for x in over.into_iter().flatten() {
            let to = by_load(&next, own).pop().unwrap_or(0);
            next[to].push(x);
        }
        if !even_out(&mut next, own, least) && !fewer {
            return false;
        }
        for (to, v) in next.iter().enumerate() {
            for (_, (from, side)) in v.iter().filter(|(_, (from, _))| *from != to) {
                match from.checked_sub(1).and_then(|i| self.others.get(i)) {
                    Some(h) => h.give_up(side, to, self.n),
                    // (The first thread, which is here: it has nothing left for it.)
                    None => {
                        let mut s = side.s.lock_ok();
                        (s.thread, s.last) = (to, self.n);
                    }
                }
            }
        }
        let next = (next.into_iter())
            .map(|v| v.into_iter().map(|(_, (_, s))| s).collect())
            .collect();
        self.share(next);
        self.look();
        true
    }
}

/// `busy` as a part of `of`.
fn part(busy: Duration, of: Duration) -> f64 {
    if of.is_zero() {
        0.0
    } else {
        busy.as_secs_f64() / of.as_secs_f64()
    }
}

/// What each receiver of `shares` cost since this was last asked: the part that sending to it took
/// of the time its own thread's blocks (`played`) play. (A thread that is behind sent fewer than
/// the first.)
pub(super) fn costs(shares: &[Sides], played: &[Duration]) -> Vec<Vec<f64>> {
    let of = |s: &Arc<SoundSide>, played: Duration| {
        let spent = s.spent.swap(0, Ordering::Relaxed);
        part(Duration::from_nanos(spent), played)
    };
    (shares.iter().zip(played))
        .map(|(v, played)| v.iter().map(|s| of(s, *played)).collect())
        .collect()
}

/// Whether a thread has nothing that another could take from it, its receivers costing `costs`:
/// one that takes any time at most, and no work of its `own` besides to speak of.
pub(super) fn alone(costs: &[f64], own: f64) -> bool {
    match costs.iter().filter(|c| **c > 0.0).count() {
        0 => true,
        1 => own <= OWN,
        _ => false,
    }
}

/// How many threads there should be, where each was busy for the part `loads` of its blocks'
/// time; `most` at most. One that has too much to do by one receiver (`alone`) is no reason for
/// more: it stays, and the others are looked at without it. `calm`: the looks so far at which one
/// fewer would have done.
pub(super) fn threads(loads: &[f64], alone: &[bool], most: usize, calm: &mut u32) -> usize {
    let now = loads.len();
    let others: Vec<f64> = (loads.iter().zip(alone))
        .filter(|(load, alone)| !(**load > FULL && **alone))
        .map(|(load, _)| *load)
        .collect();
    let all: f64 = others.iter().sum();
    if others.iter().any(|load| *load > FULL) {
        *calm = 0;
        if now >= most {
            return now;
        }
        return (now - others.len() + (all / AIM).ceil() as usize).clamp(now + 1, most);
    }
    if others.len() > 1 && all <= SPARE * (others.len() - 1) as f64 {
        *calm += 1;
        if *calm >= CALM {
            *calm = 0;
            return now - 1;
        }
    } else {
        *calm = 0;
    }
    now
}

/// The shares by what they have to do, the most first; the first has `own` besides its receivers.
fn by_load<T>(shares: &[Vec<(f64, T)>], own: f64) -> Vec<usize> {
    let mut all: Vec<usize> = (0..shares.len()).collect();
    all.sort_by(|a, b| load(shares, own, *b).total_cmp(&load(shares, own, *a)));
    all
}

/// What share `i` has to do.
fn load<T>(shares: &[Vec<(f64, T)>], own: f64, i: usize) -> f64 {
    let own = if i == 0 { own } else { 0.0 };
    own + shares[i].iter().map(|(c, _)| c).sum::<f64>()
}

/// Moves receivers, one by one, to the share with the least to do, from the one with the most
/// that has one whose move brings the two closer, while they are further apart than `least`.
/// Whether any moved.
pub(super) fn even_out<T>(shares: &mut [Vec<(f64, T)>], own: f64, least: f64) -> bool {
    let mut moved = false;
    for _ in 0..shares.iter().map(Vec::len).sum::<usize>() {
        let order = by_load(shares, own);
        let Some(&to) = order.last() else {
            break;
        };
        let lowest = load(shares, own, to);
        // (Not only the first of them: that may be full by one receiver, and stay so.)
        let next = order.iter().find_map(|&from| {
            let gap = load(shares, own, from) - lowest;
            if gap <= least {
                return None;
            }
            let off = |c: f64| (c - gap / 2.0).abs();
            (shares[from].iter().enumerate())
                .map(|(i, (c, _))| (i, *c))
                .filter(|(_, c)| *c > 0.0 && *c < gap)
                .min_by(|a, b| off(a.1).total_cmp(&off(b.1)))
                .map(|(i, _)| (from, i))
        });
        let Some((from, i)) = next else {
            break;
        };
        let x = shares[from].remove(i);
        shares[to].push(x);
        moved = true;
    }
    moved
}
