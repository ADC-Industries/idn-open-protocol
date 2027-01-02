//! The pictures of one frame. The frame clock picks each input's once ([`Pictures::pick`]),
//! as the frame begins, and all it makes for that frame is made of these: the program, the
//! mixes, the preview, the multiview, the inputs' own recordings, and the place of the sound.
//! (Each read the input's newest when it got there: a picture that came while the frame was
//! made was in one of them and not in another.)
//!
//! Which one that is, the input's store says ([`PictureStore`]): the newest due by the time
//! the frame is due. An input that shows another's pictures has none come to it: a preset
//! input has its camera's picture of the same frame, a delay input what its source showed
//! that much earlier, in whole frames; and a virtual shot none while its camera has none.
//! Their own filters run ahead of the frame ([`filters_ahead`]), as do those that move.
//!
//! What is drawn ahead of a frame, on a thread of its own, takes the pictures that are due by
//! that frame as far as they are there ([`Ahead`]); what is drawn beside the frames, the
//! inputs' newest ([`newest_now`]).

use super::*;
use std::collections::BTreeSet;

/// An input's picture, as picked for a frame.
#[derive(Clone)]
pub(super) struct Picked {
    pub(super) slot: Arc<Slot>,
    /// `None`: it has none.
    pub(super) pic: Option<Arc<Frame>>,
    /// Its picture's number. What is made of the picture and kept with the input (fitted, a
    /// tile) is kept under this number.
    pub(super) seq: u64,
    /// When it was taken, as its source stamps it (100 ns; 0: none with a time yet): what its
    /// sound is placed by.
    pub(super) time: i64,
    /// How long the frame synchroniser held that one, µs.
    pub(super) wait_us: u32,
    /// The times of the pictures it is made of, if it is.
    pub(super) inside: Option<Arc<Inside>>,
}

/// One frame's pictures, by input. Every input's: picking one is a look under its lock and no
/// copy, and the sound is placed by all of them.
pub(super) struct Pictures {
    /// When that frame is due, and the time to the next.
    frame: (Instant, Duration),
    of: BTreeMap<u32, Picked>,
    /// Virtual shots cut out for this frame on the GPU, whole and through their filters
    /// ([`Pictures::whole_shot`]).
    shots: BTreeMap<u32, Arc<Frame>>,
    /// Those of the frames before that nothing else may hold any more ([`Pictures::over`]).
    gone: Gone,
}

/// The pictures of a frame while they are picked.
struct Picking<'a> {
    inputs: &'a BTreeMap<u32, Arc<Slot>>,
    /// When the frame is due, and the time to the next.
    frame: (Instant, Duration),
    /// How much earlier than the frames the delay inputs of each input ask for its pictures.
    asks: BTreeMap<u32, Vec<Duration>>,
    out: Pictures,
}

/// The input whose pictures `slot` shows (a preset input's camera, a delay input's source),
/// and how much later if it is a delay input, for frames `period` apart. (Not a virtual
/// shot's: it has pictures of its own, by [`follow_worker`].)
fn shows(slot: &Slot, period: Duration) -> Option<(u32, Option<Duration>)> {
    match slot.source() {
        Source::Ptz { camera, .. } => Some((*camera, None)),
        Source::Delay { input, by_ms } => Some((*input, Some(delay_of(*by_ms, period)))),
        _ => None,
    }
}

/// A delay input's delay in frames `period` apart: the nearest whole number of them, and one
/// at least. (Pictures are placed halfway between two frames. A delay of a frame and a half
/// asked for them at the very moment one takes the place of the other: some frames showed one
/// twice, others left one out.)
fn delay_of(by_ms: u32, period: Duration) -> Duration {
    whole_frames(Duration::from_millis(by_ms.into()), period).max(period)
}

/// What a picture of input `id` is made of, for one made of it: what that one is made of
/// itself, else the picture by its `time` (0: none).
pub(super) fn made_of(id: u32, time: i64, inside: Option<&Arc<Inside>>) -> Option<Arc<Inside>> {
    let itself = || (time != 0).then(|| Arc::new(Inside::from([(id, time)])));
    inside.cloned().or_else(itself)
}

/// An input shows another that shows another, at most this often (places filled later could
/// make a ring of them).
const SHOWS_MOST: usize = 16;

impl Picking<'_> {
    /// Input `id`'s picture, once what it shows has its own; `depth` inputs show it.
    fn pick(&mut self, id: u32, depth: usize) {
        if self.out.of.contains_key(&id) {
            return;
        }
        let inputs = self.inputs;
        let Some(slot) = inputs.get(&id) else { return };
        // A virtual shot's camera first.
        let camera = match slot.source() {
            Source::Virtual { input, .. } if depth < SHOWS_MOST => Some(*input),
            _ => None,
        };
        if let Some(camera) = camera {
            self.pick(camera, depth + 1);
        }
        let shown = shows(slot, self.frame.1).filter(|_| depth < SHOWS_MOST);
        if let Some((from, _)) = shown {
            self.pick(from, depth + 1);
        }
        // (One of a ring of them.)
        if self.out.of.contains_key(&id) {
            return;
        }
        if let Some((from, by)) = shown {
            // (With filters of its own: run ahead, and waiting in its store.)
            let plain = slot.pics.filters.lock_ok().is_none();
            if plain && let Some(source) = inputs.get(&from) {
                let due = self.frame.0;
                let taken = match by {
                    Some(by) => shown_before(source, due, by),
                    None => self.out.of.get(&from).map(|p| Taken {
                        seq: p.seq,
                        pic: p.pic.clone(),
                        inside: made_of(from, p.time, p.inside.as_ref()),
                        short: None,
                    }),
                };
                // (One read from the GPU goes up again in a frame that has the time for it.)
                let last = slot.pics.taken.load(Ordering::Relaxed);
                let waits = |t: &Taken| {
                    let new = by.is_some() && last != u64::MAX && last != t.seq;
                    new && hold_of(slot).is_zero() && waits_to_go_up(slot, t.pic.as_ref())
                };
                if let Some(t) = taken.filter(|t| !waits(t)) {
                    note_behind(slot, by, t.short, due);
                    if slot.pics.taken.swap(t.seq, Ordering::Relaxed) != t.seq {
                        let new = New {
                            inside: t.inside,
                            ..New::for_frame(t.pic.clone(), t.pic, self.frame)
                        };
                        put(slot, new, due, &mut self.out.gone);
                    }
                }
            }
        }
        let asks = self.asks.remove(&id).unwrap_or_default();
        let hold = hold_of(slot);
        #[cfg(feature = "gpu")]
        let same = !hold.is_zero() && {
            let next = slot.pics.store.lock_ok().next_due(self.frame.0, hold);
            next.is_some() && waits_to_go_up(slot, next.as_ref())
        };
        #[cfg(not(feature = "gpu"))]
        let same = false;
        let mut kept = slot.pics.store.lock_ok();
        match same {
            true => kept.pick_same(self.frame, asks, hold),
            false => kept.pick(self.frame, asks, hold, &mut self.out.gone),
        }
        let (seq, pic, (time, wait_us)) = kept.shown();
        let inside = kept.inside();
        drop(kept);
        // (A shot shows its camera: not the last its worker made of it.)
        let camera_dark = |c: u32| self.out.of.get(&c).is_none_or(|c| c.pic.is_none());
        let pic = pic.filter(|_| !camera.is_some_and(camera_dark));
        // A hold cut short that no longer is (said once).
        if slot.pics.cut_short.load(Ordering::Relaxed) {
            cut_over(slot, self.frame.0);
        }
        self.out.of.insert(
            id,
            Picked {
                slot: slot.clone(),
                pic,
                seq,
                time,
                wait_us,
                inside,
            },
        );
    }
}

/// Whether `pic`, which `slot` is to show from this frame on, waits for a later one: it was read
/// from the GPU for a long delay, and this frame has no time for it to go up there again
/// ([`KeptHere::waits`]). Only of an input that is in use: no other's picture goes up.
fn waits_to_go_up(slot: &Slot, pic: Option<&Arc<Frame>>) -> bool {
    #[cfg(feature = "gpu")]
    if let Some(pic) = pic {
        let used = *slot.link.used_at.lock_ok();
        let used = used.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
        return used && slot.pics.on_gpu.waits(pic);
    }
    let _ = (slot, pic);
    false
}

/// A picture of another input.
struct Taken {
    /// Its number, and itself.
    seq: u64,
    pic: Option<Arc<Frame>>,
    /// The times of what it is made of, itself where it is made of nothing.
    inside: Option<Arc<Inside>>,
    /// Where the one asked for is gone: since when this one was shown, and what cut the delay
    /// short.
    short: Option<(Instant, CutBy)>,
}

/// What `source` showed `by` before the frame due at `due`; `None`: nothing yet.
fn shown_before(source: &Slot, due: Instant, by: Duration) -> Option<Taken> {
    let then = due.checked_sub(by)?;
    let d = source.pics.store.lock_ok().at(then, hold_of(source))?;
    Some(Taken {
        seq: d.seq,
        pic: d.frame,
        inside: made_of(source.id, d.time, d.inside.as_ref()),
        short: d.short.map(|by| (d.since, by)),
    })
}

/// How much later than its source a delay input's picture for the frame due at `due` is, for
/// the state: as asked (in whole frames), or less while the memory set for it cuts it short,
/// which is said.
fn note_behind(slot: &Slot, by: Option<Duration>, short: Option<(Instant, CutBy)>, due: Instant) {
    let Some(by) = by else { return };
    let behind = short.map_or(by, |(since, _)| due.saturating_duration_since(since));
    let ms = (behind.as_micros() + 500) / 1000;
    slot.pics.behind_ms.store(ms as u32, Ordering::Relaxed);
    if let Some((_, what)) = short {
        cut_short(slot, due, what);
    }
}

impl Pictures {
    /// Those of the frame due at `due`, the next one `period` after it: each input's newest
    /// that is due by then. The only place that says which picture of an input belongs to a
    /// frame.
    pub(super) fn pick(
        inputs: &BTreeMap<u32, Arc<Slot>>,
        due: Instant,
        period: Duration,
    ) -> Pictures {
        let mut asks: BTreeMap<u32, Vec<Duration>> = BTreeMap::new();
        for slot in inputs.values() {
            if let Some((from, Some(by))) = shows(slot, period) {
                asks.entry(from).or_default().push(by);
            }
        }
        let mut picking = Picking {
            inputs,
            frame: (due, period),
            asks,
            out: Pictures {
                frame: (due, period),
                of: BTreeMap::new(),
                shots: BTreeMap::new(),
                gone: Gone::new(),
            },
        };
        for &id in inputs.keys() {
            picking.pick(id, 0);
        }
        picking.out
    }

    /// For a test: those of a frame due now, at 30 a second.
    #[cfg(test)]
    pub(super) fn now(inputs: &BTreeMap<u32, Arc<Slot>>) -> Pictures {
        Pictures::pick(inputs, Instant::now(), Duration::from_nanos(33_333_333))
    }

    /// The frame they are of: when it is due, and the time to the next.
    pub(super) fn frame(&self) -> (Instant, Duration) {
        self.frame
    }

    /// The same inputs, with the pictures of `ids` alone: for what is made after the frame, on
    /// a thread of its own. (With all of them, two frames' pictures of every input were held
    /// while the multiview was drawn, and whoever makes them had to make new buffers.)
    pub(super) fn only(&self, ids: &BTreeSet<u32>) -> Pictures {
        let of = self.of.iter().map(|(id, p)| {
            let mut p = p.clone();
            p.pic = p.pic.filter(|_| ids.contains(id));
            (*id, p)
        });
        Pictures {
            frame: self.frame,
            of: of.collect(),
            shots: BTreeMap::new(),
            gone: Gone::new(),
        }
    }

    /// Scene `id` as drawn for the frame these are of (`frame`: when it is due, and the time to
    /// the next): `shown` through its filters, `raw` as drawn, made of the pictures with the
    /// times `inside`. Its picture from here on, in its store too.
    // (Used by the GPU path only.)
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(super) fn drawn(
        &mut self,
        id: u32,
        (shown, raw): (Arc<Frame>, Arc<Frame>),
        inside: Arc<Inside>,
        frame: (Instant, Duration),
    ) {
        let Some(p) = self.of.get_mut(&id) else {
            return;
        };
        let new = New {
            inside: Some(inside),
            ..New::for_frame(Some(shown), Some(raw), frame)
        };
        put(&p.slot, new, frame.0, &mut self.gone);
        // (With a picture delay of its own: the one due now.)
        let kept = p.slot.pics.store.lock_ok();
        let (seq, pic, (time, wait_us)) = kept.shown();
        let inside = kept.inside();
        drop(kept);
        self.gone.extend(p.pic.take());
        (p.pic, p.seq, p.time, p.wait_us, p.inside) = (pic, seq, time, wait_us, inside);
    }

    /// Virtual shot `id` cut out whole for this frame, through its filters.
    // (Used by the GPU path only.)
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(super) fn cut_shot(&mut self, id: u32, whole: Arc<Frame>) {
        self.shots.insert(id, whole);
    }

    /// Virtual shot `id` as cut out for this frame, where it was: at the program's size, its
    /// filters run.
    pub(super) fn whole_shot(&self, id: u32) -> Option<&Arc<Frame>> {
        self.shots.get(&id)
    }

    /// Input `id`'s picture is needed no more.
    pub(super) fn let_go(&mut self, id: u32) {
        if let Some(p) = self.of.get_mut(&id) {
            p.pic = None;
        }
    }

    /// `those` of the frame before, which nothing here shows any more: to be dropped with this
    /// frame's.
    // (Used by the GPU path only.)
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    pub(super) fn no_more(&mut self, those: impl IntoIterator<Item = Arc<Frame>>) {
        self.gone.extend(those);
    }

    /// The frame is made: the pictures nothing else holds, to be dropped on another thread
    /// (freeing a large one takes a moment).
    pub(super) fn over(self) -> Gone {
        let mine = (self.of.into_values())
            .filter_map(|p| p.pic)
            .chain(self.shots.into_values());
        let mut last = Gone::new();
        // (One at a time: of a picture two inputs show, the second is the last.)
        for f in self.gone.into_iter().chain(mine) {
            if Arc::strong_count(&f) == 1 {
                last.push(f);
            }
        }
        last
    }

    /// Input `id`'s, if there is such an input.
    pub(super) fn get(&self, id: u32) -> Option<&Picked> {
        self.of.get(&id)
    }

    /// Every input's.
    pub(super) fn all(&self) -> impl Iterator<Item = &Picked> {
        self.of.values()
    }

    /// For a test: the time of input `id`'s picture (0: none).
    #[cfg(test)]
    pub(super) fn time(&self, id: u32) -> i64 {
        self.get(id).map_or(0, |p| p.time)
    }
}

/// Whether the inputs that show another's pictures count as connected, by this frame's: a
/// preset input as its camera; a delay input once it has had a picture; neither without that
/// input.
pub(super) fn note_followers(sh: &Shared, pics: &Pictures) {
    let mut changed = false;
    for p in pics.all() {
        // (Whether it is a delay is all that is asked.)
        let Some((from, by)) = shows(&p.slot, Duration::ZERO) else {
            continue;
        };
        let is = &p.slot.status.connected;
        let Some(source) = pics.slot(from) else {
            is.store(false, Ordering::Relaxed);
            continue;
        };
        let up = match by {
            Some(_) => p.pic.is_some() || is.load(Ordering::Relaxed),
            None => source.status.connected.load(Ordering::Relaxed),
        };
        changed |= is.swap(up, Ordering::Relaxed) != up;
    }
    if changed {
        let mut s = sh.state.lock_ok();
        bump(&mut s, &sh.changed);
    }
}

/// The filters that can't wait for a frame to begin nor run as a picture comes, run for each
/// frame ahead of it, on a thread of their own, by as long as they take: those that move (a
/// scroll) on a picture that doesn't (a still, a title, a paused file), as they are when the
/// frame is due; and those of the inputs that show another's pictures. What they make goes
/// into the input's store, for that frame. (Run on a sleep of a frame's length, a scroll's
/// steps drifted against the frames.)
///
/// Those that together are done well within a frame run here, for every frame. An input whose
/// filters take longer is left to [`slow_filters_ahead`]: with all of them in one row, a slow
/// one had every input's run for each second frame only.
pub(super) fn filters_ahead(sh: &Arc<Shared>) {
    let period = period_of(sh);
    // How long they take (smoothed).
    let mut making = Duration::ZERO;
    while !sh.stop.load(Ordering::Relaxed) {
        let clock = *sh.clock.frame_clock.lock_ok();
        let (due, wake, _) = next_frame(clock, period, lead_for(making, period), Instant::now());
        std::thread::sleep(wake.saturating_duration_since(Instant::now()));
        let inputs = sh.inputs.lock_ok().clone();
        let (quick, slow) = share(costs_ahead(&inputs), period);
        for (id, slot) in &inputs {
            let is = slow.contains(id);
            slot.pics.ahead_slow.store(is, Ordering::Relaxed);
        }
        let begun = Instant::now();
        for id in &quick {
            run_measured(&inputs[id], &inputs, (due, period));
        }
        making = (making * 3 + begun.elapsed()) / 4;
        // None to run: looked at again a few times a second rather than each frame (a scroll
        // added starts within a quarter second), but where an input could need it at once.
        if quick.is_empty() && !inputs.values().any(|s| shows(s, period).is_some()) {
            std::thread::sleep(period.max(IDLE_LOOKS));
        }
    }
}

/// The filters too slow to run with the others for every frame ([`filters_ahead`]), one input
/// after the other, each for the first frame it can be done for. The state names the inputs.
pub(super) fn slow_filters_ahead(sh: &Arc<Shared>) {
    let period = period_of(sh);
    let mut turns = Turns::default();
    while !sh.stop.load(Ordering::Relaxed) {
        let inputs = sh.inputs.lock_ok().clone();
        let (_, slow) = share(costs_ahead(&inputs), period);
        let Some(id) = turns.next(&slow) else {
            drop(inputs);
            std::thread::sleep(period.max(IDLE_LOOKS));
            continue;
        };
        let slot = &inputs[&id];
        let cost = Duration::from_micros(slot.pics.ahead_us.load(Ordering::Relaxed).into());
        let lead = (cost + cost / 4 + Duration::from_millis(2)).max(period / 2);
        let clock = *sh.clock.frame_clock.lock_ok();
        let (due, wake, _) = next_frame(clock, period, lead, Instant::now());
        std::thread::sleep(wake.saturating_duration_since(Instant::now()));
        run_measured(slot, &inputs, (due, period));
    }
}

/// How often the inputs are looked at for filters to run ahead while there are none.
const IDLE_LOOKS: Duration = Duration::from_millis(250);

/// A frame's length.
fn period_of(sh: &Shared) -> Duration {
    let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
    Duration::from_nanos(1_000_000_000 * den / num)
}

/// How long before its frame to begin what takes `making`: with room, half a frame at least and
/// two at most.
pub(super) fn lead_for(making: Duration, period: Duration) -> Duration {
    (making + making / 4 + Duration::from_millis(2)).clamp(period / 2, period * 2)
}

/// The inputs whose filters run ahead, each with how long they take.
fn costs_ahead(inputs: &BTreeMap<u32, Arc<Slot>>) -> Vec<(u32, Duration)> {
    let ahead = |slot: &Slot| {
        let chain = slot.pics.filters.lock_ok();
        let follows = matches!(slot.source(), Source::Ptz { .. } | Source::Delay { .. });
        chain.as_ref().is_some_and(|c| follows || moves(slot, c))
    };
    let of = |slot: &Slot| Duration::from_micros(slot.pics.ahead_us.load(Ordering::Relaxed).into());
    let those = inputs.iter().filter(|(_, slot)| ahead(slot));
    those.map(|(id, slot)| (*id, of(slot))).collect()
}

/// Whether `chain` is run again for each frame on `slot`'s picture while that stays. (A
/// scene's is, by drawing the scene.)
fn moves(slot: &Slot, chain: &crate::filter::Chain) -> bool {
    chain.animated() && !matches!(slot.source(), Source::Scene)
}

/// Of the inputs whose filters run ahead, each with how long they take: those that run for
/// every frame, the quickest first for as long as they are done in four fifths of a frame
/// together; and the others, which take turns.
fn share(mut costs: Vec<(u32, Duration)>, period: Duration) -> (Vec<u32>, Vec<u32>) {
    costs.sort_by_key(|&(id, cost)| (cost, id));
    let (room, mut sum) = (period * 4 / 5, Duration::ZERO);
    let (mut quick, mut slow) = (Vec::new(), Vec::new());
    for (id, cost) in costs {
        sum += cost;
        if sum <= room {
            quick.push(id);
        } else {
            slow.push(id);
        }
    }
    (quick, slow)
}

/// Whose turn it is among the slow ones: the one that has waited longest.
#[derive(Default)]
struct Turns {
    n: u64,
    last: BTreeMap<u32, u64>,
}

impl Turns {
    fn next(&mut self, of: &[u32]) -> Option<u32> {
        self.last.retain(|id, _| of.contains(id));
        let last = |id: &u32| self.last.get(id).copied().unwrap_or(0);
        let id = *of.iter().min_by_key(|id| (last(id), **id))?;
        self.n += 1;
        self.last.insert(id, self.n);
        Some(id)
    }
}

/// [`run_ahead`] now, and how long that took kept with the input (smoothed; only where there
/// was something to do).
fn run_measured(slot: &Slot, inputs: &BTreeMap<u32, Arc<Slot>>, frame: (Instant, Duration)) {
    let begun = Instant::now();
    if !run_ahead(slot, inputs, frame, begun).made {
        return;
    }
    let took = begun.elapsed().as_micros().min(u128::from(u32::MAX / 4)) as u32;
    let was = slot.pics.ahead_us.load(Ordering::Relaxed);
    let now = if was == 0 { took } else { (was * 3 + took) / 4 };
    slot.pics.ahead_us.store(now, Ordering::Relaxed);
}

/// What [`run_ahead`] found: the input has filters that run ahead; it made a picture.
#[derive(Clone, Copy, Default)]
struct Ran {
    // (Asked by the tests.)
    #[cfg_attr(not(test), allow(dead_code))]
    has: bool,
    made: bool,
}

/// `slot`'s filters run for the frame due at `due` (the next `period` after it), where they
/// have to be ahead ([`filters_ahead`]). `now`: the time.
fn run_ahead(
    slot: &Slot,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    (due, period): (Instant, Duration),
    now: Instant,
) -> Ran {
    let Some(chain) = slot.pics.filters.lock_ok().clone() else {
        return Ran::default();
    };
    // (Set to others meanwhile: what these made is not wanted any more. Asked with the store
    // locked: the picture through the new ones goes in after.)
    let still = || {
        let set = slot.pics.filters.lock_ok();
        set.as_ref().is_some_and(|c| Arc::ptr_eq(c, &chain))
    };
    let (hold, follows) = (hold_of(slot), shows(slot, period));
    let mut ran = Ran {
        has: follows.is_some() || moves(slot, &chain),
        made: false,
    };
    if let Some((from, by)) = follows
        && let Some(source) = inputs.get(&from)
    {
        let taken = match by {
            Some(by) => shown_before(source, due, by),
            // (The one it will have in that frame, as far as it is there yet.)
            None => shown_before(source, due, Duration::ZERO),
        };
        if let Some(t) = taken {
            note_behind(slot, by, t.short, due);
            if slot.pics.taken.load(Ordering::Relaxed) != t.seq {
                ran.made = t.pic.is_some();
                let through = |f: &Arc<Frame>| Arc::new(filtered(slot, &chain, f, due));
                let made = t.pic.as_ref().map(through);
                let mut gone = Gone::new();
                let mut kept = slot.pics.store.lock_ok();
                if still() {
                    slot.pics.taken.store(t.seq, Ordering::Relaxed);
                    slot.status.arrived.fetch_add(1, Ordering::Relaxed);
                    let new = New {
                        inside: t.inside,
                        ..New::for_frame(made, t.pic, (due, period))
                    };
                    let at = Instant::now().max(now);
                    kept.put(new, at, hold, slot.pics.limits.held(), &mut gone);
                }
            }
        }
    }
    if !moves(slot, &chain) {
        return ran;
    }
    let base = slot.pics.store.lock_ok().at(due, hold);
    // (One that came within the last frame was filtered as it came.)
    if let Some(base) = base
        && let Some(raw) = &base.raw
        && now.saturating_duration_since(base.raw_since) >= period
    {
        ran.made = true;
        let made = Arc::new(filtered(slot, &chain, raw, due));
        // Unless a new picture came meanwhile.
        let mut kept = slot.pics.store.lock_ok();
        if still() {
            kept.draw_again(base.seq, made, (due, period), hold);
        }
    }
    ran
}

/// A picture, and the times of what it is made of (itself, where it is made of nothing; none
/// where it has no time).
pub(super) type WithTimes = (Arc<Frame>, Option<Arc<Inside>>);

/// Where a drawn scene ([`draw_scene`]) takes its inputs and their pictures from.
pub(super) trait Shows {
    /// Input `id`, if there is one.
    fn slot(&self, id: u32) -> Option<&Arc<Slot>>;
    /// The picture it shows, with its times.
    fn made(&self, id: u32) -> Option<WithTimes>;
    /// The picture it shows.
    fn picture(&self, id: u32) -> Option<Arc<Frame>> {
        self.made(id).map(|m| m.0)
    }
    /// The moment what is drawn of them is for (a filter that moves).
    fn at(&self) -> Instant;
}

/// For a frame: its set.
impl Shows for Pictures {
    fn slot(&self, id: u32) -> Option<&Arc<Slot>> {
        self.get(id).map(|p| &p.slot)
    }

    fn made(&self, id: u32) -> Option<WithTimes> {
        let p = self.get(id)?;
        // (A shot cut out for this frame shows its camera's picture of it.)
        if let Some(whole) = self.whole_shot(id)
            && let Source::Virtual { input, .. } = p.slot.source()
        {
            let camera = self.get(*input);
            let inside = camera.and_then(|c| made_of(*input, c.time, c.inside.as_ref()));
            return Some((whole.clone(), inside));
        }
        Some((p.pic.clone()?, made_of(id, p.time, p.inside.as_ref())))
    }

    fn picture(&self, id: u32) -> Option<Arc<Frame>> {
        match self.whole_shot(id) {
            Some(whole) => Some(whole.clone()),
            None => self.get(id)?.pic.clone(),
        }
    }

    fn at(&self) -> Instant {
        self.frame.0
    }
}

/// For what is drawn on a thread of its own ahead of the frame due at `due` (the next one
/// `period` after it): each input's picture due by then, as far as it is there yet.
pub(super) struct Ahead<'a> {
    pub(super) inputs: &'a BTreeMap<u32, Arc<Slot>>,
    pub(super) frame: (Instant, Duration),
}

impl Ahead<'_> {
    /// Input `id`'s picture due at `t`, `depth` inputs showing it.
    fn due_at(&self, id: u32, t: Instant, depth: usize) -> Option<WithTimes> {
        let slot = self.inputs.get(&id)?;
        // (An input that shows another's as it is gets it as the frame begins.)
        if let Some((from, by)) = shows(slot, self.frame.1)
            && depth < SHOWS_MOST
            && slot.pics.filters.lock_ok().is_none()
            && hold_of(slot).is_zero()
        {
            return self.due_at(from, t.checked_sub(by.unwrap_or_default())?, depth + 1);
        }
        let d = slot.pics.store.lock_ok().at(t, hold_of(slot))?;
        let inside = made_of(id, d.time, d.inside.as_ref());
        Some((d.frame?, inside))
    }
}

impl Shows for Ahead<'_> {
    fn slot(&self, id: u32) -> Option<&Arc<Slot>> {
        self.inputs.get(&id)
    }

    fn made(&self, id: u32) -> Option<WithTimes> {
        self.due_at(id, self.frame.0, 0)
    }

    fn at(&self) -> Instant {
        self.frame.0
    }
}

/// For what is drawn beside the frames (a scene's JPEG): each input's newest.
impl Shows for BTreeMap<u32, Arc<Slot>> {
    fn slot(&self, id: u32) -> Option<&Arc<Slot>> {
        self.get(&id)
    }

    fn made(&self, id: u32) -> Option<WithTimes> {
        newest_now(self.get(&id)?).map(|n| (n.pic, None))
    }

    fn at(&self) -> Instant {
        Instant::now()
    }
}

/// For tests: a switcher (`w` × `h`, 30 frames a second, no GPU) and the inputs `add` gives it,
/// of which its own frame clock knows nothing any more: only the test makes frames of them.
#[cfg(test)]
pub(super) fn taken_out(
    name: &str,
    (w, h): (usize, usize),
    add: impl FnOnce(&Switcher) -> Vec<u32>,
) -> (Switcher, BTreeMap<u32, Arc<Slot>>, Vec<u32>) {
    let sw = Switcher::start(SwitcherConfig {
        name: name.into(),
        width: w,
        height: h,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let ids = add(&sw);
    let inputs = std::mem::take(&mut *sw.shared.inputs.lock_ok());
    let alone = || inputs.values().all(|slot| Arc::strong_count(slot) == 1);
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        alone
    ));
    (sw, inputs, ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Sampling::S422;

    const SIZE: (usize, usize) = (320, 180);

    /// A switcher and two inputs of its, `A` and `B`, taken out of it.
    fn two_inputs(name: &str) -> (Switcher, BTreeMap<u32, Arc<Slot>>, [u32; 2]) {
        let (sw, inputs, ids) = taken_out(name, |sw| {
            let add = |n| sw.add_input(n, Source::Colour(Ycc::BLACK)).unwrap();
            vec![add("A"), add("B")]
        });
        (sw, inputs, [ids[0], ids[1]])
    }

    /// [`taken_out`](super::taken_out) at the size used here.
    fn taken_out(
        name: &str,
        add: impl FnOnce(&Switcher) -> Vec<u32>,
    ) -> (Switcher, BTreeMap<u32, Arc<Slot>>, Vec<u32>) {
        super::taken_out(name, SIZE, add)
    }

    fn grey(y: u8, (w, h): (usize, usize)) -> Arc<Frame> {
        Arc::new(Frame::solid(w, h, Ycc(y, 128, 128)))
    }

    /// The brightness in the middle of a part (x, y, width, height) of a picture.
    fn middle(f: &Frame, (x, y, w, h): (usize, usize, usize, usize)) -> u8 {
        f.y()[(y + h / 2) * f.width + x + w / 2]
    }

    fn whole(f: &Frame) -> u8 {
        middle(f, (0, 0, f.width, f.height))
    }

    fn of_composed(c: Composed) -> u8 {
        match c {
            Composed::Shared(f) => whole(&f),
            Composed::Owned(f) => whole(&f),
        }
    }

    fn of_mix(f: MixFrame) -> u8 {
        of_composed(match f {
            MixFrame::Made(c) => c,
            MixFrame::ToMake(f) => Composed::Owned(f.make(&MixReads::default())),
        })
    }

    /// A picture that comes while a frame is made is in every output of that frame or in none:
    /// one comes before each output in turn, and all of that frame still show the one before,
    /// the sound's time too; all of the next show it.
    #[test]
    fn a_picture_that_comes_during_a_frame_is_in_all_of_it_or_in_none() {
        use crate::multiview::{TileKind, TileSpec};
        use crate::scene::{Item, ItemSource};
        const SCENE: u32 = 99;
        const OUTPUTS: usize = 8;
        let (sw, inputs, [cam, _]) = two_inputs("PicturesOfAFrame");
        let sh = &sw.shared;
        let (w, h) = SIZE;
        let black = Arc::new(Frame::black(w, h));
        let mut state = sh.state.lock_ok().clone();
        (state.program, state.preview) = (Some(cam), Some(cam));
        // A scene of the camera with a small patch over it: drawn, not passed through.
        let patch = Item {
            source: ItemSource::Colour(Ycc::WHITE),
            rect: (0.0, 0.0, 0.1, 0.1),
            ..Default::default()
        };
        let camera = Item {
            source: ItemSource::Input(cam),
            ..Default::default()
        };
        let scenes = Arc::new(BTreeMap::from([(SCENE, vec![camera, patch])]));
        let mix = |program: u32, follow: bool| MixState {
            name: "Mix".into(),
            slot: 0,
            width: 160,
            height: 90,
            program: Some(program),
            preview: None,
            kind: Kind::Mix,
            duration: 1.0,
            position: 0.0,
            running: false,
            follow,
            dropped: Default::default(),
        };
        let tile = |kind, x: f32, y: f32| TileSpec {
            kind,
            rect: (x, y, 0.5, 0.5),
            label: false,
            tally: false,
        };
        let layout = vec![
            tile(TileKind::Preview, 0.0, 0.0),
            tile(TileKind::Input(cam), 0.5, 0.0),
            tile(TileKind::Scene(SCENE), 0.0, 0.5),
        ];
        let (tx, recorded) = std::sync::mpsc::sync_channel::<IsoItem>(1);
        let tap = Arc::new(TapState::default());
        inputs[&cam]
            .rec
            .iso
            .lock_ok()
            .push((1, tx, Owed::new("a test"), tap.clone()));
        let views = BTreeMap::new();
        let mut drawer = SceneDrawer::default();
        let mut tile_kept: Option<PreviewTile> = None;

        // (Its brightness is its time too.)
        let comes = |y: u8| store(&inputs[&cam], grey(y, SIZE), Some(i64::from(y)));
        let mut was = 40;
        comes(was);
        for at in 0..=OUTPUTS {
            let new = was + 10;
            let pics = Pictures::now(&inputs);
            let mut seen = Vec::new();
            for output in 0..OUTPUTS {
                if output == at {
                    comes(new);
                }
                match output {
                    0 => seen.push(pics.time(cam) as u8),
                    1 => {
                        let pic = picker(&pics, &black, w, h, S422);
                        seen.push(of_composed(cpu_compose(&state, &pics, w, h, &pic)));
                    }
                    2..=4 => {
                        let m = [mix(cam, false), mix(cam, true), mix(SCENE, false)];
                        let m = &m[output - 2];
                        let when = (Instant::now(), SIZE);
                        let f = if m.follow {
                            compose_following(m, &pics, &scenes, &mut drawer, &views, when)
                        } else {
                            let of = (1, m);
                            let shows =
                                MixScenes::default().of(of, &pics, &scenes, &mut drawer, when.1);
                            compose_mix(m, shows, &scenes, &mut drawer, &views, when)
                        };
                        seen.push(of_mix(f));
                    }
                    5 => seen.push(whole(&preview_picture(&state, &pics, &black))),
                    6 => {
                        let mut job =
                            MultiviewJob::for_test((&state, &layout[..]), &pics, scenes.clone());
                        multiview_frame(sh, &mut job, black.clone(), &black, &mut tile_kept);
                        let drawn = sh.mv.multiview.lock_ok().1.clone().expect("drawn");
                        for t in &layout {
                            let r = t.pixels();
                            seen.push(middle(&drawn, (r.x, r.y, r.w, r.h)));
                        }
                    }
                    _ => {
                        iso_frame(&pics, (0, 0));
                        let Ok(IsoItem::Picture(f, _)) = recorded.try_recv() else {
                            panic!("nothing recorded");
                        };
                        tap.taken();
                        seen.push(whole(&f));
                    }
                }
            }
            #[cfg(feature = "gpu")]
            {
                let scene = gpu_scene(&state, &pics, w, h, &black, &views, Instant::now());
                seen.push(whole(&scene.program.pic));
            }
            if at == OUTPUTS {
                comes(new);
            }
            // (Scaled and keyed: within a step of rounding.)
            assert!(
                seen.iter().all(|y| y.abs_diff(was) <= 2),
                "{new} came before output {at}: {seen:?}, not {was}"
            );
            was = new;
        }
        assert_eq!(Pictures::now(&inputs).time(cam), i64::from(was));
        inputs[&cam].rec.iso.lock_ok().clear();
    }

    /// Frame by frame, the picture picked is the one each input shows as the frame begins,
    /// with its own time: the last of several that came, the same again when none did, none
    /// that is still held back, black for an input without one.
    #[test]
    fn the_pictures_picked_are_the_inputs_newest() {
        let (_sw, inputs, [a, b]) = two_inputs("PicturesPicked");
        let (w, h) = SIZE;
        let black = Arc::new(Frame::black(w, h));
        let mut gone = Gone::new();
        (inputs[&b].pics.store.lock_ok()).clear(Instant::now(), &mut gone);
        let slot = &inputs[&a];
        let latest = || newest_now(slot).map(|n| n.pic);
        let (mut newest, mut stamp) = (latest().expect("its colour"), 0);
        for (frame, come) in [1, 0, 2, 1, 0, 0, 3, 1].into_iter().enumerate() {
            for _ in 0..come {
                stamp += 333_333;
                // (Of the program's size and of another, in turn.)
                let size = if stamp % 2 == 0 { SIZE } else { (200, 180) };
                newest = grey(40 + (stamp / 333_333) as u8, size);
                store(slot, newest.clone(), Some(stamp));
            }
            let pics = Pictures::now(&inputs);
            let picked = pics.picture(a).expect("a picture");
            assert!(Arc::ptr_eq(&picked, &newest), "frame {frame}");
            assert!(latest().is_some_and(|l| Arc::ptr_eq(&l, &picked)));
            assert_eq!(pics.time(a), stamp, "frame {frame}");
            // On a bus: as it is, or fitted to the program; and black.
            let pic = picker(&pics, &black, w, h, S422);
            assert!(*pic(Some(a)) == newest.fitted_as(w, h, S422));
            assert!(Arc::ptr_eq(&pic(Some(b)), &black));
            assert!(Arc::ptr_eq(&pic(None), &black));
        }
        // Held back: not picked before it is due.
        slot.pics.hold_ms.store(600_000, Ordering::Relaxed);
        let held = grey(200, SIZE);
        store(slot, held.clone(), Some(stamp + 333_333));
        let pics = Pictures::now(&inputs);
        assert!(pics.picture(a).is_some_and(|p| Arc::ptr_eq(&p, &newest)));
        assert_eq!(pics.time(a), stamp);
        slot.pics.hold_ms.store(0, Ordering::Relaxed);
        let pics = Pictures::now(&inputs);
        assert!(pics.picture(a).is_some_and(|p| Arc::ptr_eq(&p, &held)));
        assert_eq!(pics.time(a), stamp + 333_333);
    }

    /// What is made of a picture and kept with its input goes by the set it is asked for: a
    /// frame still being drawn when the next has begun gets its own picture, not the next's.
    #[test]
    fn what_is_kept_of_a_picture_is_that_frames() {
        let (_sw, inputs, [a, _]) = two_inputs("PicturesKept");
        let (w, h) = SIZE;
        let set = |y: u8| {
            store(&inputs[&a], grey(y, (200, 180)), None);
            Pictures::now(&inputs)
        };
        let (before, after) = (set(60), set(90));
        for (pics, y) in [(&before, 60), (&after, 90), (&before, 60), (&after, 90)] {
            let f = fitted(pics.get(a).expect("an input"), w, h).expect("a picture");
            assert_eq!(((f.width, f.height), whole(&f)), (SIZE, y));
        }
        let of = |p: &Pictures| fitted(p.get(a).expect("an input"), w, h).expect("a picture");
        assert!(Arc::ptr_eq(&of(&after), &of(&after)), "made once");
    }

    /// How an input's pictures are given their time.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum How {
        AsTheyCome,
        FrameSync,
        RateRule,
    }

    /// Pictures that each wait in a queue until the clock gets to a frame and lets go of those
    /// whose time has come: what the store is compared with. By number, with their times.
    #[derive(Default)]
    struct Queue {
        waiting: std::collections::VecDeque<(Instant, Option<Instant>, usize, i64)>,
        shown: Option<(usize, i64)>,
    }

    impl Queue {
        fn comes(
            &mut self,
            (n, ts): (usize, i64),
            came: Instant,
            not_before: Option<Instant>,
            hold: Duration,
        ) {
            if hold.is_zero() && not_before.is_none() && self.waiting.is_empty() {
                self.shown = Some((n, ts));
                return;
            }
            self.waiting.push_back((came, not_before, n, ts));
            self.look(came, hold);
        }

        fn look(&mut self, now: Instant, hold: Duration) {
            let due = (self.waiting.iter())
                .take_while(|(came, at, ..)| at.unwrap_or(*came + hold) <= now)
                .count();
            if let Some((came, _, n, ts)) = self.waiting.drain(..due).next_back() {
                let waited = now.saturating_duration_since(came).min(hold);
                self.shown = Some((n, ts + waited.as_micros() as i64 * 10));
            }
        }
    }

    /// Frame by frame, an input shows the pictures it showed when each waited in a queue for
    /// the clock to get to it, with the same times: as they come, with a picture delay, placed
    /// by the frame synchroniser and by the rule for other rates; 25 and 30 a second in 60, 60
    /// in 30 and 60 in 60; coming right at the frames' moments and between them, some while the
    /// clock is getting to the frame; a source that stops (its last picture stays), comes back,
    /// and jumps in time. With each picture goes the wait the synchroniser gave that one.
    #[test]
    fn each_input_shows_the_pictures_it_showed() {
        let (_sw, inputs, [a, b]) = two_inputs("PicturesAsBefore");
        let us = Duration::from_micros;
        for how in [How::AsTheyCome, How::FrameSync, How::RateRule] {
            for hold_ms in [0, 45, 100] {
                for (source, program) in [(25u32, 60u32), (30, 60), (60, 30), (60, 60)] {
                    let period = Duration::from_nanos(1_000_000_000 / u64::from(program));
                    // (After their own times: up to 50 µs either side of a frame's, or 7 to
                    // 11 ms.)
                    let near = (period * 2 - us(50), [0, 50, 100, 80, 20]);
                    let between = (us(7_000), [0, 3_000, 1_000, 4_000, 2_000]);
                    for (after, off) in [near, between] {
                        let what =
                            format!("{how:?} +{hold_ms} ms, {source} in {program}, {after:?}");
                        let t0 = Instant::now() + Duration::from_secs(3600);
                        for slot in inputs.values() {
                            *slot.pics.store.lock_ok() = PictureStore::default();
                            *slot.pics.sync.lock_ok() = Default::default();
                            *slot.pics.rate.lock_ok() = Default::default();
                            slot.pics.hold_ms.store(hold_ms, Ordering::Relaxed);
                            if how == How::FrameSync {
                                inputs::sync_on_for_test(slot, t0, (program.into(), 1));
                            }
                        }
                        let hold = hold_of(&inputs[&a]);
                        // 40 pictures; 40 more 0.7 s later; 40 whose times are 10 s on.
                        let every = Duration::from_nanos(1_000_000_000 / u64::from(source));
                        let mut coming = (0..120u32)
                            .map(|i| {
                                let stopped = if i < 40 { us(0) } else { us(700_000) };
                                let taken = every * i + stopped;
                                let jump = if i < 80 { 0 } else { 100_000_000 };
                                let ts = taken.as_nanos() as i64 / 100 + jump;
                                (t0 + taken + after + us(off[i as usize % off.len()]), ts)
                            })
                            .peekable();
                        let mut queue = Queue::default();
                        let mut made: Vec<(Arc<Frame>, u32)> = Vec::new();
                        let mut seen = BTreeSet::new();
                        // The clock gets to its frame a little after the frame is due.
                        let late = us(60);
                        let all = every * 120 + Duration::from_secs(1);
                        for k in 1..=(all.as_nanos() / period.as_nanos()) as u32 {
                            let due = t0 + period * k;
                            while let Some((came, ts)) = coming.next_if(|c| c.0 <= due + late) {
                                if how == How::RateRule {
                                    let n = came.duration_since(t0).as_nanos() / period.as_nanos();
                                    let clock = Some((t0 + period * n as u32, period, n as u64));
                                    for slot in inputs.values() {
                                        let mut rule = slot.pics.rate.lock_ok();
                                        rule.note(clock, (source, 1), (program, 1));
                                    }
                                }
                                let f = grey(100, (16, 16));
                                // (The other input's: the same rules, asked for the queue.)
                                let at = placed(&inputs[&b], ts, came);
                                comes(&inputs[&a], (f.clone(), f.clone()), Some(ts), came, came);
                                queue.comes((made.len(), ts), came, at.map(|(at, _)| at), hold);
                                made.push((f, at.map_or(0, |(_, wait)| wait)));
                            }
                            // (Held for a delay alone, one may be due in those few µs: by the
                            // frame's own moment, not the clock's.)
                            queue.look(if hold.is_zero() { due + late } else { due }, hold);
                            let pics = Pictures::pick(&inputs, due, period);
                            let Some((n, time)) = queue.shown else {
                                continue;
                            };
                            let p = pics.get(a).expect("an input");
                            assert!(
                                p.pic.as_ref().is_some_and(|f| Arc::ptr_eq(f, &made[n].0)),
                                "{what}: frame {k}, not picture {n}"
                            );
                            let its = (time, made[n].1);
                            assert_eq!((p.time, p.wait_us), its, "{what}: frame {k}");
                            seen.insert(n);
                        }
                        assert!(seen.len() >= 50 && seen.contains(&119), "{what}: {seen:?}");
                    }
                }
            }
        }
    }

    fn chain(of: serde_json::Value) -> Arc<crate::filter::Chain> {
        let items = crate::filter::items_from_json(&of).unwrap();
        Arc::new(crate::filter::Chain::new(items, None).unwrap())
    }

    /// A delay input shows its source's picture as the source showed it (through its filters),
    /// that much earlier; a preset input its camera's of the same frame; each through its own
    /// filters where it has some. Also over a source's gap, and one that disconnects (nothing,
    /// the delay input that much later) and comes back.
    #[test]
    fn inputs_that_show_another_have_its_pictures() {
        let (_sw, inputs, ids) = taken_out("PicturesOfAnother", |sw| {
            let add = |label: &str, source| sw.add_input(label, source).unwrap();
            let camera = add("Camera", Source::Colour(Ycc::BLACK));
            let delay = || Source::Delay {
                input: camera,
                by_ms: 100,
            };
            let preset = || Source::Ptz { camera, preset: 1 };
            vec![
                camera,
                add("Late", delay()),
                add("Late, brighter", delay()),
                add("Preset", preset()),
                add("Preset, brighter", preset()),
            ]
        });
        let [camera, late, late_own, preset, preset_own] = ids[..] else {
            panic!("five inputs")
        };
        let own = chain(serde_json::json!([{"type": "correct", "brightness": 0.2}]));
        for id in [late_own, preset_own] {
            *inputs[&id].pics.filters.lock_ok() = Some(own.clone());
        }
        let (t0, period) = (
            Instant::now() + Duration::from_secs(3600),
            Duration::from_nanos(33_333_333),
        );
        let ms = Duration::from_millis;
        // The camera's in each frame. (The first frames: what it had before.)
        let mut its: Vec<Option<Arc<Frame>>> = vec![None];
        for k in 1..=70u32 {
            let due = t0 + period * k;
            let came = due - ms(10);
            let mut now = its[k as usize - 1].clone();
            match k {
                20..25 | 46..50 => {}
                45 => {
                    let mut gone = Gone::new();
                    (inputs[&camera].pics.store.lock_ok()).clear(came, &mut gone);
                    now = None;
                }
                _ => {
                    let (f, raw) = (grey(40 + k as u8, SIZE), grey(200, SIZE));
                    comes(&inputs[&camera], (f.clone(), raw), None, came, came);
                    now = Some(f);
                }
            }
            its.push(now);
            for slot in inputs.values() {
                run_ahead(slot, &inputs, (due, period), due - ms(5));
            }
            let pics = Pictures::pick(&inputs, due, period);
            if k <= 4 {
                continue;
            }
            let same = |id: u32, f: &Option<Arc<Frame>>| match (pics.picture(id), f) {
                (Some(p), Some(f)) => Arc::ptr_eq(&p, f),
                (p, f) => p.is_none() && f.is_none(),
            };
            let brighter = |id: u32, f: &Option<Arc<Frame>>| match (pics.picture(id), f) {
                (Some(p), Some(f)) => *p == own.apply(f, 0.0) && whole(&p) > whole(f),
                (p, f) => p.is_none() && f.is_none(),
            };
            let (now, then) = (&its[k as usize], &its[k as usize - 3]);
            assert!(same(camera, now), "frame {k}");
            assert!(same(preset, now), "frame {k}: preset");
            assert!(same(late, then), "frame {k}: delay");
            assert!(brighter(preset_own, now), "frame {k}: preset, filtered");
            assert!(brighter(late_own, then), "frame {k}: delay, filtered");
        }
        assert_eq!(
            (asked_ms(&inputs[&late]), reached_ms(&inputs[&late])),
            (100, 100)
        );
    }

    /// A filter that moves, on a still: each frame has it as it is at the frame's own moment,
    /// whenever it was drawn. A picture that comes after that and before the frame is the
    /// frame's all the same.
    #[test]
    fn a_moving_filter_is_drawn_for_its_frame() {
        let (_sw, inputs, [a, _]) = two_inputs("PicturesMoving");
        let slot = &inputs[&a];
        let moving = chain(serde_json::json!([{"type": "scroll", "x": 0.5}]));
        *slot.pics.filters.lock_ok() = Some(moving.clone());
        let t0 = Instant::now() + Duration::from_secs(3600);
        let (period, ms) = (Duration::from_nanos(33_333_333), Duration::from_millis);
        let still = Arc::new(crate::frame::varied(SIZE.0, SIZE.1, 1, false));
        comes(slot, (still.clone(), still.clone()), Some(77), t0, t0);
        let mut before: Option<Arc<Frame>> = None;
        for k in 1..=20u32 {
            let due = t0 + period * k;
            let at = due - ms(3 + u64::from(k % 9));
            assert!(run_ahead(slot, &inputs, (due, period), at).has);
            let next = grey(90, SIZE);
            if k == 20 {
                let came = due - ms(1);
                comes(slot, (next.clone(), next.clone()), None, came, came);
            }
            let pics = Pictures::pick(&inputs, due, period);
            let picture = pics.picture(a).expect("a picture");
            if k == 20 {
                assert!(Arc::ptr_eq(&picture, &next));
            } else if k > 2 {
                assert!(
                    *picture == filtered(slot, &moving, &still, due),
                    "frame {k}"
                );
                assert!(before.is_none_or(|b| *b != *picture), "frame {k}");
                assert!(newest_now(slot).is_some_and(|n| Arc::ptr_eq(&n.raw, &still)));
                assert_eq!(pics.time(a), 77);
            }
            before = Some(picture);
        }
    }

    /// What is made ahead for a frame is there in that frame, though the frame is due a little
    /// before or after the moment it was reckoned to be: a preset input's and a delay input's
    /// pictures through their own filters, and a moving filter's.
    #[test]
    fn what_is_made_ahead_is_never_a_frame_late() {
        let (_sw, inputs, ids) = taken_out("PicturesReckoned", |sw| {
            let add = |label: &str, source| sw.add_input(label, source).unwrap();
            let camera = add("Camera", Source::Colour(Ycc::BLACK));
            let delay = Source::Delay {
                input: camera,
                by_ms: 100,
            };
            let preset = Source::Ptz { camera, preset: 1 };
            let still = Source::Colour(Ycc::BLACK);
            vec![
                camera,
                add("Late", delay),
                add("Preset", preset),
                add("Still", still),
            ]
        });
        let [camera, late, preset, moving] = ids[..] else {
            panic!("four inputs")
        };
        let own = chain(serde_json::json!([{"type": "correct", "brightness": 0.2}]));
        let scroll = chain(serde_json::json!([{"type": "scroll", "x": 0.5}]));
        for (id, c) in [(late, &own), (preset, &own), (moving, &scroll)] {
            *inputs[&id].pics.filters.lock_ok() = Some(c.clone());
        }
        let period = Duration::from_nanos(33_333_333);
        let (ms, ns) = (Duration::from_millis, Duration::from_nanos);
        let mut t0 = Instant::now() + Duration::from_secs(3600);
        let still = Arc::new(crate::frame::varied(SIZE.0, SIZE.1, 1, false));
        for early in [ns(0), ns(300), ns(900)] {
            for after in [false, true] {
                comes(
                    &inputs[&moving],
                    (still.clone(), still.clone()),
                    None,
                    t0,
                    t0,
                );
                let mut its: Vec<Arc<Frame>> = Vec::new();
                for k in 1..=30u32 {
                    let due = t0 + period * k;
                    let reckoned = if after { due + early } else { due - early };
                    let f = grey(40 + k as u8, SIZE);
                    let came = due - ms(12);
                    comes(&inputs[&camera], (f.clone(), f.clone()), None, came, came);
                    its.push(f);
                    for slot in inputs.values() {
                        run_ahead(slot, &inputs, (reckoned, period), due - ms(5));
                    }
                    let pics = Pictures::pick(&inputs, due, period);
                    if k < 6 {
                        continue;
                    }
                    let what = format!("frame {k}, reckoned {early:?} off, after: {after}");
                    let is = |id: u32, f: &Frame| *pics.picture(id).expect("a picture") == *f;
                    let n = k as usize - 1;
                    assert!(is(preset, &own.apply(&its[n], 0.0)), "{what}: preset");
                    assert!(is(late, &own.apply(&its[n - 3], 0.0)), "{what}: delay");
                    let moved = filtered(&inputs[&moving], &scroll, &still, reckoned);
                    assert!(is(moving, &moved), "{what}: moving");
                }
                t0 += period * 40;
            }
        }
    }

    /// A delay of a frame and a half, or two and a half, is taken as whole frames: of a source
    /// whose pictures the frame synchroniser places, coming a little before and after, each
    /// frame shows the picture after the last frame's, none twice and none left out.
    #[test]
    fn a_delay_of_half_frames_shows_every_picture() {
        for (fps, by_ms, frames) in [(25u32, 100, 3), (30, 50, 2), (50, 50, 3), (60, 75, 5)] {
            let (_sw, inputs, ids) = taken_out("PicturesHalfFrames", |sw| {
                let camera = sw.add_input("Camera", Source::Colour(Ycc::BLACK)).unwrap();
                let delay = Source::Delay {
                    input: camera,
                    by_ms,
                };
                vec![camera, sw.add_input("Late", delay).unwrap()]
            });
            let (camera, late) = (ids[0], ids[1]);
            let period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
            let us = Duration::from_micros;
            let t0 = Instant::now() + Duration::from_secs(3600);
            inputs::sync_on_for_test(&inputs[&camera], t0, (fps.into(), 1));
            let mut made: Vec<Arc<Frame>> = Vec::new();
            let mut last = None;
            for k in 1..=80u32 {
                // (Taken at the frame before, 7 ms on the way, 20 µs more or less.)
                let taken = period * (k - 1);
                let off = [0, 40, 13, 27, 5, 33][k as usize % 6];
                let came = t0 + taken + us(6_980 + off);
                let f = grey(100, (16, 16));
                let ts = taken.as_nanos() as i64 / 100;
                comes(
                    &inputs[&camera],
                    (f.clone(), f.clone()),
                    Some(ts),
                    came,
                    came,
                );
                made.push(f);
                let pics = Pictures::pick(&inputs, t0 + period * k, period);
                let which = |id: u32| {
                    let f = pics.picture(id)?;
                    made.iter().position(|m| Arc::ptr_eq(m, &f))
                };
                let (now, then) = (which(camera), which(late));
                if k > 20 {
                    let (now, then) = (now.unwrap(), then.unwrap());
                    assert_eq!(now - then, frames, "{by_ms} ms at {fps}, frame {k}");
                    assert_eq!(last, Some(then - 1), "{by_ms} ms at {fps}, frame {k}");
                }
                last = then;
            }
            let real = (period * frames as u32).as_secs_f64() * 1000.0;
            let said = reached_ms(&inputs[&late]);
            assert_eq!(said, real.round() as u32, "the delay it really has");
        }
    }

    /// A camera without a picture (disconnected) is black in all that shows it: itself, its
    /// preset inputs and its virtual shots, whose workers' last picture is still there.
    #[test]
    fn a_shot_of_a_dark_camera_is_dark() {
        let (_sw, inputs, ids) = taken_out("PicturesDark", |sw| {
            let camera = sw.add_input("Camera", Source::Colour(Ycc::BLACK)).unwrap();
            let shot = Source::Virtual {
                input: camera,
                view: View::WHOLE,
            };
            let shot = sw.add_input("Shot", shot).unwrap();
            // (Without its worker: only the test makes its pictures.)
            let worker = sw.slot(shot).unwrap();
            worker.link.stop.store(true, Ordering::Relaxed);
            let preset = Source::Ptz { camera, preset: 1 };
            vec![camera, shot, sw.add_input("Preset", preset).unwrap()]
        });
        let [camera, shot, preset] = ids[..] else {
            panic!("three inputs")
        };
        store(&inputs[&camera], grey(90, SIZE), None);
        store(&inputs[&shot], grey(91, SIZE), None);
        let pics = Pictures::now(&inputs);
        assert!(
            [camera, shot, preset]
                .iter()
                .all(|&id| pics.picture(id).is_some())
        );
        let mut gone = Gone::new();
        let at = Instant::now();
        inputs[&camera].pics.store.lock_ok().clear(at, &mut gone);
        let pics = Pictures::now(&inputs);
        for id in [camera, shot, preset] {
            assert!(pics.picture(id).is_none(), "input {id}");
        }
        #[cfg(feature = "gpu")]
        {
            let black = Arc::new(Frame::black(SIZE.0, SIZE.1));
            let mut state = _sw.shared.state.lock_ok().clone();
            state.program = Some(shot);
            let run = ViewRun {
                from: View::WHOLE,
                to: View::WHOLE,
                start: at,
                secs: 0.0,
            };
            let views = BTreeMap::from([(shot, run)]);
            let scene = gpu_scene(&state, &pics, SIZE.0, SIZE.1, &black, &views, at);
            assert!(Arc::ptr_eq(&scene.program.pic, &black));
        }
        store(&inputs[&camera], grey(95, SIZE), None);
        assert!(Pictures::now(&inputs).picture(shot).is_some());
    }

    /// Filters that run ahead: the quick ones for every frame while they fit into it together,
    /// a slow one apart from them; and the slow ones in turn, whichever come and go.
    #[test]
    fn a_slow_filter_does_not_hold_up_the_others() {
        let ms = Duration::from_millis;
        let period = ms(20);
        let all = vec![(1, ms(50)), (2, ms(3)), (3, ms(9)), (4, ms(12)), (5, ms(0))];
        assert_eq!(share(all, period), (vec![5, 2, 3], vec![4, 1]));
        assert_eq!(share(vec![(1, ms(16))], period), (vec![1], vec![]));
        assert_eq!(share(vec![(1, ms(17))], period), (vec![], vec![1]));
        assert_eq!(share(Vec::new(), period), (vec![], vec![]));
        let mut turns = Turns::default();
        let next: Vec<_> = (0..4).map(|_| turns.next(&[4, 1]).unwrap()).collect();
        assert_eq!(next, [1, 4, 1, 4]);
        // One that comes in goes first, then in turn; one that is gone is forgotten.
        let next: Vec<_> = (0..4).map(|_| turns.next(&[4, 1, 9]).unwrap()).collect();
        assert_eq!(next, [9, 1, 4, 9]);
        assert_eq!(turns.next(&[4]), Some(4));
        assert_eq!(turns.next(&[]), None);
    }

    /// Filters set anew are on the picture shown at once, and on those held back before they
    /// are shown; the pictures stay in their order, and none comes again.
    #[test]
    fn filters_set_anew_run_on_what_is_there() {
        let (_sw, inputs, [a, _]) = two_inputs("PicturesFilteredAnew");
        let slot = &inputs[&a];
        slot.pics.hold_ms.store(100, Ordering::Relaxed);
        let period = Duration::from_nanos(33_333_333);
        let t0 = Instant::now() + Duration::from_secs(3600);
        let raw: Vec<Arc<Frame>> = (0..16).map(|k| grey(40 + k, SIZE)).collect();
        let own = chain(serde_json::json!([{"type": "correct", "brightness": 0.2}]));
        for k in 0..16usize {
            let due = t0 + period * k as u32;
            let came = due - Duration::from_millis(10);
            let through = if k > 8 {
                Arc::new(own.apply(&raw[k], 0.0))
            } else {
                raw[k].clone()
            };
            comes(slot, (through, raw[k].clone()), None, came, came);
            let pics = Pictures::pick(&inputs, due, period);
            if k == 8 {
                *slot.pics.filters.lock_ok() = Some(own.clone());
                refilter(slot);
                let waiting = || {
                    let mut gone = Gone::new();
                    let hold = hold_of(slot);
                    let kept = &slot.pics.store;
                    let at = kept.lock_ok().at(due + period * 10, hold).unwrap();
                    let all = kept.lock_ok().those_to_filter(due, hold, &mut gone).len();
                    (at.frame.is_some_and(|f| *f == own.apply(&raw[8], 0.0)), all)
                };
                assert!(idn_common::testing::wait_until(
                    Duration::from_secs(10),
                    || waiting() == (true, 4)
                ));
            }
            // (100 ms and the 10 it came before its frame: the third frame after.)
            if k > 8 {
                let shown = pics.picture(a).expect("a picture");
                assert!(*shown == own.apply(&raw[k - 3], 0.0), "frame {k}");
            }
        }
    }

    /// The multiview's thread is given the pictures its layout shows, through a scene too, and
    /// no other input's; and has let go of each once the multiview is drawn.
    #[test]
    fn a_multiview_holds_only_what_it_shows() {
        use crate::multiview::{TileKind, TileSpec};
        use crate::scene::{Item, ItemSource};
        const SCENE: u32 = 99;
        let (sw, inputs, [a, b]) = two_inputs("PicturesOfAMultiview");
        let black = Arc::new(Frame::black(SIZE.0, SIZE.1));
        for (id, y) in [(a, 60), (b, 90)] {
            store(&inputs[&id], grey(y, SIZE), None);
        }
        let pics = Pictures::now(&inputs);
        let mut state = sw.shared.state.lock_ok().clone();
        (state.program, state.preview) = (Some(b), None);
        let layer = Item {
            source: ItemSource::Input(b),
            rect: (0.0, 0.0, 0.5, 0.5),
            ..Default::default()
        };
        let scenes = Arc::new(BTreeMap::from([(SCENE, vec![layer])]));
        let tile = |kind| TileSpec {
            kind,
            rect: (0.0, 0.0, 0.5, 0.5),
            label: false,
            tally: false,
        };
        let has = |p: &Pictures| -> Vec<u32> {
            let those = p.all().filter(|p| p.pic.is_some());
            those.map(|p| p.slot.id).collect()
        };
        let (cam, scene) = (TileKind::Input(a), TileKind::Scene(SCENE));
        for (kinds, shown) in [
            (vec![TileKind::Program, TileKind::Preview], vec![]),
            (vec![cam, TileKind::Program], vec![a]),
            (vec![scene], vec![b]),
            (vec![cam, scene, cam], vec![a, b]),
        ] {
            let layout: Vec<TileSpec> = kinds.into_iter().map(tile).collect();
            let of = (&state, &layout[..]);
            let mut job = MultiviewJob::for_test(of, &pics, scenes.clone());
            assert_eq!(has(&job.pictures), shown);
            multiview_frame(&sw.shared, &mut job, black.clone(), &black, &mut None);
            assert!(has(&job.pictures).is_empty(), "{shown:?}");
        }
        assert_eq!(has(&pics), [a, b], "the frame's own stay");
    }

    /// A frame that is over gives away the pictures nothing else holds: the one a newer took
    /// the place of while the frame was made, and none its input still has.
    #[test]
    fn a_frame_gives_away_what_only_it_holds() {
        let (_sw, inputs, [a, _]) = two_inputs("PicturesOver");
        store(&inputs[&a], grey(60, SIZE), None);
        assert!(Pictures::now(&inputs).over().is_empty());
        let pics = Pictures::now(&inputs);
        store(&inputs[&a], grey(90, SIZE), None);
        let gone = pics.over();
        assert_eq!(gone.iter().map(|f| whole(f)).collect::<Vec<_>>(), [60]);
    }

    /// The GPU lost with every picture on it, none of them to be read any more: a source that
    /// has stopped keeps the picture it shows and its last (another stands in for each), the
    /// others go, and a delay input of it is never without one and gets to that last.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_lost_gpu_leaves_a_stopped_source_its_picture() {
        let (_sw, inputs, ids) = taken_out("PicturesLostGpu", |sw| {
            let camera = sw.add_input("Camera", Source::Colour(Ycc::BLACK)).unwrap();
            let delay = Source::Delay {
                input: camera,
                by_ms: 100,
            };
            vec![camera, sw.add_input("Late", delay).unwrap()]
        });
        let [camera, late] = ids[..] else {
            panic!("two inputs")
        };
        inputs[&camera].pics.hold_ms.store(50, Ordering::Relaxed);
        let (t0, period) = (
            Instant::now() + Duration::from_secs(3600),
            Duration::from_nanos(33_333_333),
        );
        let mut last = grey(50, SIZE);
        for k in 1..=10u32 {
            let due = t0 + period * k;
            let came = due - Duration::from_millis(10);
            last = grey(50 + k as u8, SIZE);
            let both = (last.clone(), last.clone());
            comes(&inputs[&camera], both, None, came, came);
            Pictures::pick(&inputs, due, period);
        }
        let held = || inputs[&camera].pics.store.lock_ok().held().0;
        assert!(held() >= 4, "{}", held());
        let stand_in = |f: &Frame, needed: bool| needed.then(|| f.clone());
        for slot in inputs.values() {
            gpu_again::change_pictures(slot, |_| true, stand_in);
        }
        assert_eq!(held(), 1, "its last, still held back");
        for k in 11..=30u32 {
            let pics = Pictures::pick(&inputs, t0 + period * k, period);
            for id in [camera, late] {
                let f = pics.picture(id).expect("a picture");
                assert!(!Arc::ptr_eq(&f, &last), "none of the lost device's");
                assert!(k < 20 || whole(&f) == whole(&last), "frame {k}");
            }
        }
    }
}
