//! Recordings (§V.7): each transmission's Opus frames as they were sent, in a file of its
//! own (`rec/ID.vfr`): each frame its time from the start (ms, u32 LE), its length (u16
//! LE) and its bytes.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    /// A recording's end: its file closed, the frames it holds sent back (0: none, the
    /// file is gone).
    Finish(u64, SyncSender<u32>),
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
}

impl Writer {
    /// The writer of recordings in `dir`'s `rec` folder, its queue [`WRITER_QUEUE`] long.
    pub fn start(dir: &Path) -> io::Result<Writer> {
        Self::with_queue(dir, WRITER_QUEUE)
    }

    /// [`Writer::start`] with a queue of `queue` (1 at least).
    pub fn with_queue(dir: &Path, queue: usize) -> io::Result<Writer> {
        let (tx, rx) = sync_channel::<Msg>(queue.max(1));
        let dir = dir.to_path_buf();
        std::thread::Builder::new()
            .name("idn-voice-rec".into())
            .spawn(move || write_all(&dir, rx))?;
        Ok(Writer { tx })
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

    /// Waits until its file is written: the frames the file holds. 0 when the file
    /// couldn't be made or written (it is gone then). This waits for the disk (and for the
    /// writer's queue), so it is never called under the hub's lock: the store's writer
    /// calls it
    /// ([`Store::put_transmission_when_recorded`](crate::store::Store::put_transmission_when_recorded)).
    pub fn wait(self) -> u32 {
        let (done_tx, done) = sync_channel::<u32>(1);
        if self.tx.send(Msg::Finish(self.id, done_tx)).is_err() {
            return 0;
        }
        // (A writer that ended without a word, a panic: nothing kept.)
        done.recv().unwrap_or(0)
    }
}

/// The writer's thread: every recording's file, until the queue's senders are all gone.
/// A file still open then (a talk the hub never ended, the hub dropped) is left as it is:
/// never indexed, it is removed at the next start.
fn write_all(dir: &Path, rx: Receiver<Msg>) {
    // Each file being written: the file (none: it couldn't be made) and its frames.
    let mut open: HashMap<u64, (Option<BufWriter<File>>, u32)> = HashMap::new();
    while let Ok(m) = rx.recv() {
        match m {
            Msg::Open(id) => {
                let p = path(dir, id);
                let file = p
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| File::create(&p));
                open.insert(id, (file.ok().map(BufWriter::new), 0));
            }
            Msg::Frame { ids, ms, data } => {
                let mut head = [0u8; 6];
                head[..4].copy_from_slice(&ms.to_le_bytes());
                head[4..].copy_from_slice(&(data.len() as u16).to_le_bytes());
                for id in ids.iter() {
                    if let Some((Some(f), written)) = open.get_mut(id)
                        && f.write_all(&head).and_then(|()| f.write_all(&data)).is_ok()
                    {
                        *written += 1;
                    }
                }
            }
            Msg::Finish(id, done) => {
                // (The writer tells how many frames the file holds, 0 when it couldn't
                // be made or written: a file it couldn't make counted frames all the
                // same, and a recording was listed with none.)
                let kept = match open.remove(&id) {
                    Some((Some(mut f), written)) => {
                        (f.flush().is_ok() && written > 0).then_some(written)
                    }
                    _ => None,
                };
                // (Nothing in it: gone.)
                if kept.is_none() {
                    let _ = std::fs::remove_file(path(dir, id));
                }
                let _ = done.send(kept.unwrap_or(0));
            }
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
        r.finish().into_iter().map(Finishing::wait).collect()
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
        let frames: Vec<u32> = ends.into_iter().map(Finishing::wait).collect();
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
