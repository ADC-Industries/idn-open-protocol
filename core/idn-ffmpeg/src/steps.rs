//! Whether what plays gets on: each thread that plays something says every step it is done
//! with, so that whoever looks ([`Watch`]) tells one that hangs in a decoder or a graphics
//! driver from one that waits for its file, and from one that has nothing to do (that one
//! still goes round).
//!
//! A thread in a read says which places of its file it reaches ([`reaches`]): one long read that
//! goes through a whole file gets on, one that goes round over the same places doesn't.
//!
//! What a thread says goes to its own entry, found through the thread: a thread that never
//! [entered](enter) says nothing, and nothing is made of it.

use idn_common::sync::LockOk as _;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a thread does now.
const WORKS: u8 = 0;
/// In a read of its file, or opening it: its disk, share, server or sender may take long.
const READS: u8 = 1;
/// It waits for something with a limit of its own.
const RESTS: u8 = 2;

/// Places of a file this near each other are one, in bytes.
const NEAR: i64 = 256 << 10;
/// Room for so many places is kept from one read to the next.
const PLACES_KEPT: usize = 1 << 10;

/// Pieces of a playlist's files that count in one read: at 32 KiB each, 64 GiB.
const PIECES_MOST: u64 = 2 << 20;

struct Entry {
    number: u64,
    steps: AtomicU64,
    /// The places its reads reached, each once a read.
    reached: AtomicU64,
    does: AtomicU8,
    /// It ended by a panic.
    died: AtomicBool,
    /// Set once it isn't wanted any more: how it ends is nobody's concern.
    stop: Arc<AtomicBool>,
    /// What says how long it has computed, where the system does.
    computed: Option<Computed>,
}

static ALL: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());

thread_local! {
    static MINE: RefCell<Option<Arc<Entry>>> = const { RefCell::new(None) };
    /// The places the read under way has reached.
    static PLACES: RefCell<HashSet<i64>> = RefCell::default();
    /// The pieces it has read of files whose places aren't known.
    static PIECES: Cell<u64> = const { Cell::new(0) };
}

/// This thread plays, until what comes back is dropped; `stop` is the flag that ends it. (To
/// be dropped last: what the thread still does then counts.)
pub(crate) struct Entered(Arc<Entry>);

/// See [`Entered`].
pub(crate) fn enter(stop: Arc<AtomicBool>) -> Entered {
    static NUMBER: AtomicU64 = AtomicU64::new(0);
    let entry = Arc::new(Entry {
        number: NUMBER.fetch_add(1, Ordering::Relaxed),
        steps: AtomicU64::new(0),
        reached: AtomicU64::new(0),
        does: AtomicU8::new(WORKS),
        died: AtomicBool::new(false),
        stop,
        computed: Computed::mine(),
    });
    ALL.lock_ok().push(entry.clone());
    MINE.with(|m| *m.borrow_mut() = Some(entry.clone()));
    Entered(entry)
}

impl Drop for Entered {
    fn drop(&mut self) {
        let _ = MINE.try_with(|m| m.borrow_mut().take());
        if std::thread::panicking() {
            self.0.died.store(true, Ordering::Release);
        } else {
            ALL.lock_ok().retain(|e| !Arc::ptr_eq(e, &self.0));
        }
    }
}

/// This thread's entry given to `f`, if it has one.
fn mine<R>(f: impl FnOnce(&Entry) -> R) -> Option<R> {
    MINE.try_with(|m| m.borrow().as_deref().map(f))
        .ok()
        .flatten()
}

/// This thread is done with one step more.
pub(crate) fn step() {
    mine(|e| e.steps.fetch_add(1, Ordering::Release));
}

/// Until it is dropped this thread does something else ([`reads`], [`rests`]); a step more
/// then.
pub(crate) struct Meanwhile(Option<u8>);

fn meanwhile(what: u8) -> Meanwhile {
    Meanwhile(mine(|e| e.does.swap(what, Ordering::AcqRel)))
}

/// This thread waits for its file from here on.
pub(crate) fn reads() -> Meanwhile {
    let _ = PIECES.try_with(|p| p.set(0));
    let _ = PLACES.try_with(|p| {
        let mut p = p.borrow_mut();
        match p.capacity() > PLACES_KEPT {
            true => *p = HashSet::new(),
            false => p.clear(),
        }
    });
    meanwhile(READS)
}

/// The read under way goes on at byte `at` of its file.
pub(crate) fn reaches(at: i64) {
    mine(|e| {
        let new = PLACES.try_with(|p| p.borrow_mut().insert(at / NEAR));
        if new.unwrap_or(false) {
            e.reached.fetch_add(1, Ordering::Release);
        }
    });
}

/// The read under way has got one piece more of a file whose place isn't known (one a playlist
/// names). At most [`PIECES_MOST`] count in one read: one that goes round over the same pieces
/// is found to all the same, only later.
pub(crate) fn reaches_more() {
    mine(|e| {
        let more = PIECES.try_with(|p| {
            let n = p.get();
            p.set(n.saturating_add(1));
            n < PIECES_MOST
        });
        if more.unwrap_or(false) {
            e.reached.fetch_add(1, Ordering::Release);
        }
    });
}

/// This thread waits for something that has its own limit from here on.
pub(crate) fn rests() -> Meanwhile {
    meanwhile(RESTS)
}

impl Drop for Meanwhile {
    fn drop(&mut self) {
        if let Some(was) = self.0 {
            mine(|e| e.does.store(was, Ordering::Release));
            step();
        }
    }
}

/// A program's own thread that opens files and starts players, watched like theirs.
pub struct Playing(Entered);

impl Playing {
    /// This thread, from here on.
    pub fn begins() -> Playing {
        Playing(enter(Arc::default()))
    }

    /// It is done with one step more.
    pub fn step(&self) {
        self.0.0.steps.fetch_add(1, Ordering::Release);
    }

    /// This thread does `f`, which has a limit of its own: it doesn't hang meanwhile, however
    /// long it takes.
    pub fn limited<R>(&self, f: impl FnOnce() -> R) -> R {
        let _rests = rests();
        f()
    }
}

/// How it goes, the worst of all threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Look {
    /// Each was done with a step since the last look, or has only just begun.
    Moves,
    /// One waits for its file.
    Reads,
    /// One was done with nothing since the last look, and waits for no file.
    Stands,
    /// One ended by a fault of the program's.
    Died,
}

/// Looks at the threads that play in this process, again and again.
#[derive(Default)]
pub struct Watch {
    /// Each at the last look.
    was: HashMap<u64, Was>,
}

/// A thread at one look.
struct Was {
    steps: u64,
    reached: u64,
    /// How long it had computed, in ns.
    computed: Option<u64>,
}

impl Watch {
    /// One look, `since` after the last.
    pub fn look(&mut self, since: Duration) -> Look {
        let all = {
            let mut all = ALL.lock_ok();
            // (One that died when it wasn't wanted any more.)
            all.retain(|e| !(e.died.load(Ordering::Acquire) && e.stop.load(Ordering::Relaxed)));
            all.clone()
        };
        let mut worst = Look::Moves;
        let mut now = HashMap::new();
        for e in all {
            let steps = e.steps.load(Ordering::Acquire);
            let reached = e.reached.load(Ordering::Acquire);
            let computed = e.computed.as_ref().and_then(Computed::ns);
            let is = Was {
                steps,
                reached,
                computed,
            };
            now.insert(e.number, is);
            if e.stop.load(Ordering::Relaxed) {
                continue;
            }
            let was = self.was.get(&e.number);
            let busy = was
                .and_then(|w| w.computed)
                .zip(computed)
                .is_some_and(|(was, now)| busy(now.saturating_sub(was), since));
            let look = match e.died.load(Ordering::Acquire) {
                true => Look::Died,
                false if was.is_none_or(|w| w.steps != steps) => Look::Moves,
                false => {
                    let further = was.is_some_and(|w| w.reached != reached);
                    stands(e.does.load(Ordering::Acquire), busy && !further)
                }
            };
            worst = worst.max(look);
        }
        self.was = now;
        worst
    }
}

/// What a thread that was done with nothing since the last look is taken for. `busy`: it
/// computed all the while and came to no new place of its file, which is no waiting (a file
/// whose reading never ends).
fn stands(does: u8, busy: bool) -> Look {
    match does {
        RESTS => Look::Moves,
        READS if !busy => Look::Reads,
        _ => Look::Stands,
    }
}

/// Whether `ns` of computing is about all of `since`.
fn busy(ns: u64, since: Duration) -> bool {
    !since.is_zero() && u128::from(ns) * 10 >= since.as_nanos() * 9
}

/// Says how long one thread has computed, to any other: the system's file on it (Linux; there
/// is none elsewhere).
#[cfg(not(windows))]
struct Computed(std::path::PathBuf);

#[cfg(not(windows))]
impl Computed {
    /// Of this thread.
    fn mine() -> Option<Computed> {
        let me = std::fs::read_link("/proc/thread-self").ok()?;
        let of = std::path::Path::new("/proc").join(me);
        Some(Computed(of.join("schedstat")))
    }

    /// So far, in ns.
    fn ns(&self) -> Option<u64> {
        let text = std::fs::read_to_string(&self.0).ok()?;
        text.split_whitespace().next()?.parse().ok()
    }
}

/// Says how long one thread has computed, to any other: a handle of the thread's.
#[cfg(windows)]
struct Computed(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Computed {
    /// Of this thread.
    fn mine() -> Option<Computed> {
        use std::os::windows::io::{FromRawHandle as _, OwnedHandle, RawHandle};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThreadId() -> u32;
            fn OpenThread(access: u32, inherit: i32, id: u32) -> RawHandle;
        }
        const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x0800;
        // SAFETY: plain calls; the handle is checked, and ours alone.
        unsafe {
            let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, GetCurrentThreadId());
            (!h.is_null()).then(|| Computed(OwnedHandle::from_raw_handle(h)))
        }
    }

    /// So far, in ns (counted at the scheduler's tick).
    fn ns(&self) -> Option<u64> {
        use std::os::windows::io::{AsRawHandle as _, RawHandle};
        #[repr(C)]
        #[derive(Default)]
        struct FileTime(u32, u32);
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetThreadTimes(
                thread: RawHandle,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
        }
        let (mut c, mut e) = (FileTime::default(), FileTime::default());
        let (mut k, mut u) = (FileTime::default(), FileTime::default());
        // SAFETY: a thread's handle of our own, and four FILETIME-shaped structs of our own.
        let ok = unsafe { GetThreadTimes(self.0.as_raw_handle(), &mut c, &mut e, &mut k, &mut u) };
        // (In units of 100 ns.)
        let ns = |t: &FileTime| ((u64::from(t.1) << 32) | u64::from(t.0)) * 100;
        (ok != 0).then(|| ns(&k) + ns(&u))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread that reads its file waits, unless it computes all the while; one that rests
    /// is fine, and any other that is done with nothing stands.
    #[test]
    fn waiting_is_told_from_standing() {
        assert_eq!(stands(READS, false), Look::Reads);
        assert_eq!(stands(READS, true), Look::Stands);
        assert_eq!(stands(RESTS, false), Look::Moves);
        assert_eq!(stands(WORKS, false), Look::Stands);
        let second = Duration::from_secs(1);
        assert!(busy(950_000_000, second) && !busy(500_000_000, second));
        assert!(!busy(0, Duration::ZERO));
    }

    /// A thread that opens the graphics device, however slowly, doesn't hang; the same outside
    /// its limit does.
    #[test]
    fn what_has_its_own_limit_doesnt_hang() {
        let every = Duration::from_millis(50);
        let on = Playing::begins();
        let mut watch = Watch::default();
        watch.look(every);
        on.limited(|| {
            for _ in 0..20 {
                std::thread::sleep(every);
                assert_eq!(watch.look(every), Look::Moves);
            }
        });
        watch.look(every);
        assert_eq!(watch.look(every), Look::Stands);
    }

    /// One read that computes all the time gets on for as long as it comes to new places of its
    /// file; once it goes round over the same ones it stands.
    #[test]
    fn a_long_read_that_gets_on_doesnt_stand() {
        let (round, over) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (r, o) = (round.clone(), over.clone());
        let thread = std::thread::spawn(move || {
            let _on = enter(Arc::default());
            let _reads = reads();
            let begun = std::time::Instant::now();
            while !o.load(Ordering::Relaxed) {
                let ms = begun.elapsed().as_millis() as i64;
                let place = if r.load(Ordering::Relaxed) {
                    ms % 8
                } else {
                    ms
                };
                reaches(place * NEAR);
            }
        });
        let every = Duration::from_millis(100);
        let mut watch = Watch::default();
        let mut look = || {
            let begun = std::time::Instant::now();
            std::thread::sleep(every);
            watch.look(begun.elapsed())
        };
        for _ in 0..30 {
            assert_ne!(look(), Look::Stands, "it comes to new places");
        }
        round.store(true, Ordering::Relaxed);
        // (Where the system doesn't say how long a thread computed, it can't be told.)
        if Computed::mine().and_then(|c| c.ns()).is_some() {
            let end = std::time::Instant::now() + Duration::from_secs(20);
            while look() != Look::Stands {
                assert!(std::time::Instant::now() < end, "it goes round");
            }
        }
        over.store(true, Ordering::Relaxed);
        thread.join().unwrap();
    }

    /// Reading a file through says each place that is reached.
    #[test]
    fn reading_a_file_says_where_it_is() {
        const DATA: u32 = 16 << 20;
        let dir = idn_common::testing::TempDir::new("steps-places");
        let path = dir.join("silence.wav");
        // PCM, two channels of 16 bits at 48 kHz.
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + DATA).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1u16, 2].map(u16::to_le_bytes).concat());
        wav.extend([48_000u32, 192_000].map(u32::to_le_bytes).concat());
        wav.extend([4u16, 16].map(u16::to_le_bytes).concat());
        wav.extend(b"data");
        wav.extend(DATA.to_le_bytes());
        wav.resize(44 + DATA as usize, 0);
        std::fs::write(&path, wav).unwrap();
        let on = enter(Arc::default());
        let mut file = crate::ffi::Demuxer::open(&path.to_string_lossy()).unwrap();
        assert!(on.0.reached.load(Ordering::Acquire) > 0, "opening it");
        let mut places = HashSet::new();
        while file.read().unwrap().is_some() {
            PLACES.with(|p| places.extend(p.borrow().iter().copied()));
        }
        // (The first ones may have been read as it was opened.)
        let last = i64::from(DATA) / NEAR;
        assert!((last / 2..last).all(|p| places.contains(&p)), "{places:?}");
    }

    /// A playlist's own place stands still while the files it names are read: their pieces show
    /// that the read gets on, but not without end.
    #[test]
    fn a_playlists_files_are_seen_read() {
        let on = enter(Arc::default());
        let reached = || on.0.reached.load(Ordering::Acquire);
        {
            let _reads = reads();
            for _ in 0..10 {
                reaches_more();
            }
            assert_eq!(reached(), 10);
            PIECES.with(|p| p.set(PIECES_MOST));
            reaches_more();
            assert_eq!(reached(), 10, "it goes round");
        }
        let _reads = reads();
        reaches_more();
        assert_eq!(reached(), 11, "another read");
    }

    /// Reading a playlist through says that it gets on, past its own few bytes.
    #[test]
    fn reading_a_playlist_says_that_it_gets_on() {
        const DATA: u32 = 4 << 20;
        let dir = idn_common::testing::TempDir::new("steps-playlist");
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + DATA).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1u16, 2].map(u16::to_le_bytes).concat());
        wav.extend([48_000u32, 192_000].map(u32::to_le_bytes).concat());
        wav.extend([4u16, 16].map(u16::to_le_bytes).concat());
        wav.extend(b"data");
        wav.extend(DATA.to_le_bytes());
        wav.resize(44 + DATA as usize, 0);
        std::fs::write(dir.join("silence.wav"), wav).unwrap();
        let list = dir.join("list.ffconcat");
        std::fs::write(&list, "ffconcat version 1.0\nfile silence.wav\n").unwrap();
        let on = enter(Arc::default());
        let mut file = crate::ffi::Demuxer::open(&list.to_string_lossy()).unwrap();
        let opened = on.0.reached.load(Ordering::Acquire);
        while file.read().unwrap().is_some() {}
        let read = on.0.reached.load(Ordering::Acquire) - opened;
        // (Pieces of 32 KiB; larger ones on some versions.)
        assert!(read >= u64::from(DATA >> 20), "{read}");
    }

    /// What a thread says lands in its own entry; one that never entered says nothing.
    #[test]
    fn a_thread_says_what_it_does() {
        step();
        assert!(reads().0.is_none());
        let on = enter(Arc::default());
        let e = on.0.clone();
        step();
        {
            let _reads = reads();
            assert_eq!(e.does.load(Ordering::Acquire), READS);
            let _rests = rests();
            assert_eq!(e.does.load(Ordering::Acquire), RESTS);
        }
        assert_eq!(e.does.load(Ordering::Acquire), WORKS);
        assert_eq!(e.steps.load(Ordering::Acquire), 3);
        drop(on);
        assert!(!ALL.lock_ok().iter().any(|a| Arc::ptr_eq(a, &e)));
    }
}
