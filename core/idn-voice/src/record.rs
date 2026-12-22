//! Recordings (§V.7): each transmission's Opus frames as they were sent, in a file of its
//! own (`rec/ID.vfr`): each frame its time from the start (ms, u32 LE), its length (u16
//! LE) and its bytes. A file no entry names is moved aside at a start ([`set_aside`]),
//! never deleted there.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;

/// The file of transmission `id` in `dir`.
pub fn path(dir: &Path, id: u64) -> PathBuf {
    dir.join("rec").join(format!("{id}.vfr"))
}

/// The most one recording holds (about 30 minutes of speech): a talker streaming large
/// packets wrote gigabytes a minute.
const MAX_BYTES: u64 = 16 << 20;

/// What the recordings' writer queue holds at most (files to make, frames, ends) for the
/// whole hub; frames past it are left out of their recordings. Room for about 100 talkers'
/// 20 ms frames during a 1.5 s stall of the disk.
pub const WRITER_QUEUE: usize = 8192;

enum Msg {
    /// A recording's file to make.
    Open(u64),
    /// One frame for each of the files `ids` (a talk's recordings: the same frames).
    Frame {
        ids: Arc<[u64]>,
        ms: u32,
        data: Arc<[u8]>,
    },
    /// A recording's end: its file closed, what it holds sent back.
    Finish(u64, SyncSender<Written>),
}

/// What a recording's file holds once closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Written {
    /// Its frames; 0: none, the file is gone.
    pub frames: u32,
    /// Where its last frame ends, ms from the talk's start.
    pub end_ms: u32,
    /// The disk took no more before the talk ended: it holds the talk up to its last
    /// whole frame.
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
    /// Recordings the disk didn't take whole, since the start.
    cut_short: Arc<AtomicU64>,
}

impl Writer {
    /// The writer of recordings in `dir`'s `rec` folder, its queue [`WRITER_QUEUE`] long.
    pub fn start(dir: &Path) -> io::Result<Writer> {
        Self::with_queue(dir, WRITER_QUEUE, None)
    }

    /// [`Writer::start`] with a queue of `queue` (1 at least), its log lines after
    /// `log_name`.
    pub fn with_queue(dir: &Path, queue: usize, log_name: Option<String>) -> io::Result<Writer> {
        Self::with_files(dir, queue, log_name, |p| File::create(p))
    }

    /// [`Writer::with_queue`] with each file made by `make`.
    fn with_files<F: Cut>(
        dir: &Path,
        queue: usize,
        log_name: Option<String>,
        make: impl Fn(&Path) -> io::Result<F> + Send + 'static,
    ) -> io::Result<Writer> {
        let (tx, rx) = sync_channel::<Msg>(queue.max(1));
        let dir = dir.to_path_buf();
        let cut_short = Arc::new(AtomicU64::new(0));
        let count = cut_short.clone();
        std::thread::Builder::new()
            .name("idn-voice-rec".into())
            .spawn(move || write_all(&dir, rx, make, log_name.as_deref(), &count))?;
        Ok(Writer { tx, cut_short })
    }

    /// Recordings the disk didn't take whole since the start: cut short, or not kept at
    /// all.
    pub fn cut_short(&self) -> u64 {
        self.cut_short.load(Ordering::Relaxed)
    }

    /// A talk's recordings begin: transmissions `ids`, one file each, given the same
    /// frames (an all-call into several recorded channels: one each, as each channel's
    /// replay lists its own). Never waits: an id whose file can't be queued (the queue
    /// full) is left out; `None` when none could be.
    pub fn begin(&self, ids: &[u64]) -> Option<Recorder> {
        let taken: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|id| self.tx.try_send(Msg::Open(*id)).is_ok())
            .collect();
        (!taken.is_empty()).then(|| Recorder {
            tx: self.tx.clone(),
            ids: taken.into(),
            start: Instant::now(),
            frames: 0,
            bytes: 0,
        })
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
    /// past the 16 MB a recording holds, or when the writer's queue is full.
    pub fn frame(&mut self, data: &Arc<[u8]>) {
        if data.is_empty() || data.len() > u16::MAX as usize || self.bytes > MAX_BYTES {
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
            })
            .collect()
    }
}

/// One recording ended, its file still being written.
pub struct Finishing {
    tx: SyncSender<Msg>,
    id: u64,
}

impl Finishing {
    /// The transmission it is.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Waits until its file is written: what it holds. No frames when the file couldn't be
    /// made or took none (it is gone then). This waits for the disk (and for the
    /// writer's queue), so it is never called under the hub's lock: the store's writer
    /// calls it
    /// ([`Store::put_transmission_when_recorded`](crate::store::Store::put_transmission_when_recorded)).
    pub fn wait(self) -> Written {
        let (done_tx, done) = sync_channel::<Written>(1);
        if self.tx.send(Msg::Finish(self.id, done_tx)).is_err() {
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

/// Frames are given to a file once this many bytes of them wait.
const FILE_BUFFER: usize = 8 << 10;

/// A recording's file being written: whole frames only. The first write that fails ends
/// it, at the last whole frame the disk took.
struct Rec<F> {
    /// None once it ended (or never began: the file couldn't be made).
    file: Option<F>,
    /// Frames not given to the file yet, and where each ends: (in `buf`, ms from the
    /// talk's start).
    buf: Vec<u8>,
    ends: Vec<(usize, u32)>,
    /// The file's whole frames' bytes.
    len: u64,
    written: Written,
}

impl<F: Cut> Rec<F> {
    fn new(file: Option<F>) -> Rec<F> {
        Rec {
            written: Written {
                cut_short: file.is_none(),
                ..Written::default()
            },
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
        let long = crate::ogg::packet_samples(data).unwrap_or(0).div_ceil(48);
        self.ends.push((self.buf.len(), ms.saturating_add(long)));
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
}

/// The writer's thread: every recording's file, until the queue's senders are all gone.
/// A file still open then (a talk the hub never ended, the hub dropped) keeps what it was
/// given: with no entry, it is set aside at the next start. A recording the disk doesn't
/// take whole is said once and counted in `cut_short`.
fn write_all<F: Cut>(
    dir: &Path,
    rx: Receiver<Msg>,
    make: impl Fn(&Path) -> io::Result<F>,
    log_name: Option<&str>,
    cut_short: &AtomicU64,
) {
    let mut open: HashMap<u64, Rec<F>> = HashMap::new();
    let failed = |id: u64, e: io::Error| {
        cut_short.fetch_add(1, Ordering::Relaxed);
        crate::log_as(
            log_name,
            &format!("voice: recording {id}: its file can't be written, it ends here: {e}"),
        );
    };
    while let Ok(m) = rx.recv() {
        match m {
            Msg::Open(id) => {
                let p = path(dir, id);
                let file = p
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| make(&p));
                let file = file.map_err(|e| failed(id, e)).ok();
                open.insert(id, Rec::new(file));
            }
            Msg::Frame { ids, ms, data } => {
                for id in ids.iter() {
                    if let Some(rec) = open.get_mut(id)
                        && let Err(e) = rec.frame(ms, &data)
                    {
                        failed(*id, e);
                    }
                }
            }
            Msg::Finish(id, done) => {
                // (The writer tells how many frames the file holds, 0 when it couldn't
                // be made or written: a file it couldn't make counted frames all the
                // same, and a recording was listed with none.)
                let written = open.remove(&id).map_or(Written::default(), |mut rec| {
                    if let Err(e) = rec.flush() {
                        failed(id, e);
                    }
                    rec.written
                });
                // (Nothing in it: gone.)
                if written.frames == 0 {
                    let _ = std::fs::remove_file(path(dir, id));
                }
                let _ = done.send(written);
            }
        }
    }
    // (Talks the hub never ended: what waits of each is given to its file.)
    for (id, mut rec) in open {
        if let Err(e) = rec.flush() {
            failed(id, e);
        }
    }
}

/// Where files no entry names are moved: a folder for each day (UTC) some were, in
/// `rec/`, so what leaves `rec/` out (a backup, a copy) leaves them out too.
pub const UNLISTED: &str = "unlisted";

/// The numbers of the recordings' files in `dir`'s `rec/`, with their sizes.
pub fn files(dir: &Path) -> Vec<(u64, u64)> {
    let Ok(rd) = std::fs::read_dir(dir.join("rec")) else {
        return Vec::new();
    };
    rd.filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name();
            let id = name.to_str()?.strip_suffix(".vfr")?.parse::<u64>().ok()?;
            Some((id, e.metadata().ok()?.len()))
        })
        .collect()
}

/// A day's folder name, `YYYY-MM-DD` (UTC), of `ms` since 1970.
fn day(ms: i64) -> String {
    let (y, m, d) = idn_common::epoch::civil_from_days(ms.div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Moves recording `id`'s file into [`UNLISTED`]'s folder of the day `now_ms` is in; one
/// of that number there already stays (this one's name gets a number of its own).
pub fn set_aside(dir: &Path, id: u64, now_ms: i64) -> io::Result<PathBuf> {
    let folder = dir.join("rec").join(UNLISTED).join(day(now_ms));
    std::fs::create_dir_all(&folder)?;
    let mut to = folder.join(format!("{id}.vfr"));
    let mut n = 2;
    while to.exists() {
        to = folder.join(format!("{id}-{n}.vfr"));
        n += 1;
    }
    std::fs::rename(path(dir, id), &to)?;
    Ok(to)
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

/// The files set aside: how many, and their bytes.
pub fn unlisted(dir: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    for (_, folder) in unlisted_days(dir) {
        let Ok(rd) = std::fs::read_dir(folder) else {
            continue;
        };
        for m in rd.filter_map(|e| e.ok()?.metadata().ok()) {
            if m.is_file() {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files, bytes)
}

/// Removes the files set aside on a day that ended before `before_ms`.
pub fn remove_unlisted(dir: &Path, before_ms: i64) {
    let first_kept = day(before_ms);
    for (name, folder) in unlisted_days(dir) {
        if name < first_kept {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// A recording's frames: (ms from its start, the Opus packet).
pub fn read(dir: &Path, id: u64) -> io::Result<Vec<(u32, Vec<u8>)>> {
    let mut b = Vec::new();
    std::fs::File::open(path(dir, id))?.read_to_end(&mut b)?;
    let mut out = Vec::new();
    let mut i = 0;
    while i + 6 <= b.len() {
        let ms = u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let n = u16::from_le_bytes(b[i + 4..i + 6].try_into().unwrap()) as usize;
        i += 6;
        if i + n > b.len() {
            break;
        }
        out.push((ms, b[i..i + n].to_vec()));
        i += n;
    }
    Ok(out)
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

pub fn remove(dir: &Path, id: u64) {
    let _ = std::fs::remove_file(path(dir, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(b: &[u8]) -> Arc<[u8]> {
        Arc::from(b)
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
            let w = Writer::with_files(&d, 64 << 10, None, move |p| {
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
            let mut r = w.begin(&[1]).unwrap();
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
            let mut r = w.begin(&[2]).unwrap();
            r.frame(&packet(&p));
            let got = r.finish().pop().unwrap().wait();
            assert_eq!((got.frames, got.cut_short), (1, false));
            assert_eq!(w.cut_short(), 1);
        }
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
        remove_unlisted(&d, 100 * DAY);
        assert_eq!(unlisted(&d).0, 3);
        remove_unlisted(&d, 101 * DAY);
        assert_eq!(unlisted(&d), (1, 5));
    }

    #[test]
    fn frames_come_back_in_order() {
        let d = idn_common::testing::TempDir::new("voice-rec");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&[7]).unwrap();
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

    #[test]
    fn a_file_that_cant_be_made_holds_nothing() {
        let d = idn_common::testing::TempDir::new("voice-rec-nofile");
        // (`rec` a file, not a folder: the recording's file can't be made.)
        std::fs::write(d.join("rec"), b"").unwrap();
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&[8]).unwrap();
        r.frame(&packet(b"one"));
        assert_eq!(r.frames, 1);
        assert_eq!(finish_all(r), [0]);
        assert!(read(&d, 8).is_err());
    }

    #[test]
    fn one_talk_into_several_recordings_writes_each_the_same_frames() {
        let d = idn_common::testing::TempDir::new("voice-rec-many");
        let w = Writer::start(&d).unwrap();
        let mut r = w.begin(&[1, 2, 3]).unwrap();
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
        let r = w.begin(&[4]).unwrap();
        assert_eq!(finish_all(r), [0]);
        assert!(!path(&d, 4).exists());
    }

    #[test]
    fn two_talks_share_one_writer() {
        let d = idn_common::testing::TempDir::new("voice-rec-two");
        let w = Writer::start(&d).unwrap();
        let mut a = w.begin(&[10]).unwrap();
        let mut b = w.begin(&[11]).unwrap();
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
