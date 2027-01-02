//! The pictures an input keeps on the GPU beside the one it shows (those its picture delay
//! holds back, and those its delay inputs will ask for): as many as may stay there
//! ([`SwitcherConfig::kept_gpu_mb`]), and as many as may for all inputs together
//! ([`SwitcherConfig::kept_gpu_total_mb`]); the newest past that are brought into this memory,
//! all their bits, each in its place and with its times. No delay is cut for it. One that can't
//! be read stays where it is, and the state says how many do.
//!
//! On a thread of its own for all inputs, and on no other, a few at a turn of the frame clock, the
//! input that keeps most first: no more than the program's frames leave over for it
//! ([`LeftOver`]). Where pictures come faster than that, the input keeps fewer, evenly
//! ([`PictureStore::fewer`]): its delayed pictures are shown less often, and the state says so.
//! That costs next to nothing, so the thread an input's pictures come on does it too as they come
//! ([`room_for_more`]). An input that keeps no more than its part is left alone, whatever the
//! others keep.
//!
//! Where delayed pictures are to be kept whole at the program's cost
//! ([`SwitcherConfig::delays_whole`]) none is left out: the thread reads without regard to the
//! frames, and where it can't keep up, the one an input's pictures come on reads too. But while an
//! input's pictures can't be read at all (`KeptHere::cant_be_read`) it keeps fewer there as well:
//! nothing else holds the limit then.

use super::*;
use idn_open_protocol::gpu::ReadBuffers;
use std::sync::atomic::{AtomicU32, AtomicUsize};

/// How often the inputs are looked at while there is nothing to bring down, and no input said it
/// keeps too much. (While there is: each time the frame clock's turn is over.)
const LOOKS: Duration = Duration::from_millis(250);

/// The most pictures of one input at a turn, and how many of them may fail before the next
/// input's turn (on a GPU that is gone none can be read, and each try may take a while). So many
/// that failed, and the input's pictures count as ones that can't be read.
const AT_A_TURN: usize = 8;
const FAILS: usize = 2;

/// The most pictures read as one comes, where they are kept whole (more than one: what is kept
/// shrinks).
const AT_AN_ARRIVAL: usize = 2;

/// The part of a limit that may be over it before an input keeps fewer pictures, which leaves it
/// to the reading as long as that keeps up.
const OVER_PART: usize = 4;

/// What all inputs keep on the GPU beside the pictures they show, bytes, as each last said it,
/// and the most of it there may be.
pub(super) struct AllKept {
    now: AtomicUsize,
    limits: Arc<KeptLimits>,
    /// How many times there was more room than before: each is to keep all its pictures again then.
    more: AtomicU32,
    /// What each keeps of that.
    each: Mutex<Vec<Arc<AtomicUsize>>>,
    /// What the mixes keep of scenes with a picture delay, counted as an input's.
    mixes: Mutex<Vec<std::sync::Weak<MixStore>>>,
    /// What the program's frames leave over for reading.
    pub(super) left: LeftOver,
}

impl AllKept {
    pub(super) fn new(limits: Arc<KeptLimits>, left: LeftOver) -> AllKept {
        AllKept {
            now: AtomicUsize::new(0),
            limits,
            more: AtomicU32::new(0),
            each: Mutex::new(Vec::new()),
            mixes: Mutex::new(Vec::new()),
            left,
        }
    }

    /// `store` is looked at too from now on, for as long as it is there.
    pub(super) fn with(&self, store: &Arc<MixStore>) {
        self.mixes.lock_ok().push(Arc::downgrade(store));
    }

    /// Those that are there still.
    pub(super) fn of_mixes(&self) -> Vec<Arc<MixStore>> {
        let mut mixes = self.mixes.lock_ok();
        mixes.retain(|m| m.strong_count() > 0);
        mixes.iter().filter_map(|m| m.upgrade()).collect()
    }

    /// Now, and the most.
    pub(super) fn bytes(&self) -> (usize, usize) {
        (self.now.load(Ordering::Relaxed), self.limits.total())
    }

    /// The limits were set anew (`more`: one of them is higher): the thread looks at once.
    pub(super) fn changed(&self, more: bool) {
        self.left.keep_whole(self.limits.whole());
        if more {
            self.more.fetch_add(1, Ordering::Relaxed);
        }
        self.left.ask();
    }

    /// The most each may keep for all to take no more than they may together ([`share`]), by
    /// what each keeps now.
    fn part(&self) -> usize {
        let mut each = self.each.lock_ok();
        // (Those that are gone are taken out here, not as they go: that may be on the frame
        // clock, which isn't to wait for this.)
        each.retain(|now| Arc::strong_count(now) > 1);
        let most = self.limits.each();
        let keep = (each.iter()).map(|now| now.load(Ordering::Relaxed).min(most));
        let keep = keep.collect();
        drop(each);
        share(keep, self.bytes().1)
    }
}

/// An input's part of that (or that of a mix's scene with a picture delay).
pub(super) struct KeptHere {
    all: Arc<AllKept>,
    now: Arc<AtomicUsize>,
    /// Which time there was more room it was last looked at for ([`AllKept::changed`]).
    more: AtomicU32,
    /// One of its pictures is being read at a time; and what those are read through that the
    /// thread they come on reads.
    reading: Mutex<()>,
    down: ReadBuffers,
    /// How many of its pictures were read into this memory for it, and how many couldn't be at
    /// the last look (from [`FAILS`] on: at the last that had any to read).
    brought_down: AtomicU64,
    stuck: AtomicU32,
    /// Since when it has kept more than it may, while it does.
    over: Mutex<Option<Instant>>,
    /// For how many frames it has shown the picture before, one read from the GPU waiting to go
    /// up again, and how many such frames there were.
    waited: AtomicU32,
    again: AtomicU64,
}

impl KeptHere {
    pub(super) fn new(all: Arc<AllKept>) -> KeptHere {
        let now = Arc::new(AtomicUsize::new(0));
        all.each.lock_ok().push(now.clone());
        KeptHere {
            all,
            now,
            more: AtomicU32::new(0),
            reading: Mutex::new(()),
            down: ReadBuffers::looking(),
            brought_down: AtomicU64::new(0),
            stuck: AtomicU32::new(0),
            over: Mutex::new(None),
            waited: AtomicU32::new(0),
            again: AtomicU64::new(0),
        }
    }

    /// Whether `f`, which its input is to show from the frame on that is made now, waits for a
    /// later one: it was read from the GPU, and there is no time in this one for it to go up
    /// again ([`LeftOver::goes_up`]). The input shows the one before once more, which is counted.
    /// By the frame clock.
    pub(super) fn waits(&self, f: &Frame) -> bool {
        let waited = self.waited.load(Ordering::Relaxed);
        let goes = !f.to_go_up() || self.all.left.goes_up(f.up_bytes(), waited);
        let waited = if goes { 0 } else { waited + 1 };
        self.waited.store(waited, Ordering::Relaxed);
        self.again.fetch_add(u64::from(!goes), Ordering::Relaxed);
        !goes
    }

    /// The frames that showed the picture before once more so far.
    pub(super) fn shown_again(&self) -> u64 {
        self.again.load(Ordering::Relaxed)
    }

    /// The most it may keep, bytes ([`SwitcherConfig::kept_gpu_mb`]).
    pub(super) fn most(&self) -> usize {
        self.all.limits.each()
    }

    /// The pictures read into this memory so far, and those that can't be.
    pub(super) fn counts(&self) -> (u64, u32) {
        let read = self.brought_down.load(Ordering::Relaxed);
        (read, self.stuck.load(Ordering::Relaxed))
    }

    /// Whether its pictures can't be read, as far as is known. Until one is read: with as few kept
    /// as may be there is none to try.
    fn cant_be_read(&self) -> bool {
        self.stuck.load(Ordering::Relaxed) as usize >= FAILS
    }

    /// It keeps `bytes` now.
    fn note(&self, bytes: usize) {
        let was = self.now.swap(bytes, Ordering::Relaxed);
        // (Less than it was: the sum wraps round to that much less.)
        let more = bytes.wrapping_sub(was);
        self.all.now.fetch_add(more, Ordering::Relaxed);
    }

    /// Whether it keeps more than it may, looked at `now`.
    fn note_over(&self, over: bool, now: Instant) {
        let mut since = self.over.lock_ok();
        *since = over.then(|| since.unwrap_or(now));
    }

    /// How long it has kept more than it may, while it does.
    pub(super) fn over_for(&self, now: Instant) -> Option<Duration> {
        let since = *self.over.lock_ok();
        since.map(|t| now.saturating_duration_since(t))
    }
}

impl Drop for KeptHere {
    fn drop(&mut self) {
        self.note(0);
    }
}

/// Pictures that are kept, and what is known of them.
#[derive(Clone, Copy)]
struct Keeps<'a> {
    store: &'a Mutex<PictureStore>,
    here: &'a KeptHere,
}

impl Keeps<'_> {
    /// What they take on the GPU now, each `size`; noted.
    fn bytes(&self, size: impl Fn(&Frame) -> usize) -> usize {
        let bytes = self.store.lock_ok().for_delay(size);
        self.here.note(bytes);
        bytes
    }

    /// Where they take well more than `most` bytes, so that the reading can't be keeping up, fewer
    /// are kept from now on, and no more than `most` of those there are. What they take then.
    /// (None are left out where they are to be kept whole, as long as they can be read.)
    fn fewer(&self, most: usize, size: impl Fn(&Frame) -> usize) -> usize {
        let bytes = self.bytes(&size);
        let whole = self.here.all.left.is_whole() && !self.here.cant_be_read();
        if whole || !well_past(bytes, most) {
            return bytes;
        }
        let back = self.here.all.left.back();
        let mut gone = Gone::new();
        let mut kept = self.store.lock_ok();
        kept.fewer(most, &size, back, &mut gone);
        drop(kept);
        self.bytes(&size)
    }
}

/// An input's.
fn keeps(slot: &Slot) -> Keeps<'_> {
    Keeps {
        store: &slot.pics.store,
        here: &slot.pics.on_gpu,
    }
}

/// The most each of several inputs may keep, so that those that would keep `each` bytes take no
/// more than `total` together: those that keep little keep it, the others the same.
fn share(mut each: Vec<usize>, total: usize) -> usize {
    each.sort_unstable();
    let mut left = total;
    for (i, bytes) in each.iter().enumerate() {
        let part = left / (each.len() - i);
        if *bytes > part {
            return part;
        }
        left -= bytes;
    }
    usize::MAX
}

/// Whether `bytes` are well more than `most`.
fn well_past(bytes: usize, most: usize) -> bool {
    bytes > most.saturating_add(most / OVER_PART)
}

/// How long a picture kept by any of `those` stays at most; and those that keep only one in so
/// many keep all again at once where there is room for that now, each within its part of what
/// all may take (`all`) by what each would need. Where nobody needs more than there is room for,
/// nothing has to be read: that begins anew too (`left`). Where there is more room than at the
/// last look all keep all again, and fewer only once that is too much; where they are to be kept
/// whole, in any case but while they can't be read.
fn all_again(
    those: &[Keeps<'_>],
    (all, left): (&AllKept, &LeftOver),
    size: impl Fn(&Frame) -> usize,
) {
    let (mut stay, mut thinned) = (Duration::ZERO, left.is_paused());
    let (more, whole) = (all.more.load(Ordering::Relaxed), left.is_whole());
    for k in those {
        let again = k.here.more.swap(more, Ordering::Relaxed) != more;
        let mut kept = k.store.lock_ok();
        if again || (whole && !k.here.cant_be_read()) {
            kept.keep_all();
        }
        stay = stay.max(kept.longest_stay());
        thinned |= kept.is_thinned();
    }
    left.stays(stay);
    if !thinned {
        return;
    }
    let need = |k: &Keeps<'_>| k.store.lock_ok().need(&size);
    let needs: Vec<Option<(usize, usize)>> = those.iter().map(need).collect();
    let of = |(k, need): (&Keeps<'_>, &Option<(usize, usize)>)| {
        let now = || k.here.now.load(Ordering::Relaxed);
        need.map_or_else(now, |n| n.1).min(k.here.most())
    };
    let part = share(those.iter().zip(&needs).map(of).collect(), all.bytes().1);
    let mut fit = true;
    for (k, need) in those.iter().zip(&needs) {
        let may = part.min(k.here.most());
        let Some(need) = *need else {
            fit &= !k.store.lock_ok().is_thinned();
            continue;
        };
        fit &= need.1 <= may;
        k.store.lock_ok().may_take(need, may);
    }
    if fit {
        left.anew();
    }
}

/// A picture read into this memory, and how long that took; `None`: it wasn't begun, the GPU had
/// other work until too late in the turn.
type Down = Option<(Result<Frame, String>, Duration)>;

/// Picture `f` read into this memory through `down`, once the GPU is done with all it has to do,
/// so that no frame waits for it there; if that is before `until`. `begins` is told when.
fn bring(f: &Frame, until: Instant, down: &ReadBuffers, begins: impl FnOnce(Instant)) -> Down {
    use idn_open_protocol::gpu::{LOOK_EVERY, look_until, submission_done};
    if let Some(g) = &f.gpu {
        let from = Instant::now();
        let free = || submission_done(&g.hand.device, &None);
        let limit = until.saturating_duration_since(from);
        if !look_until(
            limit,
            LOOK_EVERY,
            || from.elapsed(),
            std::thread::sleep,
            free,
        ) {
            return None;
        }
    }
    if Instant::now() >= until {
        return None;
    }
    Some(bring_now(f, down, begins))
}

/// Picture `f` read into this memory through `down` at once, whatever else the GPU has to do.
fn bring_now(
    f: &Frame,
    down: &ReadBuffers,
    begins: impl FnOnce(Instant),
) -> (Result<Frame, String>, Duration) {
    let from = Instant::now();
    begins(from);
    let read = f.brought_down(down);
    (read, from.elapsed())
}

/// The thread.
pub(super) fn read_down(sh: &Arc<Shared>) {
    // The device whose memory was asked for last.
    let mut card = None;
    // What they are read through.
    let down = ReadBuffers::looking();
    while !sh.stop.load(Ordering::Relaxed) {
        let all = &sh.comp.kept_on_gpu;
        let device = (sh.comp.gpu_hand.lock_ok().as_ref()).map(|h| h.device.clone());
        if let Some(device) = device {
            let key = idn_open_protocol::gpu::device_key(&device);
            if card != Some(key) {
                card = Some(key);
                let bytes = crate::gpu::memory_of(&device);
                all.changed(all.limits.on_card(bytes));
            }
        }
        let over = {
            let slots: Vec<Arc<Slot>> = sh.inputs.lock_ok().values().cloned().collect();
            let mixes = all.of_mixes();
            let mut those: Vec<Keeps<'_>> = slots.iter().map(|s| keeps(s)).collect();
            those.extend(mixes.iter().map(|m| Keeps {
                store: &m.store,
                here: &m.on_gpu,
            }));
            let whole = all.left.is_whole();
            let read = |f: &Frame, until| match whole {
                true => Some(bring_now(f, &down, |now| all.left.begins(now))),
                false => bring(f, until, &down, |now| all.left.begins(now)),
            };
            let now = Instant::now();
            let over = look(&those, (all, &all.left), now, Frame::bytes_on_gpu, read);
            those.iter().for_each(|k| k.here.down.let_go_unused());
            over
        };
        down.let_go_unused();
        all.left.wait(over, LOOKS);
    }
}

/// One look at all of `those`, `now`: the newest kept pictures of each past what it may keep
/// read into this memory by `read` (told until when it may begin), `size` being what one takes
/// on the GPU, as far as the program's frames leave time for it (`left`); one that still keeps
/// well more than it may keeps fewer. Whether any input still keeps more than it may.
fn look(
    those: &[Keeps<'_>],
    (all, left): (&AllKept, &LeftOver),
    now: Instant,
    size: impl Fn(&Frame) -> usize,
    read: impl Fn(&Frame, Instant) -> Down,
) -> bool {
    all_again(those, (all, left), &size);
    let mut keep: Vec<(usize, Keeps<'_>)> = those.iter().map(|k| (k.bytes(&size), *k)).collect();
    keep.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    let part = all.part();
    let (mut at, mut over) = (now, false);
    for (_, k) in keep {
        let may = part.min(k.here.most());
        at += bring_down(k, (may, AT_A_TURN), (left, at), &size, &read);
        let still = k.fewer(may, &size) > may;
        k.here.note_over(still, now);
        over |= still;
    }
    over
}

/// A picture of `slot` came: where what is kept on the GPU is well past a limit, the input's own
/// or that of all, so that the thread can't be keeping up, the input keeps fewer ([`look`]).
/// Nothing is read here: whoever brings a picture waits for no other. (Where they are kept whole
/// some are, and it does.) Past the limit of all that is down to its part, as the thread shares it
/// out: an input that keeps little keeps it.
pub(super) fn room_for_more(slot: &Slot) {
    let Some(most) = make_room(slot, Frame::bytes_on_gpu) else {
        return;
    };
    let here = &slot.pics.on_gpu;
    let begins = |now| here.all.left.begins(now);
    read_here(slot, most, Frame::bytes_on_gpu, |f, _| {
        Some(bring_now(f, &here.down, begins))
    });
}

/// Where the pictures are kept whole: what of `slot`'s is past `most` bytes read by `read` on this
/// thread, a few.
fn read_here(
    slot: &Slot,
    most: usize,
    size: impl Fn(&Frame) -> usize,
    read: impl Fn(&Frame, Instant) -> Down,
) {
    let k = keeps(slot);
    // (A GPU that failed: each try may take a while.)
    if k.here.cant_be_read() {
        return;
    }
    let now = (&k.here.all.left, Instant::now());
    bring_down(k, (most, AT_AN_ARRIVAL), now, &size, read);
    k.bytes(&size);
}

/// Keeps fewer where that is so. The most it may keep, where it is well past that and all are
/// kept whole: the rest is to be read.
fn make_room(slot: &Slot, size: impl Fn(&Frame) -> usize) -> Option<usize> {
    let k = keeps(slot);
    let (kept, here) = (k.bytes(&size), k.here);
    if kept == 0 {
        return None;
    }
    let (all, total) = here.all.bytes();
    let own = here.most();
    if kept > own || all > total {
        here.all.left.ask();
    }
    let most = match well_past(all, total) {
        true => here.all.part().min(own),
        false => own,
    };
    let left = k.fewer(most, &size);
    (here.all.left.is_whole() && well_past(left, most)).then_some(most)
}

/// The newest pictures `k` keeps past `most` bytes, `turn` of them at most, read into this
/// memory by `read`, `size` being what one takes on the GPU, for as long as the program's frames
/// leave time for it (`left`), from `now` on. How long that took.
fn bring_down(
    k: Keeps<'_>,
    (most, turn): (usize, usize),
    (left, now): (&LeftOver, Instant),
    size: impl Fn(&Frame) -> usize,
    read: impl Fn(&Frame, Instant) -> Down,
) -> Duration {
    let mut stay: Vec<Arc<Frame>> = Vec::new();
    let (mut done, mut spent) = (0, Duration::ZERO);
    while done < turn && stay.len() < FAILS {
        // (Kept whole, two threads read.)
        let _one = k.here.reading.lock_ok();
        let next = k.store.lock_ok().over(most, &size, &stay);
        let Some(pic) = next else {
            // (All that are left can be, or none has to be. Without one to try nothing new is
            // known of those that can't be.)
            let tried = done > 0 || !stay.is_empty();
            let keeps = k.here.now.load(Ordering::Relaxed) > 0;
            if tried || !keeps || !k.here.cant_be_read() {
                k.here.stuck.store(stay.len() as u32, Ordering::Relaxed);
            }
            break;
        };
        let Some(until) = left.may(now + spent) else {
            break;
        };
        // (With the store let go: this takes a moment.)
        let Some((read, took)) = read(&pic, until) else {
            break;
        };
        left.took(took);
        spent += took;
        match read {
            Ok(here) => {
                let mut gone = Gone::new();
                let mut kept = k.store.lock_ok();
                kept.change(&pic, Some(&Arc::new(here)), &mut gone);
                drop(kept);
                done += 1;
                k.here.stuck.store(stay.len() as u32, Ordering::Relaxed);
            }
            Err(_) => {
                // (The first that fails again doesn't make it fewer than were known.)
                stay.push(pic);
                (k.here.stuck).fetch_max(stay.len() as u32, Ordering::Relaxed);
            }
        }
    }
    (k.here.brought_down).fetch_add(done as u64, Ordering::Relaxed);
    spent
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;
    /// Nothing that was read goes up again in a turn.
    const NONE_UP: Option<Duration> = Some(Duration::ZERO);

    /// As the switchers here run: 30 frames a second, a quarter of each for reading at most. (Not
    /// the switcher's own, which its frame clock goes on telling of its turns.)
    fn left_over() -> LeftOver {
        LeftOver::of(&SwitcherConfig {
            kept_gpu_read: Some(25),
            ..Default::default()
        })
    }

    /// Reads that take no time.
    fn at_once(read: impl Fn(&Frame) -> Result<Frame, String>) -> impl Fn(&Frame, Instant) -> Down {
        move |f, _| Some((read(f), Duration::ZERO))
    }

    /// Of a long delay's pictures only so many stay on the GPU (here: those 32 wide); the others
    /// are here, in their places: the delay input shows each once, in order, and no delay is cut.
    /// One that can't be read stays, is counted while it is past what may stay, and holds up none
    /// beside it.
    #[test]
    fn a_long_delay_leaves_the_gpu() {
        let (_sw, inputs, ids) = taken_out("ReadDown", (320, 180), |sw| {
            let camera = sw.add_input("Camera", Source::Feed).unwrap();
            let late = Source::Delay {
                input: camera,
                by_ms: 2000,
            };
            vec![camera, sw.add_input("Late", late).unwrap()]
        });
        let (camera, late) = (&inputs[&ids[0]], ids[1]);
        let there = |f: &Frame| if f.width == 32 { 60 << 20 } else { 0 };
        let grey = |w: usize, y: u8| Frame::solid(w, 16, Ycc(y, 128, 128));
        let bad = 100u8;
        let read = at_once(|f: &Frame| match f.y()[0] {
            y if y == bad => Err("no".to_owned()),
            y => Ok(grey(16, y)),
        });
        let left = left_over();
        let period = MS(40);
        let frames = Instant::now() + Duration::from_secs(3600);
        for k in 0..200u32 {
            let due = frames + period * k;
            let f = Arc::new(grey(32, 20 + k as u8));
            let new = New::plain(Some(f.clone()), Some(f), due - MS(10));
            put(camera, new, due - MS(10), &mut Gone::new());
            let pics = Pictures::pick(&inputs, due, period);
            let all = (&*camera.pics.on_gpu.all, &left);
            left.turn(due, Duration::ZERO, 0, NONE_UP);
            look(&[keeps(camera)], all, due, there, &read);
            let shown = pics.picture(late).map(|p| p.y()[0]);
            assert_eq!(shown, k.checked_sub(50).map(|n| 20 + n as u8), "frame {k}");
            let kept = camera.pics.store.lock_ok();
            assert!(kept.beside(there) <= 512 << 20, "frame {k}");
            drop(kept);
            // (Kept from the frame after the one that showed it.)
            let stuck = camera.pics.on_gpu.counts().1;
            assert_eq!(stuck, u32::from(k == 81), "frame {k}");
        }
        assert!(cut_by(camera).is_none() && camera.pics.on_gpu.counts().0 > 150);
        assert_eq!(camera.pics.store.lock_ok().one_in(), (1, 0));
    }

    /// A switcher's `n` cameras, each with a delay input of 2 s, taken out of it; pictures 32
    /// wide are 60 MiB "on the GPU".
    fn cameras(name: &str, n: usize) -> (Switcher, BTreeMap<u32, Arc<Slot>>, Vec<[u32; 2]>) {
        let (sw, inputs, ids) = taken_out(name, (320, 180), |sw| {
            let add = |k: usize| {
                let camera = sw.add_input(&format!("Camera {k}"), Source::Feed).unwrap();
                let late = Source::Delay {
                    input: camera,
                    by_ms: 2000,
                };
                [camera, sw.add_input(&format!("Late {k}"), late).unwrap()]
            };
            (0..n).flat_map(add).collect()
        });
        (sw, inputs, ids.as_chunks::<2>().0.to_vec())
    }

    const ONE: usize = 60 << 20;

    fn there(f: &Frame) -> usize {
        if f.width == 32 { ONE } else { 0 }
    }

    fn down(f: &Frame) -> Result<Frame, String> {
        Ok(Frame::solid(16, 16, Ycc(f.y()[0], 128, 128)))
    }

    /// Picture `k` that comes to `slot` for the frame at `due`; what is done with is let go.
    fn one_comes(slot: &Slot, due: Instant, k: u32) {
        let f = Arc::new(Frame::solid(32, 16, Ycc(20 + (k % 200) as u8, 128, 128)));
        let at = due - MS(10);
        let mut gone = Gone::new();
        let new = New::plain(Some(f.clone()), Some(f), at);
        put(slot, new, at, &mut gone);
        slot.pics.store.lock_ok().let_go(usize::MAX, &mut gone);
    }

    fn on_gpu(slot: &Slot) -> usize {
        slot.pics.store.lock_ok().beside(there)
    }

    /// The pictures a delay input shows, one after the other: how many came between each and the
    /// one before, and that one itself.
    #[derive(Default)]
    struct Steps(Option<u8>, Vec<u32>);

    impl Steps {
        /// Whether `pic` is another one than before.
        fn see(&mut self, pic: &Frame) -> bool {
            let y = pic.y()[0];
            let was = self.0.replace(y).unwrap_or(y);
            if was != y {
                // (Back by one is on by 199.)
                let step = (u32::from(y) + 200 - u32::from(was)) % 200;
                assert!(step < 100, "never back");
                self.1.push(step);
            }
            was != y
        }
    }

    /// Six inputs, each within what one may keep, take no more than all may together, and the
    /// same each; none is said to keep too much, as the thread keeps up.
    #[test]
    fn many_delays_together_leave_the_gpu() {
        let (_sw, inputs, ids) = cameras("ReadDownAll", 6);
        let cameras: Vec<&Arc<Slot>> = ids.iter().map(|[id, _]| &inputs[id]).collect();
        let all = &cameras[0].pics.on_gpu.all;
        let total = all.bytes().1;
        assert_eq!(total, 1024 << 20);
        let those: Vec<Keeps<'_>> = cameras.iter().map(|c| keeps(c)).collect();
        // (Each alone would keep eight, 480 MiB.)
        assert!(6 * 8 * ONE > 2 * total);
        let left = left_over();
        let frames = Instant::now() + Duration::from_secs(3600);
        for k in 0..45u32 {
            let due = frames + MS(40) * k;
            cameras.iter().for_each(|c| one_comes(c, due, k));
            Pictures::pick(&inputs, due, MS(40));
            left.turn(due, Duration::ZERO, 0, NONE_UP);
            look(&those, (all, &left), due, there, at_once(down));
            let kept: Vec<usize> = cameras.iter().map(|c| on_gpu(c)).collect();
            assert!(kept.iter().sum::<usize>() <= total, "frame {k}: {kept:?}");
            assert_eq!(all.bytes().0, kept.iter().sum::<usize>(), "frame {k}");
            assert!(kept.iter().all(|n| *n == kept[0]), "frame {k}: {kept:?}");
            let over = |c: &&Arc<Slot>| c.pics.on_gpu.over_for(due).is_some();
            assert!(!cameras.iter().any(over), "frame {k}");
        }
        assert_eq!(on_gpu(cameras[0]), 2 * ONE);
    }

    /// Two cameras whose delays need far more than may stay on the GPU, a picture taking 14 ms to
    /// be read and 6 to go up again with the frame that shows it: reading takes no more than its
    /// part of the frames, whatever is asked for (two pictures a frame would take 28 ms of 33), the
    /// frames stay on time and the GPU's memory within the limit. The delay inputs pay: they show
    /// fewer pictures, never one before the last, and it is counted.
    #[test]
    fn the_programs_frames_come_first() {
        let (_sw, inputs, ids) = cameras("ReadDownFirst", 2);
        let period = Duration::from_nanos(33_333_333);
        let (n, most) = (900u32, 512 << 20);
        let left = left_over();
        let mut steps = [Steps::default(), Steps::default()];
        let frames = Instant::now() + Duration::from_secs(3600);
        for k in 0..n {
            let due = frames + period * k;
            for [id, _] in &ids {
                one_comes(&inputs[id], due, k);
                make_room(&inputs[id], there);
                let kept = on_gpu(&inputs[id]);
                assert!(kept <= most + most / OVER_PART, "frame {k}: {kept}");
            }
            let pics = Pictures::pick(&inputs, due, period);
            let (mut frame, mut up) = (MS(20), Duration::ZERO);
            for ([_, late], steps) in ids.iter().zip(&mut steps) {
                let Some(pic) = pics.picture(*late) else {
                    continue;
                };
                if steps.see(&pic) && there(&pic) == 0 {
                    frame += MS(6);
                    up += MS(6);
                }
            }
            assert!(frame <= period, "frame {k}: {frame:?}");
            let end = due + frame;
            left.turn(end, frame, 0, Some(up));
            let those: Vec<Keeps<'_>> = ids.iter().map(|[id, _]| keeps(&inputs[id])).collect();
            let all = (&*inputs[&ids[0][0]].pics.on_gpu.all, &left);
            look(&those, all, end, there, |f, _| Some((down(f), MS(14))));
        }
        let read: u64 = (ids.iter())
            .map(|[id, _]| inputs[id].pics.on_gpu.counts().0)
            .sum();
        assert!(read > 50, "{read}: what there is time for is read");
        assert!(MS(14) * read as u32 <= period * n / 4, "{read}");
        for ([id, _], steps) in ids.iter().zip(&steps) {
            let (one_in, out) = inputs[id].pics.store.lock_ok().one_in();
            assert!((2..=8).contains(&one_in) && out > 400, "{one_in}, {out}");
            // (Of 30 a second the eight there is room for in 2 s alone would be four.)
            let shown = steps.1.len();
            assert!((130..500).contains(&shown), "{shown}");
        }
    }

    /// A frame every second that is a little too long for reasons of its own, a picture having been
    /// read in the time the one before left over: reading goes on, and all pictures are kept.
    #[test]
    fn a_frame_too_long_for_something_else_thins_nothing() {
        let (_sw, inputs, ids) = cameras("ReadDownOther", 1);
        let (camera, late) = (&inputs[&ids[0][0]], ids[0][1]);
        let all = &camera.pics.on_gpu.all;
        let left = left_over();
        let period = Duration::from_nanos(33_333_333);
        let frames = Instant::now() + Duration::from_secs(3600);
        let mut count = 0;
        for k in 0..600u32 {
            let due = frames + period * k;
            one_comes(camera, due, k);
            make_room(camera, there);
            let pics = Pictures::pick(&inputs, due, period);
            let here = pics.picture(late).is_some_and(|pic| there(&pic) == 0);
            let up = if here { MS(1) } else { Duration::ZERO };
            let long = k % 30 == 29;
            count += u64::from(long);
            let frame = if long { MS(35) } else { MS(20) } + up;
            let end = due + frame;
            left.turn(end, frame, count, Some(up));
            look(&[keeps(camera)], (all, &left), end, there, |f, _| {
                left.begins(end);
                Some((down(f), MS(2)))
            });
            assert!(!left.is_paused(), "frame {k}");
            assert_eq!(camera.pics.store.lock_ok().one_in(), (1, 0), "frame {k}");
        }
        assert!(camera.pics.on_gpu.counts().0 > 400);
    }

    /// Frames that leave no time at all, and pictures that come faster than one thread reads them:
    /// kept whole, the delay input shows every one, and the thread they come on reads what is well
    /// past the limit, which holds. Not whole any more, fewer are kept; and whole again, all.
    #[test]
    fn kept_whole_every_picture_is_shown() {
        let (sw, inputs, ids) = cameras("ReadDownWhole", 1);
        let (camera, late) = (&inputs[&ids[0][0]], ids[0][1]);
        let all = camera.pics.on_gpu.all.clone();
        let whole = |on: bool| DelayMemory {
            whole: Some(on),
            ..Default::default()
        };
        let set = |on: bool| {
            sw.set_delay_memory(whole(on)).unwrap();
            assert_eq!(all.left.is_whole(), on);
        };
        let most = 512 << 20;
        let period = Duration::from_nanos(33_333_333);
        let frames = Instant::now() + Duration::from_secs(3600);
        let mut steps = Steps::default();
        let mut comes = |k: u32| {
            let due = frames + period * k;
            one_comes(camera, due, k);
            if let Some(most) = make_room(camera, there) {
                assert!(all.left.is_whole());
                read_here(camera, most, there, |f, _| Some((down(f), MS(40))));
            }
            let kept = on_gpu(camera);
            assert!(kept <= most + most / OVER_PART, "picture {k}: {kept}");
            let pics = Pictures::pick(&inputs, due, period);
            if let Some(pic) = pics.picture(late) {
                steps.see(&pic);
            }
            let one_in = camera.pics.store.lock_ok().one_in().0;
            (one_in, steps.1.len())
        };
        set(true);
        let mut shown = 0;
        for k in 0..300u32 {
            let (one_in, n) = comes(k);
            assert_eq!(one_in, 1, "picture {k}");
            shown = n;
        }
        // (Of the first 60 none is late yet.)
        assert_eq!(shown, 300 - 61);
        assert!(camera.pics.on_gpu.counts().0 > 200);
        set(false);
        let from = (300..400).find(|k| comes(*k).0 > 1).expect("fewer") + 1;
        set(true);
        let those = [keeps(camera)];
        look(&those, (&all, &all.left), frames, there, at_once(down));
        // (Said until the last of those kept then has been shown.)
        (from..from + 70).for_each(|k| _ = comes(k));
        let before = comes(from + 70).1;
        let then = from + 71..from + 100;
        let (one_in, n) = then.map(&mut comes).last().expect("some");
        assert_eq!((one_in, n - before), (1, 29));
    }

    /// Kept whole, and none of them can be read from a GPU that otherwise goes on: what is there
    /// stops growing a little past the limit, the delay shows fewer pictures, and the state says
    /// that they can't be read. Once they can be, all are kept again.
    #[test]
    fn kept_whole_the_limit_holds_where_none_can_be_read() {
        let (sw, inputs, ids) = cameras("ReadDownFails", 1);
        let camera = &inputs[&ids[0][0]];
        let all = camera.pics.on_gpu.all.clone();
        sw.set_delay_memory(DelayMemory {
            whole: Some(true),
            ..Default::default()
        })
        .unwrap();
        let most = 512 << 20;
        let frames = Instant::now() + Duration::from_secs(3600);
        let comes = |k: u32, readable: bool| {
            let due = frames + MS(40) * k;
            let read = move |f: &Frame| match readable {
                true => down(f),
                false => Err("no".to_owned()),
            };
            one_comes(camera, due, k);
            if let Some(most) = make_room(camera, there) {
                read_here(camera, most, there, at_once(read));
            }
            let kept = on_gpu(camera);
            assert!(kept <= most + most / OVER_PART, "picture {k}: {kept}");
            Pictures::pick(&inputs, due, MS(40));
            let of = (&*all, &all.left);
            look(&[keeps(camera)], of, due, there, at_once(read));
            camera.pics.store.lock_ok().one_in().0
        };
        for k in 0..300 {
            let one_in = comes(k, false);
            // (A delay of 50 pictures, and room for eight.)
            assert!(k < 50 || one_in > 1, "picture {k}");
        }
        assert!(all.left.is_whole());
        assert_eq!(camera.pics.on_gpu.counts(), (0, FAILS as u32));
        let again = (300..20_000).find(|k| comes(*k, true) == 1);
        assert!(again.is_some(), "all of them again");
        let (read, stuck) = camera.pics.on_gpu.counts();
        assert!(read > 0 && stuck == 0, "{read}, {stuck}");
    }

    /// The limits set while it runs: a lower one is kept to at once, with fewer pictures; with a
    /// higher one all are kept again from the next look on, long before the way back would, and
    /// fewer only once that is too much too.
    #[test]
    fn limits_set_while_it_runs_hold_at_once() {
        let (sw, inputs, ids) = cameras("ReadDownSet", 1);
        let camera = &inputs[&ids[0][0]];
        let all = camera.pics.on_gpu.all.clone();
        let set = |gpu_mb: u32| {
            sw.set_delay_memory(DelayMemory {
                gpu_mb: Some(gpu_mb),
                gpu_total_mb: Some(gpu_mb),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(camera.pics.on_gpu.most(), (gpu_mb as usize) << 20);
            assert_eq!(all.bytes().1, (gpu_mb as usize) << 20);
        };
        let left = left_over();
        let frames = Instant::now() + Duration::from_secs(3600);
        // (Nothing can be read: the GPU has other work.)
        let comes = |k: u32| {
            let due = frames + MS(40) * k;
            one_comes(camera, due, k);
            Pictures::pick(&inputs, due, MS(40));
            left.turn(due, Duration::ZERO, 0, NONE_UP);
            look(&[keeps(camera)], (&all, &left), due, there, |_, _| None);
            camera.pics.store.lock_ok().one_in().0
        };
        let thinned = || camera.pics.store.lock_ok().is_thinned();
        // (A picture of 60 MiB, 25 a second, for 2 s: 3000 MiB.)
        set(1200);
        (0..100).for_each(|k| _ = comes(k));
        assert!(thinned() && on_gpu(camera) > 600 << 20);
        set(300);
        comes(100);
        assert!(on_gpu(camera) <= 375 << 20);
        set(1500);
        comes(101);
        assert!(!thinned());
        assert!((102..200).any(|k| comes(k) > 1 && thinned()));
        set(4000);
        comes(200);
        assert!(!thinned());
        assert_eq!((201..360).map(comes).last(), Some(1));
        assert!(!thinned() && on_gpu(camera) > 2800 << 20);
    }

    /// A mix's scene with a picture delay that is kept whole, and can't be read as fast as its
    /// pictures come: the state has it, with the mix it is of and for how long it has been too
    /// much; no more once the mix doesn't show it.
    #[test]
    fn a_mixs_scene_past_the_limit_is_said() {
        let cfg = SwitcherConfig {
            delays_whole: true,
            ..Default::default()
        };
        let limits = Arc::new(KeptLimits::of(&cfg));
        let all = Arc::new(AllKept::new(limits, LeftOver::of(&cfg)));
        let scene = Arc::new(MixStore {
            of: (3, 7),
            store: Mutex::default(),
            on_gpu: KeptHere::new(all.clone()),
        });
        all.with(&scene);
        let f = Arc::new(Frame::solid(32, 16, Ycc::WHITE));
        let frames = Instant::now() + Duration::from_secs(3600);
        let mut gone = Gone::new();
        let mut over = Vec::new();
        for k in 0..12u32 {
            let frame = (frames + MS(40) * k, MS(40));
            let mut kept = scene.store.lock_ok();
            let new = New::for_frame(Some(f.clone()), Some(f.clone()), frame);
            kept.put(new, frame.0, MS(2000), usize::MAX, &mut gone);
            kept.pick(frame, Vec::new(), MS(2000), &mut gone);
            drop(kept);
            let k = Keeps {
                store: &scene.store,
                here: &scene.on_gpu,
            };
            look(&[k], (&all, &all.left), Instant::now(), there, |_, _| None);
            let of = api_state::mixes_kept(&all);
            assert_eq!(of.len(), 1);
            assert_eq!((of[0].mix, of[0].scene, of[0].one_in), (3, 7, 1));
            over.push(of[0].over_s.is_some());
        }
        // (512 MiB are eight of them.)
        let want: Vec<bool> = (1..=12).map(|n| n > 8).collect();
        assert_eq!(over, want);
        drop(scene);
        assert!(api_state::mixes_kept(&all).is_empty());
    }

    /// No time at all for reading, and pictures that come fast: what is on the GPU stops growing a
    /// little past the limit, on the thread they come on, where nothing is read. The delay input
    /// shows as many as there is room for, spread evenly; once there is time again it has more,
    /// then all.
    #[test]
    fn pictures_faster_than_can_be_read_are_fewer() {
        let (_sw, inputs, ids) = cameras("ReadDownFast", 1);
        let (camera, late) = (&inputs[&ids[0][0]], ids[0][1]);
        let most = 512 << 20;
        let all = &camera.pics.on_gpu.all;
        let left = left_over();
        let frames = Instant::now() + Duration::from_secs(3600);
        let mut steps = Steps::default();
        let mut comes = |k: u32| {
            let due = frames + MS(10) * k;
            one_comes(camera, due, k);
            let pics = Pictures::pick(&inputs, due, MS(10));
            make_room(camera, there);
            let kept = on_gpu(camera);
            assert!(kept <= most + most / OVER_PART, "picture {k}: {kept}");
            if let Some(pic) = pics.picture(late) {
                steps.see(&pic);
            }
            (due, steps.1.len())
        };
        let mut shown = 0;
        for k in 0..1000u32 {
            let (due, n) = comes(k);
            // (A GPU with other work for all of the turn: nothing is read either.)
            left.turn(due, Duration::ZERO, 0, NONE_UP);
            look(&[keeps(camera)], (all, &left), due, there, |_, _| None);
            if k == 500 {
                shown = n;
            } else if k == 999 {
                // Eight in 2 s, 200 pictures: one in 25.
                assert!((14..=30).contains(&(n - shown)), "{}", n - shown);
            }
        }
        let (one_in, out) = camera.pics.store.lock_ok().one_in();
        assert!((15..=30).contains(&one_in) && out > 900, "{one_in}, {out}");
        assert_eq!(camera.pics.on_gpu.counts(), (0, 0));
        assert!(cut_by(camera).is_none());
        // Time again: one step after the other (each at least 300 frames: 10 s of 30).
        for k in 1000..20_000u32 {
            let (due, _) = comes(k);
            left.turn(due, Duration::ZERO, 0, NONE_UP);
            look(&[keeps(camera)], (all, &left), due, there, at_once(down));
        }
        assert_eq!(camera.pics.store.lock_ok().one_in().0, 1);
        assert!(steps.1.iter().rev().take(200).all(|step| *step == 1));
        // An input that is gone takes its part with it.
        assert!(all.bytes().0 > 0);
        let all = all.clone();
        drop(inputs);
        assert_eq!(all.bytes().0, 0);
    }

    /// While all inputs together keep far too much, one that nobody has got to yet most of it, a
    /// picture that comes to an input that keeps little takes none from that input: both it keeps
    /// stay. One that keeps more than its part keeps fewer.
    #[test]
    fn an_input_within_its_part_is_left_alone() {
        let (_sw, inputs, ids) = cameras("ReadDownPart", 3);
        let of = |k: usize| &inputs[&ids[k][0]];
        let (full, little, much) = (of(0), of(1), of(2));
        let all = &full.pics.on_gpu.all;
        let frames = Instant::now() + Duration::from_secs(3600);
        for k in 0..30u32 {
            let due = frames + MS(40) * k;
            one_comes(full, due, k);
            keeps(full).bytes(there);
            if k >= 27 {
                one_comes(little, due, k);
                let (now, most) = all.bytes();
                assert!(well_past(now, most), "frame {k}");
                make_room(little, there);
                // (The one shown isn't counted.)
                assert_eq!(on_gpu(little), (k as usize - 27) * ONE, "frame {k}");
            }
            if k >= 10 {
                one_comes(much, due, k);
                make_room(much, there);
            }
            Pictures::pick(&inputs, due, MS(40));
        }
        assert_eq!(on_gpu(full), 29 * ONE);
        assert_eq!(little.pics.store.lock_ok().one_in(), (1, 0));
        assert!(much.pics.store.lock_ok().one_in().0 > 1);
        // (Of 1024 MiB the little one's 120, and half of the rest for each of the others; a
        // quarter more at most.)
        assert!(on_gpu(much) <= 10 * ONE);
    }

    /// Pictures that were read from the GPU, and go up again in 6 ms of a frame of 33: shown each
    /// in its frame while the frames leave 19 ms beside that; while they leave 3, the delay input
    /// shows the picture before once more, for half a second at a time, and that is counted; once
    /// there is time again each is shown. None waits for an input that isn't in use.
    #[test]
    fn one_that_was_read_waits_for_a_frame_with_time() {
        let (sw, inputs, ids) = cameras("ReadDownUp", 1);
        let (camera, late) = (&inputs[&ids[0][0]], &inputs[&ids[0][1]]);
        // (Its frame clock says no more what its own frames leave over.)
        drop(sw);
        let here = &late.pics.on_gpu;
        let period = Duration::from_nanos(33_333_333);
        let frames = Instant::now() + Duration::from_secs(3600);
        let mut steps = Steps::default();
        let mut new = Vec::new();
        for k in 0..260u32 {
            let due = frames + period * k;
            let f = Frame::solid(32, 16, Ycc(20 + (k % 200) as u8, 128, 128));
            let (f, at) = (Arc::new(f.into_brought()), due - MS(10));
            let mut gone = Gone::new();
            let came = New::plain(Some(f.clone()), Some(f), at);
            put(camera, came, at, &mut gone);
            camera.pics.store.lock_ok().let_go(usize::MAX, &mut gone);
            *late.link.used_at.lock_ok() = (k < 220).then(Instant::now);
            let pics = Pictures::pick(&inputs, due, period);
            let goes = pics.picture(late.id).is_some_and(|pic| steps.see(&pic));
            new.push(goes);
            let own = match k {
                100..150 | 220.. => MS(30),
                _ => MS(14),
            };
            let up = if goes && k < 220 { MS(6) } else { MS(0) };
            here.all.left.turn(due, own + up, 0, Some(up));
        }
        let shown = |of: std::ops::Range<usize>| new[of].iter().filter(|new| **new).count();
        assert_eq!(shown(65..100), 35);
        assert!((2..=4).contains(&shown(105..150)), "{}", shown(105..150));
        assert_eq!(shown(160..220), 60);
        assert_eq!(shown(225..260), 35, "not in use");
        let again = here.shown_again();
        assert!((45..=58).contains(&again), "{again}");
    }

    /// None is begun once it is too late in the turn, whatever it waited for until then.
    #[test]
    fn none_is_begun_too_late() {
        let (f, down) = (Frame::solid(32, 16, Ycc::WHITE), ReadBuffers::looking());
        let begun = AtomicU32::new(0);
        let begins = |_| {
            begun.fetch_add(1, Ordering::Relaxed);
        };
        let now = Instant::now();
        assert!(bring(&f, now, &down, begins).is_none());
        assert_eq!(begun.load(Ordering::Relaxed), 0);
        let (read, _) = bring(&f, now + MS(60_000), &down, begins).expect("in time");
        assert!(read.expect("read").to_go_up());
        assert_eq!(begun.load(Ordering::Relaxed), 1);
    }

    /// How the total is shared out: those that keep little keep it.
    #[test]
    fn the_total_and_its_parts() {
        assert_eq!(share(vec![100, 200, 300], 600), usize::MAX);
        assert_eq!(share(vec![300, 100, 300], 500), 200);
        assert_eq!(share(vec![300, 300, 300], 90), 30);
        assert_eq!(share(Vec::new(), 0), usize::MAX);
    }
}
