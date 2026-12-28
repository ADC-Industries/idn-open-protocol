//! Recordings (§V.7): each transmission's Opus frames as they were sent, in a file of its
//! own (`rec/ID.vfr`): each frame its time from the start (ms, u32 LE), its length (u16
//! LE) and its bytes. Beside it, for as long as the file is there, a note of whose talk it is
//! (`rec/ID.talk`: its entry, JSON; as far as it is known until the talk has ended, then as
//! the store has it, with who protected it), so that a file whose entry the store doesn't
//! have is listed at the next start ([`rebuilt`]): one whose entry never reached it, and
//! every one made since the copy of an older database that was put back. A file with neither
//! is moved aside there ([`set_aside`]), not deleted: that is the retention's, in its time.
//! No file is ever made over one that is there.

use crate::store::Transmission;
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The file of transmission `id` in `dir`.
pub fn path(dir: &Path, id: u64) -> PathBuf {
    dir.join("rec").join(format!("{id}.vfr"))
}

/// The note beside transmission `id`'s file.
fn note_path(dir: &Path, id: u64) -> PathBuf {
    dir.join("rec").join(format!("{id}.talk"))
}

/// Writes `t`'s note, whole or not at all. (Not synced: it is for a stop that can't reach
/// the store, not for a power cut.)
fn write_note(dir: &Path, t: &Transmission) -> io::Result<()> {
    // (Never in a folder made for it: with the recordings' disk away that would be one on the
    // disk below.)
    std::fs::metadata(dir.join("rec"))?;
    idn_common::fsutil::write_quick(note_path(dir, t.id), serde_json::to_vec(t)?)
}

/// `t`, a recording's entry as the store has it now, kept as its note while its file is here
/// (written, or changed: protected or not). Not for a recording whose sound is elsewhere: its
/// note went with its file. A note that can't be written leaves the one before.
pub(crate) fn keep_note(dir: &Path, t: &Transmission) {
    if matches!(path(dir, t.id).try_exists(), Ok(true)) {
        let _ = write_note(dir, t);
    }
}

/// Removes recording `id`'s note: its file is gone, or goes.
pub(crate) fn remove_note(dir: &Path, id: u64) {
    let _ = std::fs::remove_file(note_path(dir, id));
}

/// The most one recording holds (about 30 minutes of speech): a talker streaming large
/// packets wrote gigabytes a minute.
const MAX_BYTES: u64 = 16 << 20;

/// What the recordings' writer queue holds at most (files to make, frames, ends) for the
/// whole hub; frames past it are left out of their recordings. Room for about 100 talkers'
/// 20 ms frames during a 1.5 s stall of the disk.
pub const WRITER_QUEUE: usize = 8192;

enum Msg {
    /// A recording's file to make, its note, and the frames its talk left out so far.
    Open(Box<Transmission>, Arc<AtomicU32>),
    /// One frame for each of the files `ids` (a talk's recordings: the same frames).
    Frame {
        ids: Arc<[u64]>,
        ms: u32,
        data: Arc<[u8]>,
    },
    /// A recording's end (the number it began with), with the frames left out of it: its file closed, what it holds
    /// sent back.
    Finish(u64, u32, SyncSender<Written>),
    /// Every file still open given what waits for it, its note completed.
    Settle(SyncSender<()>),
}

/// What a recording's file holds once closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Written {
    /// Its file's number: the transmission's, or a later one where a file of that number was
    /// there already (its entry has this one). 0: it has no file.
    pub id: u64,
    /// Its frames; 0: none, the file is gone.
    pub frames: u32,
    /// Where its last frame ends, ms from the talk's start.
    pub end_ms: u32,
    /// The disk took no more before the talk ended: it holds the talk up to its last
    /// whole frame. Or frames of the talk were left out ([`Recorder::frame`]).
    pub cut_short: bool,
}

/// The hub's one thread that makes and writes every recording's file, fed by a bounded
/// queue. Made once with the hub (never under its lock): a thread a recording, started
/// at each talk's start under the hub's lock, cost every talker's sound a thread's
/// creation; creating a file (a slow disk, a virus scanner) or
/// writing under that lock stalled every channel's sound. The thread
/// ends once the writer and every [`Recorder`] and [`Finishing`] of it are gone.
#[derive(Clone)]
pub struct Writer {
    tx: SyncSender<Msg>,
    /// Recordings whose sound ends before their talk did, or with frames left out, since
    /// the start.
    cut_short: Arc<AtomicU64>,
    disk: Arc<DiskWatch>,
}

impl Writer {
    /// The writer of recordings in `dir`'s `rec` folder, its queue [`WRITER_QUEUE`] long.
    pub fn start(dir: &Path) -> io::Result<Writer> {
        Self::with_queue(dir, WRITER_QUEUE, None)
    }

    /// [`Writer::start`] with a queue of `queue` (1 at least), its log lines after
    /// `log_name`.
    pub fn with_queue(dir: &Path, queue: usize, log_name: Option<String>) -> io::Result<Writer> {
        Self::with_numbers(dir, queue, log_name, Arc::default())
    }

    /// [`Writer::with_queue`] with `numbers` the next transmission's number
    /// ([`Store::numbers`](crate::store::Store::numbers)): the one taken from it where a file
    /// of a recording's own is there already.
    pub(crate) fn with_numbers(
        dir: &Path,
        queue: usize,
        log_name: Option<String>,
        numbers: Arc<AtomicU64>,
    ) -> io::Result<Writer> {
        // (Never emptying one that is there: the earlier recording was gone.)
        Self::with_files(dir, queue, log_name, numbers, |p| File::create_new(p))
    }

    /// [`Writer::with_numbers`] with each file made by `make` (`AlreadyExists` where there is
    /// one).
    fn with_files<F: Cut>(
        dir: &Path,
        queue: usize,
        log_name: Option<String>,
        numbers: Arc<AtomicU64>,
        make: impl Fn(&Path) -> io::Result<F> + Send + 'static,
    ) -> io::Result<Writer> {
        let (tx, rx) = sync_channel::<Msg>(queue.max(1));
        let dir = dir.to_path_buf();
        let cut_short = Arc::new(AtomicU64::new(0));
        let count = cut_short.clone();
        let disk = Arc::new(DiskWatch {
            dir: dir.clone(),
            log_name,
            now: Mutex::default(),
        });
        let watch = disk.clone();
        std::thread::Builder::new()
            .name("idn-voice-rec".into())
            .spawn(move || write_all(&dir, rx, make, &numbers, &watch, &count))?;
        Ok(Writer {
            tx,
            cut_short,
            disk,
        })
    }

    /// Recordings whose sound ends before their talk did, since the start: those the disk
    /// didn't take whole (cut short, or not kept at all) and those listed cut short at the
    /// start ([`Writer::found_cut_short`]); and those with frames left out
    /// ([`Recorder::frame`]).
    pub fn cut_short(&self) -> u64 {
        self.cut_short.load(Ordering::Relaxed)
    }

    /// Looks at the recordings' disk ([`Writer::disk_low`]) while they are made (`on`); else
    /// it is no concern. Cheap: the disk itself is asked once a minute at most, by a thread
    /// of its own.
    pub(crate) fn look_at_disk(&self, on: bool) {
        if on {
            self.disk.look();
        } else {
            *self.disk.now.lock_ok() = Disk::default();
        }
    }

    /// Whether the disk was looked at (and has any room).
    #[cfg(test)]
    pub(crate) fn disk_seen(&self) -> bool {
        self.disk.now.lock_ok().free > 0
    }

    /// The recordings' disk while it is almost full, as last looked at.
    pub fn disk_low(&self) -> Option<DiskLow> {
        let now = self.disk.now.lock_ok();
        (!now.level.is_empty()).then(|| DiskLow {
            level: now.level,
            path: self.disk.dir.join("rec"),
            free: now.free,
        })
    }

    /// `n` recordings the program's last end left cut short, listed at this start.
    pub(crate) fn found_cut_short(&self, n: u64) {
        self.cut_short.fetch_add(n, Ordering::Relaxed);
    }

    /// A talk's recordings begin: transmissions `talks` (as they are known now: kept as
    /// each file's note), one file each, given the same frames (an all-call into several
    /// recorded channels: one each, as each channel's replay lists its own). Never waits:
    /// one whose file can't be queued (the queue full) is left out; `None` when none could
    /// be.
    pub fn begin(&self, talks: &[Transmission]) -> Option<Recorder> {
        let lost = Arc::new(AtomicU32::new(0));
        let open = |t: &Transmission| Msg::Open(Box::new(t.clone()), lost.clone());
        let taken: Vec<u64> = talks
            .iter()
            .filter(|t| self.tx.try_send(open(t)).is_ok())
            .map(|t| t.id)
            .collect();
        (!taken.is_empty()).then(|| Recorder {
            tx: self.tx.clone(),
            ids: taken.into(),
            start: Instant::now(),
            frames: 0,
            lost,
            bytes: 0,
        })
    }

    /// At a stop, the talks ended: every file not closed yet holds all its frames, and its
    /// note says so, when this returns. Its entry may wait for a store that doesn't answer,
    /// and the program end before it is written. Waits for the disk, 5 s at
    /// most.
    pub fn settle(&self) {
        let until = Instant::now() + SETTLE_WITHIN;
        let (tx, rx) = sync_channel(1);
        let mut settle = Msg::Settle(tx);
        while let Err(e) = self.tx.try_send(settle) {
            match e {
                TrySendError::Full(back) if Instant::now() < until => settle = back,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let left = until.saturating_duration_since(Instant::now());
        if rx.recv_timeout(left).is_err() && Instant::now() >= until {
            crate::log_as(
                self.disk.log_name.as_deref(),
                "voice: the recordings' disk doesn't answer: the last recordings may be cut short",
            );
        }
    }
}

/// A talk being recorded: its transmissions' files, written by the [`Writer`]. The hub
/// gives it frames holding its lock, so nothing here waits.
pub struct Recorder {
    tx: SyncSender<Msg>,
    ids: Arc<[u64]>,
    start: Instant,
    /// Frames queued for the files (each file gets every one).
    pub frames: u32,
    /// Frames left out of the files; the writer reads it at a stop.
    lost: Arc<AtomicU32>,
    bytes: u64,
}

impl Recorder {
    /// The transmissions it records, in the order given to [`Writer::begin`] (those left
    /// out not among them).
    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    /// A frame for every file: one copy of the packet, shared (none made per
    /// recording). Left out when it is empty, larger than a frame's length field holds,
    /// past the 16 MB a recording holds, or when the writer's queue is full; all but an
    /// empty one are counted, and their recordings marked cut short at their end.
    pub fn frame(&mut self, data: &Arc<[u8]>) {
        if data.is_empty() {
            return;
        }
        if data.len() > u16::MAX as usize || self.bytes > MAX_BYTES {
            self.lost.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let ms = self.start.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let m = Msg::Frame {
            ids: self.ids.clone(),
            ms,
            data: data.clone(),
        };
        if self.tx.try_send(m).is_ok() {
            self.bytes += 6 + data.len() as u64;
            self.frames += 1;
        } else {
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ends file `id` alone, the others going on (an all-call's caller left that
    /// channel): its [`Finishing`], `None` if it isn't one of them. The others keep their
    /// order. Never waits.
    pub fn finish_one(&mut self, id: u64) -> Option<Finishing> {
        if !self.ids.contains(&id) {
            return None;
        }
        self.ids = self.ids.iter().copied().filter(|i| *i != id).collect();
        Some(Finishing {
            tx: self.tx.clone(),
            id,
            lost: self.lost.load(Ordering::Relaxed),
        })
    }

    /// Ends it: one [`Finishing`] for each of its files, in [`Self::ids`]' order, each
    /// waited for on its own (off the hub's lock). Never waits itself.
    pub fn finish(self) -> Vec<Finishing> {
        self.ids
            .iter()
            .map(|id| Finishing {
                tx: self.tx.clone(),
                id: *id,
                lost: self.lost.load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// One recording ended, its file still being written.
pub struct Finishing {
    tx: SyncSender<Msg>,
    id: u64,
    /// Frames left out of it until it ended.
    lost: u32,
}

impl Finishing {
    /// The transmission it is.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Waits until its file is written: what it holds. No frames when the file couldn't be
    /// made or took none (it is gone then). This waits for the disk (and for the
    /// writer's queue), so it is never called under the hub's lock: a thread of the store's
    /// calls it
    /// ([`Store::put_transmission_when_recorded`](crate::store::Store::put_transmission_when_recorded)).
    pub fn wait(self) -> Written {
        let (done_tx, done) = sync_channel::<Written>(1);
        if self
            .tx
            .send(Msg::Finish(self.id, self.lost, done_tx))
            .is_err()
        {
            return Written::default();
        }
        // (A writer that ended without a word, a panic: nothing kept.)
        done.recv().unwrap_or_default()
    }
}

/// A file that can be cut back to its first `len` bytes.
trait Cut: Write {
    fn cut(&mut self, len: u64) -> io::Result<()>;
}

impl Cut for File {
    fn cut(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

/// Frames are given to a file once this many bytes of them wait,
const FILE_BUFFER: usize = 8 << 10;

/// or once the first of them has waited this long: what a program killed during a talk
/// loses of it. (With the bytes alone, about a second of speech was lost.) A plain write,
/// not synced: a power cut still takes what the system hadn't put on the disk.
const WRITE_EVERY: Duration = Duration::from_millis(200);

/// A recording's file being written: whole frames only. The first write that fails ends
/// it, at the last whole frame the disk took.
struct Rec<F> {
    /// None once it ended (or never began: the file couldn't be made).
    file: Option<F>,
    /// The file was made: it is this recording's.
    made: bool,
    /// Frames not given to the file yet, and where each ends: (in `buf`, ms from the
    /// talk's start).
    buf: Vec<u8>,
    ends: Vec<(usize, u32)>,
    /// The file's whole frames' bytes.
    len: u64,
    written: Written,
    /// Its entry as far as it is known; no frames in it until the talk has ended.
    note: Transmission,
    /// Frames its talk left out so far.
    lost: Arc<AtomicU32>,
}

/// Where a frame at `ms` ends, ms from the talk's start.
fn frame_end(ms: u32, data: &[u8]) -> u32 {
    // (120 ms at most.)
    let len = crate::ogg::packet_samples(data).unwrap_or(0).div_ceil(48);
    ms.saturating_add(len as u32)
}

impl<F: Cut> Rec<F> {
    fn new(file: Option<F>, note: Transmission, lost: Arc<AtomicU32>) -> Rec<F> {
        Rec {
            made: file.is_some(),
            lost,
            written: Written {
                id: note.id,
                cut_short: file.is_none(),
                ..Written::default()
            },
            note,
            file,
            buf: Vec::new(),
            ends: Vec::new(),
            len: 0,
        }
    }

    /// A frame at `ms`; `Err` when the disk took no more (told once).
    fn frame(&mut self, ms: u32, data: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            return Ok(());
        }
        self.buf.extend_from_slice(&ms.to_le_bytes());
        self.buf
            .extend_from_slice(&(data.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(data);
        self.ends.push((self.buf.len(), frame_end(ms, data)));
        if self.buf.len() >= FILE_BUFFER {
            return self.flush();
        }
        Ok(())
    }

    /// The frames that wait given to the file.
    fn flush(&mut self) -> io::Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        let mut taken = 0;
        let mut result = Ok(());
        while taken < self.buf.len() && result.is_ok() {
            match file.write(&self.buf[taken..]) {
                Ok(0) => result = Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => taken += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => result = Err(e),
            }
        }
        if result.is_ok() {
            result = file.flush();
        }
        let whole = self.ends.partition_point(|(end, _)| *end <= taken);
        if let Some((end, ms)) = whole.checked_sub(1).map(|i| self.ends[i]) {
            self.len += end as u64;
            self.written.frames += whole as u32;
            self.written.end_ms = ms;
        }
        if result.is_err() {
            // (A part of a frame the cut can't take off ends the file as it is read.)
            let _ = file.cut(self.len);
            self.file = None;
            self.written.cut_short = true;
        }
        self.buf.clear();
        self.ends.clear();
        result
    }

    /// The talk ended, its frames all given to the file ([`flush`](Self::flush)): the note
    /// completed with what the file holds.
    fn settle(&mut self, dir: &Path) {
        let w = self.written;
        // (Noted already, nothing more came.)
        if w.frames > 0 && (self.note.frames, self.note.cut_short) != (w.frames, w.cut_short) {
            self.note.frames = w.frames;
            self.note.end_ms = self.note.start_ms + i64::from(w.end_ms);
            self.note.cut_short = w.cut_short;
            // (One that can't be written leaves the talk's first note: listed all the
            // same, as cut short.)
            let _ = write_note(dir, &self.note);
        }
    }
}

/// How long a stop waits for the recordings' disk ([`Writer::settle`]).
const SETTLE_WITHIN: Duration = Duration::from_secs(5);

/// The disk is asked for its free space at most this often.
const DISK_LOOK: Duration = Duration::from_secs(60);

/// The recordings' disk, almost full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskLow {
    /// `warning` or `error` ([`idn_web::problems::disk_level`]).
    pub level: &'static str,
    /// The recordings' folder.
    pub path: PathBuf,
    /// Bytes left on it at the last look.
    pub free: u64,
}

/// How full the recordings' disk was at the last look.
#[derive(Default)]
struct Disk {
    /// `""`: there is room, or it isn't looked at.
    level: &'static str,
    free: u64,
}

impl Disk {
    /// `free` of `total` bytes at this look: the line for the log when it went to another
    /// level.
    fn seen(&mut self, free: u64, total: u64) -> Option<String> {
        self.free = free;
        let now = idn_web::problems::disk_level(free, total, self.level);
        if now == std::mem::replace(&mut self.level, now) {
            return None;
        }
        let gb = free as f64 / 1e9;
        Some(match now {
            "" => format!("voice: the recordings' disk has room again ({gb:.1} GB left)"),
            level => {
                format!("voice: {level}: the recordings' disk is almost full ({gb:.1} GB left)")
            }
        })
    }
}

/// The watch of the disk recordings are written to: looked at by the hub now and then, and
/// by the writer as a recording starts. Each change of level is said once.
struct DiskWatch {
    dir: PathBuf,
    log_name: Option<String>,
    now: Mutex<Disk>,
}

impl DiskWatch {
    fn look(&self) {
        // (Asked before the lock: the first time waits for the disk a little.)
        let seen = |p: &Path| idn_open_protocol::diag::free_space_seen(p, DISK_LOOK);
        let Some((free, total)) = recordings_space(&self.dir, seen) else {
            return;
        };
        let said = self.now.lock_ok().seen(free, total);
        if let Some(said) = said {
            crate::log_as(self.log_name.as_deref(), &said);
        }
    }
}

/// The free and whole space where `dir`'s recordings go, as `space` tells a folder's: the
/// `rec` folder's (it may be a disk of its own), or, while there is none yet, `dir`'s,
/// where it will be made.
fn recordings_space(dir: &Path, space: impl Fn(&Path) -> Option<(u64, u64)>) -> Option<(u64, u64)> {
    space(&dir.join("rec")).or_else(|| space(dir))
}

/// The file of recording `t` made by `make`; where one of its number is there already, `t`
/// takes the next number that is free. (A file the start didn't see: the folder not readable
/// then, its disk not there yet. It is taken up at a later start.)
fn make_new<F>(
    dir: &Path,
    t: &mut Transmission,
    make: impl Fn(&Path) -> io::Result<F>,
    numbers: &AtomicU64,
    log_name: Option<&str>,
) -> io::Result<F> {
    let asked = t.id;
    loop {
        let p = path(dir, t.id);
        if let Some(folder) = p.parent() {
            std::fs::create_dir_all(folder)?;
        }
        match make(&p) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                numbers.fetch_max(t.id.saturating_add(1), Ordering::Relaxed);
                t.id = numbers.fetch_add(1, Ordering::Relaxed);
            }
            made => {
                if made.is_ok() && t.id != asked {
                    crate::log_as(
                        log_name,
                        &format!(
                            "voice: a file of recording {asked} is there already: left as it \
                             is, this one has the number {}",
                            t.id
                        ),
                    );
                }
                return made;
            }
        }
    }
}

/// The writer's thread: every recording's file, until the queue's senders are all gone.
/// A file still open then (a talk the hub never ended, the hub dropped) keeps what it was
/// given: with no entry, it is listed from its note at the next start. A recording the disk
/// doesn't take whole, or with frames left out of it, is said once and counted in
/// `cut_short`. Frames wait [`WRITE_EVERY`] at most.
fn write_all<F: Cut>(
    dir: &Path,
    rx: Receiver<Msg>,
    make: impl Fn(&Path) -> io::Result<F>,
    numbers: &AtomicU64,
    disk: &DiskWatch,
    cut_short: &AtomicU64,
) {
    let log_name = disk.log_name.as_deref();
    // By the number each began with (its file's may be another).
    let mut open: HashMap<u64, Rec<F>> = HashMap::new();
    let failed = |id: u64, e: io::Error| {
        cut_short.fetch_add(1, Ordering::Relaxed);
        crate::log_as(
            log_name,
            &format!("voice: recording {id}: its file can't be written, it ends here: {e}"),
        );
    };
    // A recording whose talk ended with `lost` frames left out of it: what waits written,
    // the note completed. (Frames left out went unsaid: the end of a long talk was
    // missing, or a piece of it, and its entry looked whole.)
    let settle = |rec: &mut Rec<F>, lost: u32| {
        let id = rec.note.id;
        if let Err(e) = rec.flush() {
            failed(id, e);
        }
        if lost > 0 && !rec.written.cut_short {
            rec.written.cut_short = true;
            cut_short.fetch_add(1, Ordering::Relaxed);
            crate::log_as(
                log_name,
                &format!(
                    "voice: recording {id}: {lost} of its packets left out (the disk too \
                     slow, or the recording past {} MB)",
                    MAX_BYTES >> 20
                ),
            );
        }
        rec.settle(dir);
    };
    // When what waits is given to the files; none: nothing waits.
    let mut due: Option<Instant> = None;
    loop {
        let m = match due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        // (Looked at with each message too: a queue never empty has no timeout.)
        if due.is_some_and(|at| Instant::now() >= at) {
            due = None;
            for rec in open.values_mut().filter(|r| !r.buf.is_empty()) {
                if let Err(e) = rec.flush() {
                    failed(rec.note.id, e);
                }
            }
        }
        let m = match m {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match m {
            Msg::Open(mut t, lost) => {
                let id = t.id;
                disk.look();
                let file = make_new(dir, &mut t, &make, numbers, log_name);
                let file = file.map_err(|e| failed(t.id, e)).ok();
                // (Without its note the recording is as good, but for a stop that can't
                // reach the store.)
                if file.is_some() {
                    let _ = write_note(dir, &t);
                }
                open.insert(id, Rec::new(file, *t, lost));
            }
            Msg::Settle(done) => {
                for rec in open.values_mut() {
                    let lost = rec.lost.load(Ordering::Relaxed);
                    settle(rec, lost);
                }
                let _ = done.send(());
            }
            Msg::Frame { ids, ms, data } => {
                due.get_or_insert_with(|| Instant::now() + WRITE_EVERY);
                for id in ids.iter() {
                    if let Some(rec) = open.get_mut(id)
                        && let Err(e) = rec.frame(ms, &data)
                    {
                        failed(rec.note.id, e);
                    }
                }
            }
            Msg::Finish(id, lost, done) => {
                // (The writer tells how many frames the file holds, 0 when it couldn't
                // be made or written: a file it couldn't make counted frames all the
                // same, and a recording was listed with none.)
                let written = open.remove(&id).map_or(Written::default(), |mut rec| {
                    settle(&mut rec, lost);
                    // (Nothing in it: gone. Never one this recording didn't make.)
                    if rec.written.frames == 0 && rec.made {
                        remove(dir, rec.note.id);
                    }
                    rec.written
                });
                let _ = done.send(written);
            }
        }
    }
    // (Talks the hub never ended: what waits of each is given to its file.)
    for mut rec in open.into_values() {
        let lost = rec.lost.load(Ordering::Relaxed);
        settle(&mut rec, lost);
    }
}

/// Where files no entry names are moved: a folder for each day (UTC) some were, in
/// `rec/`, so what leaves `rec/` out (a backup, a copy) leaves them out too.
pub const UNLISTED: &str = "unlisted";

/// The files of one kind in `rec/`.
#[derive(Debug, Default)]
pub(crate) struct Found {
    /// Their numbers and sizes.
    pub(crate) files: Vec<(u64, u64)>,
    /// Those there that can't be looked at, and why.
    pub(crate) unread: Vec<(u64, io::Error)>,
}

impl Found {
    /// `entries`: each file's number, and its size or why that can't be told.
    fn of(entries: impl IntoIterator<Item = (u64, io::Result<u64>)>) -> Found {
        let mut found = Found::default();
        for (id, size) in entries {
            match size {
                Ok(size) => found.files.push((id, size)),
                // (Gone since the folder was read.)
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => found.unread.push((id, e)),
            }
        }
        found
    }
}

/// The numbers of the recordings' files in `dir`'s `rec/`, with their sizes; none too when
/// the folder can't be read ([`try_files`] says so).
pub fn files(dir: &Path) -> Vec<(u64, u64)> {
    numbered(dir, ".vfr").unwrap_or_default().files
}

/// [`files`] and those that can't be looked at, or why the folder can't be read, after two more tries (a passing error: too
/// many files open). No folder yet: no files.
pub(crate) fn try_files(dir: &Path) -> io::Result<Found> {
    for _ in 0..2 {
        if let Ok(found) = numbered(dir, ".vfr") {
            return Ok(found);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    numbered(dir, ".vfr")
}

/// The files `rec/NUMBER` + `end`. (One that can't be looked at isn't an error of the whole
/// folder: it kept every start from taking up the others.)
fn numbered(dir: &Path, end: &str) -> io::Result<Found> {
    let rd = match std::fs::read_dir(dir.join("rec")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::default()),
        rd => rd?,
    };
    let mut out = Vec::new();
    for e in rd {
        let e = e?;
        let name = e.file_name();
        let id = name
            .to_str()
            .and_then(|n| n.strip_suffix(end)?.parse().ok());
        if let Some(id) = id {
            out.push((id, e.metadata().map(|m| m.len())));
        }
    }
    Ok(Found::of(out))
}

/// Whether recording `id` has no file for good: its folder can be read and has others. An
/// empty or missing one may be a disk of its own that isn't there (yet).
pub(crate) fn is_gone(dir: &Path, id: u64) -> bool {
    matches!(path(dir, id).try_exists(), Ok(false))
        && numbered(dir, ".vfr").is_ok_and(|f| !f.files.is_empty() || !f.unread.is_empty())
}

/// Removes the notes whose recording has no file.
pub(crate) fn remove_lone_notes(dir: &Path) {
    for (id, _) in numbered(dir, ".talk").unwrap_or_default().files {
        if matches!(path(dir, id).try_exists(), Ok(false)) {
            remove_note(dir, id);
        }
    }
}

/// What recording `id`'s file holds: its whole frames, and where the last one ends, ms from
/// its start.
pub(crate) fn measured(dir: &Path, id: u64) -> io::Result<(u32, u32)> {
    let (mut frames, mut end) = (0u32, 0u32);
    for f in Frames::open(dir, id)? {
        let (ms, data) = f?;
        frames += 1;
        end = frame_end(ms, &data);
    }
    Ok((frames, end))
}

/// The entry of recording `id`, which the store doesn't have, from its note and what its
/// file holds: it ends where its sound does, and is marked cut short when the talk's end
/// was never noted (a crash). `None`: no note, or no whole frame in the file. `Err`: one of
/// the two is there and can't be read now.
pub(crate) fn rebuilt(dir: &Path, id: u64) -> io::Result<Option<Transmission>> {
    let note = match std::fs::read(note_path(dir, id)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Ok(note) = serde_json::from_slice::<Transmission>(&note) else {
        return Ok(None);
    };
    let (frames, end) = measured(dir, id)?;
    Ok((note.id == id && frames > 0).then(|| Transmission {
        end_ms: note.start_ms + i64::from(end),
        cut_short: note.cut_short || note.frames != frames,
        frames,
        ..note
    }))
}

/// A day's folder name, `YYYY-MM-DD` (UTC), of `ms` since 1970.
fn day(ms: i64) -> String {
    let (y, m, d) = idn_common::epoch::civil_from_days(ms.div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether a file set aside before from recording `id` holds `data` (or begins with it: a
/// copy taken while it was recorded).
fn is_aside(dir: &Path, id: u64, data: &[u8]) -> bool {
    let of_id = |name: &str| {
        name.strip_suffix(".vfr")
            .and_then(|n| n.split('-').next())
            .is_some_and(|n| n == id.to_string())
    };
    unlisted_days(dir)
        .into_iter()
        .filter_map(|(_, folder)| std::fs::read_dir(folder).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(of_id))
        .any(|e| std::fs::read(e.path()).is_ok_and(|b| b.starts_with(data)))
}

/// Moves recording `id`'s file into [`UNLISTED`]'s folder of the day `now_ms` is in; one
/// of that number there already stays (this one's name gets a number of its own). `None`:
/// the same sound was set aside before and has come back (written again from a copy of the
/// folder that still had it here): the file is removed, the one there stays the only one.
/// Its note, if there is one, goes along.
pub fn set_aside(dir: &Path, id: u64, now_ms: i64) -> io::Result<Option<PathBuf>> {
    if std::fs::read(path(dir, id)).is_ok_and(|b| is_aside(dir, id, &b)) {
        std::fs::remove_file(path(dir, id))?;
        remove_note(dir, id);
        return Ok(None);
    }
    let folder = dir.join("rec").join(UNLISTED).join(day(now_ms));
    std::fs::create_dir_all(&folder)?;
    let mut to = folder.join(format!("{id}.vfr"));
    let mut n = 2;
    while to.exists() {
        to = folder.join(format!("{id}-{n}.vfr"));
        n += 1;
    }
    std::fs::rename(path(dir, id), &to)?;
    let _ = std::fs::rename(note_path(dir, id), to.with_extension("talk"));
    Ok(Some(to))
}

/// [`UNLISTED`]'s day folders.
fn unlisted_days(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir.join("rec").join(UNLISTED)) else {
        return Vec::new();
    };
    rd.filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let form = name.len() == 10
                && name.bytes().enumerate().all(|(i, b)| match i {
                    4 | 7 => b == b'-',
                    _ => b.is_ascii_digit(),
                });
            form.then(|| (name, e.path()))
        })
        .collect()
}

/// How many files the folder `folder` of [`UNLISTED`] has, and their bytes.
fn unlisted_in(folder: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    let Ok(rd) = std::fs::read_dir(folder) else {
        return (0, 0);
    };
    // (Not the notes that went along.)
    let sounds = rd
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_none_or(|x| x != "talk"));
    for m in sounds.filter_map(|e| e.metadata().ok()) {
        if m.is_file() {
            files += 1;
            bytes += m.len();
        }
    }
    (files, bytes)
}

/// The files set aside: how many, and their bytes.
pub fn unlisted(dir: &Path) -> (u64, u64) {
    unlisted_days(dir)
        .iter()
        .map(|(_, folder)| unlisted_in(folder))
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
}

/// The days files were set aside, each with how many are there.
pub(crate) fn unlisted_files(dir: &Path) -> Vec<(String, u64)> {
    let days = unlisted_days(dir).into_iter();
    days.map(|(day, folder)| (day, unlisted_in(&folder).0))
        .collect()
}

/// Removes the files set aside on a day that ended before `before_ms` and that `old` says yes
/// to (its name alone is what the clock said).
pub(crate) fn remove_unlisted(dir: &Path, before_ms: i64, old: impl Fn(&str) -> bool) {
    let first_kept = day(before_ms);
    for (name, folder) in unlisted_days(dir) {
        if name < first_kept && old(&name) {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// A recording's frames, all of them ([`Frames`]): (ms from its start, the Opus packet).
pub fn read(dir: &Path, id: u64) -> io::Result<Vec<(u32, Vec<u8>)>> {
    Frames::open(dir, id)?.collect()
}

/// A recording's frames read one by one from its file, as [`read`] gives them all: a long
/// recording isn't held in memory to be sent. A frame cut short at the file's end (a
/// write that didn't finish) ends it.
pub struct Frames {
    file: io::BufReader<File>,
}

impl Frames {
    /// The frames of transmission `id` in `dir`; `NotFound` when it has no file.
    pub fn open(dir: &Path, id: u64) -> io::Result<Frames> {
        Ok(Frames {
            file: io::BufReader::new(File::open(path(dir, id))?),
        })
    }
}

impl Iterator for Frames {
    /// (ms from its start, the Opus packet), or the error reading it.
    type Item = io::Result<(u32, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut head = [0u8; 6];
        match self.file.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return None,
            Err(e) => return Some(Err(e)),
        }
        let ms = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let mut data = vec![0u8; u16::from_le_bytes([head[4], head[5]]) as usize];
        match self.file.read_exact(&mut data) {
            Ok(()) => Some(Ok((ms, data))),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => None,
            Err(e) => Some(Err(e)),
        }
    }
}

/// Removes recording `id`'s file, and its note if there is one (first: a file alone is
/// never listed again).
pub fn remove(dir: &Path, id: u64) {
    remove_note(dir, id);
    let _ = std::fs::remove_file(path(dir, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The disk filling up is said once for each level, and that there is room again.
    #[test]
    fn a_filling_disk_is_said_once_a_level() {
        const GB: u64 = 1_000_000_000;
        let mut disk = Disk::default();
        let mut said = |free: u64| disk.seen(free, 100 * GB);
        assert_eq!(said(50 * GB), None);
        assert!(said(4 * GB).unwrap().contains("warning: "));
        assert_eq!(said(4 * GB), None);
        assert!(said(GB / 2).unwrap().contains("error: "));
        assert!(said(50 * GB).unwrap().contains("room again (50.0 GB left)"));
        assert_eq!(said(50 * GB), None);
    }

    /// The disk almost full is told for as long as it is, with what is left now, and not
    /// while nothing is recorded.
    #[test]
    fn a_low_disk_is_told_while_it_lasts() {
        const GB: u64 = 1_000_000_000;
        let d = idn_common::testing::TempDir::new("voice-rec-disk");
        let w = Writer::start(&d).unwrap();
        let seen = |free: u64| {
            w.disk.now.lock_ok().seen(free, 100 * GB);
            w.disk_low().map(|l| (l.level, l.free))
        };
        assert_eq!(seen(50 * GB), None);
        assert_eq!(seen(4 * GB), Some(("warning", 4 * GB)));
        assert_eq!(seen(3 * GB), Some(("warning", 3 * GB)));
        assert_eq!(seen(GB / 2), Some(("error", GB / 2)));
        assert_eq!(w.disk_low().unwrap().path, d.join("rec"));
        assert_eq!(seen(50 * GB), None);
        assert_eq!(seen(4 * GB), Some(("warning", 4 * GB)));
        w.look_at_disk(false);
        assert_eq!(w.disk_low(), None);
    }

    /// The disk looked at is the `rec` folder's, which may be another than Voice's folder's;
    /// before there is a `rec`, that of the folder it will be in.
    #[test]
    fn the_disk_looked_at_is_the_recordings_own() {
        let d = Path::new("voice");
        let both = |p: &Path| Some(if p.ends_with("rec") { (1, 10) } else { (5, 50) });
        assert_eq!(recordings_space(d, both), Some((1, 10)));
        let no_rec = |p: &Path| (!p.ends_with("rec")).then_some((5, 50));
        assert_eq!(recordings_space(d, no_rec), Some((5, 50)));
        assert_eq!(recordings_space(d, |_| None), None);
    }

    fn packet(b: &[u8]) -> Arc<[u8]> {
        Arc::from(b)
    }

    /// Talks to record, by their numbers.
    fn talks(ids: &[u64]) -> Vec<Transmission> {
        let talk = |id: &u64| Transmission {
            id: *id,
            channel: Some(3),
            from: "ann".into(),
            start_ms: 10_000,
            end_ms: 10_000,
            ..Transmission::default()
        };
        ids.iter().map(talk).collect()
    }

    /// Each recording's frames: `finish`ed and waited for, in `ids` order.
    fn finish_all(r: Recorder) -> Vec<u32> {
        r.finish().into_iter().map(|f| f.wait().frames).collect()
    }

    /// A file on a disk with room for `room` more bytes, or that takes no cut either.
    struct Filling {
        file: File,
        room: usize,
        cuts: bool,
    }

    impl Write for Filling {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let n = b.len().min(self.room);
            if n == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.room -= n;
            self.file.write(&b[..n])
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Cut for Filling {
        fn cut(&mut self, len: u64) -> io::Result<()> {
            if !self.cuts {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.file.set_len(len)
        }
    }

    /// A disk that fills up while a long talk is recorded: the recording is kept up to
    /// its last whole frame, marked cut short and counted once; the next one, on a disk
    /// with room again, is whole.
    #[test]
    fn a_full_disk_keeps_the_recording_up_to_its_last_whole_frame() {
        for cuts in [true, false] {
            let d = idn_common::testing::TempDir::new("voice-rec-full");
            let made = AtomicU64::new(0);
            let w = Writer::with_files(&d, 64 << 10, None, Arc::default(), move |p| {
                Ok(Filling {
                    file: File::create(p)?,
                    // (Room for 200 frames of 106 bytes, and half of one more.)
                    room: match made.fetch_add(1, Ordering::Relaxed) {
                        0 => 200 * 106 + 53,
                        _ => usize::MAX,
                    },
                    cuts,
                })
            })
            .unwrap();
            // (A CELT packet, mono, 20 ms, of 100 bytes.)
            let mut p = [7u8; 100];
            p[0] = 0xF8;
            let mut r = w.begin(&talks(&[1])).unwrap();
            for _ in 0..1000 {
                r.frame(&packet(&p));
            }
            let got = r.finish().pop().unwrap().wait();
            assert_eq!((got.frames, got.cut_short), (200, true));
            assert!(got.end_ms >= 20);
            assert_eq!(w.cut_short(), 1);
            let f = read(&d, 1).unwrap();
            assert_eq!(f.len(), 200);
            assert!(f.iter().all(|(_, x)| x[..] == p[..]));
            assert!(Frames::open(&d, 1).unwrap().all(|x| x.is_ok()));
            let mut r = w.begin(&talks(&[2])).unwrap();
            r.frame(&packet(&p));
            let got = r.finish().pop().unwrap().wait();
            assert_eq!((got.frames, got.cut_short), (1, false));
            assert_eq!(w.cut_short(), 1);
        }
    }

    /// A talk still going on: its few frames are in the file soon, long before they fill
    /// the buffer, so a killed program keeps them.
    #[test]
    fn a_running_talks_frames_are_in_its_file_soon() {
        let d = idn_common::testing::TempDir::new("voice-rec-soon");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&talks(&[1])).unwrap();
        for n in 1..=2 {
            // (Again after a pause: the wait starts anew.)
            r.frame(&packet(&[0xF8, n]));
            let end = Instant::now() + Duration::from_secs(10);
            while read(&d, 1).map_or(0, |f| f.len()) < usize::from(n) {
                assert!(Instant::now() < end, "frame {n} not in the file");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // As a kill leaves it: listed, cut short, with what was said.
        let t = rebuilt(&d, 1).unwrap().unwrap();
        assert_eq!((t.frames, t.cut_short), (2, true));
        assert_eq!(finish_all(r), [2]);
    }

    /// A recording whose entry was never written is made up again from its note and its
    /// file: whole once the stop settled it, cut short when the end was never noted, and
    /// not at all without a note or a whole frame.
    #[test]
    fn an_entry_is_made_again_from_the_note_and_the_file() {
        let d = idn_common::testing::TempDir::new("voice-rec-note");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&talks(&[1, 2])).unwrap();
        // (CELT, mono, 20 ms.)
        for _ in 0..3 {
            r.frame(&packet(&[0xF8, 1]));
        }
        w.settle();
        // (Neither ended: the store never asked for them.)
        let t = rebuilt(&d, 1).unwrap().unwrap();
        assert_eq!((t.id, t.channel, t.from.as_str()), (1, Some(3), "ann"));
        assert_eq!((t.start_ms, t.frames, t.cut_short), (10_000, 3, false));
        assert!(t.end_ms >= 10_020);
        // As the talk's start left it.
        write_note(&d, &talks(&[2])[0]).unwrap();
        let t = rebuilt(&d, 2).unwrap().unwrap();
        assert_eq!((t.frames, t.cut_short), (3, true));
        std::fs::write(path(&d, 2), b"noise").unwrap();
        assert!(rebuilt(&d, 2).unwrap().is_none(), "no whole frame");
        remove_note(&d, 1);
        assert!(rebuilt(&d, 1).unwrap().is_none(), "no note");
        // One that can't be read (here a folder in its place) isn't "none".
        std::fs::create_dir(note_path(&d, 1)).unwrap();
        assert!(rebuilt(&d, 1).is_err());
        std::fs::remove_dir(note_path(&d, 1)).unwrap();
        // Notes of files that are gone go too, and a removed recording's with it.
        std::fs::remove_file(path(&d, 2)).unwrap();
        remove_lone_notes(&d);
        assert!(!note_path(&d, 2).exists());
        write_note(&d, &talks(&[1])[0]).unwrap();
        remove(&d, 1);
        assert!(!note_path(&d, 1).exists() && !path(&d, 1).exists());
    }

    /// A recordings' folder that can't be read (here a file in its place) isn't an empty
    /// one; and a recording is gone only when the folder has others.
    #[test]
    fn a_folder_that_cant_be_read_isnt_empty() {
        let d = idn_common::testing::TempDir::new("voice-rec-unread");
        assert!(try_files(&d).unwrap().files.is_empty(), "none yet");
        assert!(!is_gone(&d, 1));
        std::fs::write(d.join("rec"), b"").unwrap();
        assert!(try_files(&d).is_err());
        std::fs::remove_file(d.join("rec")).unwrap();
        std::fs::create_dir(d.join("rec")).unwrap();
        assert!(!is_gone(&d, 1), "maybe a disk not there yet");
        std::fs::write(path(&d, 2), b"sound").unwrap();
        assert!(is_gone(&d, 1) && !is_gone(&d, 2));
    }

    /// One file that can't be looked at is told by its number; the others are found all the
    /// same, and one just gone is no file.
    #[test]
    fn one_unreadable_file_hides_no_other() {
        let err = |k: io::ErrorKind| Err(io::Error::from(k));
        let found = Found::of([
            (1, Ok(9)),
            (2, err(io::ErrorKind::PermissionDenied)),
            (3, err(io::ErrorKind::NotFound)),
            (4, Ok(0)),
        ]);
        assert_eq!(found.files, [(1, 9), (4, 0)]);
        let unread: Vec<u64> = found.unread.iter().map(|(id, _)| *id).collect();
        assert_eq!(unread, [2]);
    }

    /// A file that is there is never written over: the new recording takes the next free
    /// number, and its note and what it says it wrote have it.
    #[test]
    fn a_recording_never_writes_over_a_file() {
        let d = idn_common::testing::TempDir::new("voice-rec-taken");
        std::fs::create_dir_all(d.join("rec")).unwrap();
        for id in [5, 6] {
            std::fs::write(path(&d, id), b"earlier").unwrap();
        }
        let numbers = Arc::new(AtomicU64::new(6));
        let w = Writer::with_numbers(&d, 64, None, numbers.clone()).unwrap();
        let mut r = w.begin(&talks(&[5, 8])).unwrap();
        r.frame(&packet(&[0xF8, 1]));
        w.settle();
        assert_eq!(rebuilt(&d, 7).unwrap().unwrap().id, 7);
        let got: Vec<(u64, u32)> = r
            .finish()
            .into_iter()
            .map(Finishing::wait)
            .map(|w| (w.id, w.frames))
            .collect();
        assert_eq!(got, [(7, 1), (8, 1)]);
        for id in [5, 6] {
            assert_eq!(std::fs::read(path(&d, id)).unwrap(), b"earlier");
        }
        assert_eq!(read(&d, 7).unwrap().len(), 1);
        assert_eq!(numbers.load(Ordering::Relaxed), 8);
        // One with nothing in it takes its own file away, not the earlier one.
        let r = w.begin(&talks(&[5])).unwrap();
        assert_eq!(finish_all(r), [0]);
        assert_eq!(files(&d).len(), 4);
        assert!(path(&d, 5).exists());
    }

    /// A file set aside that comes back, whole or as it was half recorded, isn't set aside
    /// again; another sound of the same number is.
    #[test]
    fn a_file_set_aside_that_comes_back_is_kept_once() {
        let d = idn_common::testing::TempDir::new("voice-rec-back");
        std::fs::create_dir_all(d.join("rec")).unwrap();
        let back = |data: &[u8], day: i64| {
            std::fs::write(path(&d, 4), data).unwrap();
            let to = set_aside(&d, 4, day * 86_400_000).unwrap();
            assert!(!path(&d, 4).exists());
            to.is_some()
        };
        assert!(back(b"the sound", 100));
        assert!(!back(b"the sound", 100));
        assert!(!back(b"the so", 101));
        assert_eq!(unlisted(&d), (1, 9));
        assert!(back(b"another", 101));
        assert_eq!(unlisted(&d).0, 2);
    }

    /// Files set aside are counted, never written over, and removed by the day they were
    /// set aside, not by their age.
    #[test]
    fn files_set_aside_go_by_the_day_they_were() {
        const DAY: i64 = 86_400_000;
        let d = idn_common::testing::TempDir::new("voice-rec-aside");
        std::fs::create_dir_all(d.join("rec")).unwrap();
        for text in ["first", "second"] {
            std::fs::write(path(&d, 5), text).unwrap();
            assert_eq!(files(&d), [(5, text.len() as u64)]);
            set_aside(&d, 5, 100 * DAY + 1).unwrap();
        }
        std::fs::write(path(&d, 6), b"third").unwrap();
        set_aside(&d, 6, 101 * DAY).unwrap();
        assert!(files(&d).is_empty());
        assert_eq!(unlisted(&d), (3, 16));
        remove_unlisted(&d, 100 * DAY, |_| true);
        assert_eq!(unlisted(&d).0, 3);
        remove_unlisted(&d, 101 * DAY, |_| false);
        assert_eq!(unlisted(&d).0, 3);
        remove_unlisted(&d, 101 * DAY, |_| true);
        assert_eq!(unlisted(&d), (1, 5));
    }

    #[test]
    fn frames_come_back_in_order() {
        let d = idn_common::testing::TempDir::new("voice-rec");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&talks(&[7])).unwrap();
        r.frame(&packet(b"one"));
        r.frame(&packet(b""));
        r.frame(&packet(&[9u8; 300]));
        assert_eq!(finish_all(r), [2]);
        let f = read(&d, 7).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].1, b"one");
        assert_eq!(f[1].1.len(), 300);
        assert!(f[1].0 >= f[0].0);
        // Read one by one: the same frames.
        let one_by_one: Vec<(u32, Vec<u8>)> =
            Frames::open(&d, 7).unwrap().map(Result::unwrap).collect();
        assert_eq!(one_by_one, f);
        // A frame cut short at the end is left out.
        let mut b = std::fs::read(path(&d, 7)).unwrap();
        b.truncate(b.len() - 10);
        std::fs::write(path(&d, 7), &b).unwrap();
        assert_eq!(Frames::open(&d, 7).unwrap().count(), 1);
        remove(&d, 7);
        assert!(Frames::open(&d, 7).is_err());
        assert!(read(&d, 7).is_err());
    }

    /// Frames left out of a recording (past the size it may have, the writer behind) mark it
    /// cut short, ending where its sound does, and count it once; one ended before the
    /// loss is whole.
    #[test]
    fn frames_left_out_mark_the_recording_cut_short() {
        let d = idn_common::testing::TempDir::new("voice-rec-lost");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&talks(&[1, 2])).unwrap();
        r.frame(&packet(&[0xF8, 1]));
        // (An empty packet is no sound lost.)
        r.frame(&packet(b""));
        let whole = r.finish_one(1).unwrap();
        r.bytes = MAX_BYTES + 1;
        r.frame(&packet(&[0xF8, 2]));
        r.frame(&packet(&[0xF8, 3]));
        assert_eq!((r.frames, r.lost.load(Ordering::Relaxed)), (1, 2));
        let got = whole.wait();
        assert_eq!((got.frames, got.cut_short), (1, false));
        // As a stop leaves it, its entry not written yet.
        w.settle();
        assert!(rebuilt(&d, 2).unwrap().unwrap().cut_short);
        let got = r.finish().pop().unwrap().wait();
        assert_eq!((got.frames, got.cut_short), (1, true));
        assert_eq!(w.cut_short(), 1);
    }

    /// The writer's queue full (a disk that stands still): the frame is left out, counted.
    #[test]
    fn a_frame_the_queue_cant_take_is_counted() {
        let d = idn_common::testing::TempDir::new("voice-rec-behind");
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let w = Writer::with_files(&d, 1, None, Arc::default(), move |p| {
            let _ = wait.recv();
            File::create(p)
        })
        .unwrap();
        let mut r = w.begin(&talks(&[1])).unwrap();
        // The queue's one place is taken by the file to make or, once the writer waits in
        // that, by a frame: of three frames one goes in at most.
        for n in 0..3 {
            r.frame(&packet(&[0xF8, n]));
        }
        let lost = r.lost.load(Ordering::Relaxed);
        assert!(lost >= 2, "{lost}");
        assert_eq!(r.frames + lost, 3);
        drop(go);
        // (One more, so that the file isn't empty.)
        let end = Instant::now() + Duration::from_secs(10);
        while r.frames == 0 {
            assert!(Instant::now() < end, "the writer never took a frame");
            r.frame(&packet(&[0xF8, 9]));
            std::thread::sleep(Duration::from_millis(5));
        }
        let got = r.finish().pop().unwrap().wait();
        assert!(got.frames >= 1 && got.cut_short);
        assert_eq!(w.cut_short(), 1);
    }

    #[test]
    fn a_file_that_cant_be_made_holds_nothing() {
        let d = idn_common::testing::TempDir::new("voice-rec-nofile");
        // (`rec` a file, not a folder: the recording's file can't be made.)
        std::fs::write(d.join("rec"), b"").unwrap();
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&talks(&[8])).unwrap();
        r.frame(&packet(b"one"));
        assert_eq!(r.frames, 1);
        assert_eq!(finish_all(r), [0]);
        assert!(read(&d, 8).is_err());
    }

    #[test]
    fn one_talk_into_several_recordings_writes_each_the_same_frames() {
        let d = idn_common::testing::TempDir::new("voice-rec-many");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&talks(&[1, 2, 3])).unwrap();
        assert_eq!(r.ids(), [1, 2, 3]);
        r.frame(&packet(b"a"));
        r.frame(&packet(b"bc"));
        let ends = r.finish();
        let ids: Vec<u64> = ends.iter().map(Finishing::id).collect();
        assert_eq!(ids, [1, 2, 3]);
        let frames: Vec<u32> = ends.into_iter().map(|f| f.wait().frames).collect();
        assert_eq!(frames, [2, 2, 2]);
        for id in [1, 2, 3] {
            let f: Vec<Vec<u8>> = read(&d, id).unwrap().into_iter().map(|x| x.1).collect();
            assert_eq!(f, [b"a".to_vec(), b"bc".to_vec()]);
        }
    }

    #[test]
    fn a_recording_with_no_frames_is_gone() {
        let d = idn_common::testing::TempDir::new("voice-rec-empty");
        let w = Writer::start(&d).unwrap();
        let r = w.begin(&talks(&[4])).unwrap();
        assert_eq!(finish_all(r), [0]);
        assert!(!path(&d, 4).exists());
    }

    #[test]
    fn two_talks_share_one_writer() {
        let d = idn_common::testing::TempDir::new("voice-rec-two");
        let w = Writer::start(&d).unwrap();
        let mut a = w.begin(&talks(&[10])).unwrap();
        let mut b = w.begin(&talks(&[11])).unwrap();
        a.frame(&packet(b"x"));
        b.frame(&packet(b"y"));
        b.frame(&packet(b"z"));
        assert_eq!(finish_all(b), [2]);
        a.frame(&packet(b"w"));
        assert_eq!(finish_all(a), [2]);
        assert_eq!(read(&d, 10).unwrap().len(), 2);
        assert_eq!(read(&d, 11).unwrap().len(), 2);
    }
}
