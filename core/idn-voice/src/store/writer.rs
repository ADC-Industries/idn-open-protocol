//! The store's writer: messages, recordings' entries and SOS records written down on a
//! thread of its own, in the order they were handed in. What can't be written (the
//! database restarting, a full disk) is kept and tried again until it is; meanwhile it is
//! also kept in a file of Voice's folder ([`WAITING_FILE`]), taken up at the next start
//! if Voice stops before the store works again.

use super::{
    CLIP_UPLOADS, MESSAGES, META, Message, PEAKS, SOS_LOG, SosRecord, TRANSMISSIONS, Transmission,
    db_err, message_key, meta_u64,
};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What waited for the store when Voice stopped (or while the store fails), in Voice's
/// folder: one JSON object a line, in order. Gone once all of it is written.
pub const WAITING_FILE: &str = "waiting.jsonl";

/// Entries written in one transaction at most.
const BATCH: usize = 256;

/// How what the store can't take now is kept and tried again.
#[derive(Debug, Clone)]
pub struct WriteSettings {
    /// The first wait after a write failed (500 ms); each next one twice the last, up to
    /// [`retry_max`](Self::retry_max) (15 s).
    pub retry_first: Duration,
    pub retry_max: Duration,
    /// The most kept waiting, bytes of memory, about (32 MB). Past it a text message is
    /// refused (its sender is told); recordings' entries and SOS records are kept up to
    /// twice as much, then lost (counted, logged).
    pub waiting_max: u64,
    /// How long a stop goes on trying before it leaves what waits to
    /// [`WAITING_FILE`] (2 s).
    pub stop_wait: Duration,
}

impl Default for WriteSettings {
    fn default() -> Self {
        WriteSettings {
            retry_first: Duration::from_millis(500),
            retry_max: Duration::from_secs(15),
            waiting_max: 32 << 20,
            stop_wait: Duration::from_secs(2),
        }
    }
}

/// How the writing goes (the status's `store`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WriteStatus {
    /// Messages, recordings' entries and SOS records not written yet.
    pub waiting: u64,
    /// Since when writing fails (ms); none while it works.
    pub failing_since_ms: Option<i64>,
    /// Why, while it fails.
    pub last_error: Option<String>,
    /// Recordings' entries and SOS records lost since the start: more waited than is
    /// kept.
    pub lost: u64,
}

/// What the store and its writer share.
#[derive(Default)]
pub(super) struct Shared {
    waiting: AtomicU64,
    bytes: AtomicU64,
    lost: AtomicU64,
    /// Since when writing fails, and why.
    failing: Mutex<Option<(i64, String)>>,
    /// A test's store that takes no write.
    #[cfg(test)]
    pub(super) refuse: std::sync::atomic::AtomicBool,
}

impl Shared {
    pub(super) fn status(&self) -> WriteStatus {
        let failing = self.failing.lock_ok().clone();
        WriteStatus {
            waiting: self.waiting.load(Ordering::Relaxed),
            failing_since_ms: failing.as_ref().map(|f| f.0),
            last_error: failing.map(|f| f.1),
            lost: self.lost.load(Ordering::Relaxed),
        }
    }

    /// Whether `size` more may wait, `most` bytes at most; counted when so.
    pub(super) fn room(&self, size: u64, most: u64) -> bool {
        let took = self
            .bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |b| {
                b.checked_add(size).filter(|b| *b <= most)
            })
            .is_ok();
        if took {
            self.waiting.fetch_add(1, Ordering::Relaxed);
        }
        took
    }

    /// One of `size` bytes no longer waits.
    fn done(&self, size: u64) {
        self.bytes.fetch_sub(size, Ordering::Relaxed);
        self.waiting.fetch_sub(1, Ordering::Relaxed);
    }

    /// One lost: how many now.
    pub(super) fn lose(&self) -> u64 {
        self.lost.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// What is told of each recording indexed: its id. Set once; while it is, each recording
/// is also marked to be sent to the bucket (`CLIP_UPLOADS`) in the write that indexes it.
pub(super) type Recorded = Arc<OnceLock<Box<dyn Fn(u64) + Send + Sync>>>;

/// What is written down.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "what", content = "is", rename_all = "snake_case")]
pub(super) enum Entry {
    Message(Message),
    Transmission(Box<Transmission>),
    /// A transmission whose sound was just recorded: told to the hooks once written.
    Recorded(Box<Transmission>),
    Sos(Box<SosRecord>),
}

impl Entry {
    /// The memory it takes, bytes, about.
    pub(super) fn size(&self) -> u64 {
        let text = match self {
            Entry::Message(m) => m.text.len() + m.conv.len() + m.from.len(),
            Entry::Transmission(t) | Entry::Recorded(t) => {
                t.from.len()
                    + t.to.iter().map(String::len).sum::<usize>()
                    + t.peaks.as_ref().map_or(0, |p| p.pairs.len())
            }
            Entry::Sos(r) => r.text.len(),
        };
        text as u64 + ENTRY_SIZE
    }
}

/// An entry's memory beside its texts, bytes, about; and that of a recording not ended.
pub(super) const ENTRY_SIZE: u64 = 512;

/// One entry waiting to be written.
struct Item {
    entry: Entry,
    /// Its bytes as counted in [`Shared`].
    size: u64,
    /// From before the last stop: it never takes the place of a newer one in the store.
    again: bool,
}

/// What the writer does.
pub(super) enum Job {
    /// An entry, with its size as counted.
    Entry(Entry, u64),
    /// A transmission whose recording is still being written: run (outside the write)
    /// to wait for it, the transmission to keep or none. With the size counted for it;
    /// none: there was no room, it is waited for and left out.
    Recorded(
        Box<dyn FnOnce() -> Option<Transmission> + Send>,
        Option<u64>,
    ),
    /// What waited at the last stop, to be written now ([`Writer::held`]).
    TakeUp,
    /// Answered once everything handed in before is written, or with why it isn't.
    Flush(SyncSender<Result<(), String>>),
}

/// What waited at the last stop, as [`waiting_in`] found it.
#[derive(Default)]
pub(super) struct Waited {
    /// What could be read, in order.
    pub(super) entries: Vec<Entry>,
    /// [`WAITING_FILE`] still holds what couldn't be read, kept nowhere else: it is
    /// neither removed nor written over.
    pub(super) unread: bool,
}

/// What [`WAITING_FILE`] in `dir` holds. A file that can't be read is moved beside it under
/// a name of its own (`waiting.unread-SECS-PID-N`), one with lines that can't be read is
/// copied there; where neither can be done it is left alone ([`Waited::unread`]). Said
/// either way. (The copy of a file that couldn't be read failed for the same reason, and
/// the file was then removed with all that waited in it.)
pub(super) fn waiting_in(dir: &Path, log_name: Option<&str>) -> Waited {
    let file = dir.join(WAITING_FILE);
    // Whether what can't be read is kept under `aside` now.
    let said = |why: &str, aside: &Path, kept: io::Result<()>| {
        let aside = aside.file_name().unwrap_or_default().to_string_lossy();
        let then = match &kept {
            Ok(()) => format!("kept as {aside}"),
            Err(e) => format!("left as it is: it can't be kept as {aside}: {e}"),
        };
        crate::log_as(log_name, &format!("voice: {WAITING_FILE}: {why} ({then})"));
        kept.is_ok()
    };
    let text = match read_waiting(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Waited::default(),
        Err(e) => {
            // (Moved, not copied: that needs no read.)
            let aside = unread_name(dir);
            let kept = said(&e.to_string(), &aside, std::fs::rename(&file, &aside));
            return Waited {
                entries: Vec::new(),
                unread: !kept,
            };
        }
    };
    let mut bad = 0;
    let entries: Vec<Entry> = text
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_slice(l).map_err(|_| bad += 1).ok())
        .collect();
    let mut unread = false;
    if bad > 0 {
        let aside = unread_name(dir);
        let why = format!("{bad} lines can't be read");
        unread = !said(&why, &aside, std::fs::write(&aside, &text));
    }
    Waited { entries, unread }
}

/// `file` read, tried again twice on an error but "not found" (a passing one).
fn read_waiting(file: &Path) -> io::Result<Vec<u8>> {
    for pause_ms in [20, 80] {
        match std::fs::read(file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                std::thread::sleep(Duration::from_millis(pause_ms));
            }
            r => return r,
        }
    }
    std::fs::read(file)
}

/// A name in `dir` no other file has, for what of [`WAITING_FILE`] can't be read.
fn unread_name(dir: &Path) -> PathBuf {
    let (secs, pid) = (idn_common::epoch::secs(), std::process::id());
    let mut n = 0u32;
    loop {
        let p = dir.join(format!("waiting.unread-{secs}-{pid}-{n}"));
        if std::fs::symlink_metadata(&p).is_err() {
            return p;
        }
        n += 1;
    }
}

/// The writer's thread.
pub(super) struct Writer {
    pub(super) kv: idn_store::Store,
    pub(super) settings: WriteSettings,
    /// Voice's folder, for [`WAITING_FILE`]; none: what waits is in memory alone.
    pub(super) dir: Option<PathBuf>,
    pub(super) log_name: Option<String>,
    pub(super) shared: Arc<Shared>,
    /// Told each recording to be sent to the bucket, then each one indexed.
    pub(super) to_send: Recorded,
    pub(super) to_tell: Recorded,
    /// The recordings whose sound is on this machine: each one handed in.
    pub(super) here: super::SoundsHere,
    /// What waited at the last stop, until it is asked for ([`Job::TakeUp`]).
    pub(super) held: Vec<Entry>,
    /// What isn't written yet, in order.
    pending: VecDeque<Item>,
    /// [`WAITING_FILE`] is this run's to change: it was written, or taken up, since the
    /// start.
    ours: bool,
    /// [`Waited::unread`]: it can't be this run's until that is kept elsewhere.
    unread: bool,
    /// What waits changed since the file was written.
    changed: bool,
}

impl Writer {
    pub(super) fn new(
        kv: idn_store::Store,
        settings: WriteSettings,
        dir: Option<PathBuf>,
        log_name: Option<String>,
        waited: Waited,
    ) -> Writer {
        Writer {
            kv,
            settings,
            dir,
            log_name,
            shared: Arc::default(),
            to_send: Recorded::default(),
            to_tell: Recorded::default(),
            here: super::SoundsHere::default(),
            held: waited.entries,
            pending: VecDeque::new(),
            ours: false,
            unread: waited.unread,
            changed: false,
        }
    }

    fn log(&self, msg: &str) {
        crate::log_as(self.log_name.as_deref(), &format!("voice: {msg}"));
    }

    /// The loop, until the store lets go of its end of `rx`: the jobs waiting written
    /// together; a write that fails tried again after a wait that grows, while more is
    /// taken in behind it. A flush is answered at once meanwhile, never held up.
    pub(super) fn run(mut self, rx: mpsc::Receiver<Job>) {
        let mut backoff = Backoff::new(self.settings.retry_first, self.settings.retry_max);
        // When the write that failed is tried again; none: nothing waits.
        let mut retry: Option<(Instant, String)> = None;
        loop {
            let job = match &retry {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some((at, _)) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            let mut answers = Vec::new();
            match job {
                Ok(j) => {
                    self.take(j, &mut answers);
                    for j in rx.try_iter().take(BATCH - 1) {
                        self.take(j, &mut answers);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return self.stop(),
            }
            let not_due = retry
                .as_ref()
                .filter(|(at, _)| *at > Instant::now())
                .map(|(_, why)| why.clone());
            let result = match not_due {
                Some(why) => Err(why),
                None => {
                    let r = self.write_pending();
                    retry = match &r {
                        Ok(()) => {
                            backoff.reset();
                            None
                        }
                        Err(e) => Some((Instant::now() + backoff.next(), e.clone())),
                    };
                    r
                }
            };
            for a in answers {
                let _ = a.send(result.clone());
            }
        }
    }

    /// The store is let go of: what waits tried for `stop_wait` more, then left to the
    /// file.
    fn stop(mut self) {
        let mut backoff = Backoff::new(self.settings.retry_first, self.settings.retry_max);
        let until = Instant::now() + self.settings.stop_wait;
        while let Err(e) = self.write_pending() {
            let wait = backoff.next();
            // (Not once the database gave no answer: it isn't asked again.)
            if Instant::now() + wait < until && !self.kv.gave_up() {
                std::thread::sleep(wait);
                continue;
            }
            let n = self.pending.len();
            if self.ours && !self.changed {
                self.log(&format!(
                    "{n} messages, recordings and SOS records not written at the stop ({e}): \
                     kept in {WAITING_FILE} for the next start"
                ));
            } else {
                self.log(&format!(
                    "{n} messages, recordings and SOS records lost at the stop ({e})"
                ));
            }
            return;
        }
    }

    /// Job `j` taken in: its entry last in what waits, a flush among `answers`.
    fn take(&mut self, j: Job, answers: &mut Vec<SyncSender<Result<(), String>>>) {
        match j {
            Job::Entry(entry, size) => self.push(entry, size, false),
            // (Waited for here, so no transaction stays open on it.)
            Job::Recorded(wait, size) => match (wait(), size) {
                (Some(t), Some(size)) => self.push(Entry::Recorded(Box::new(t)), size, false),
                (None, Some(size)) => self.shared.done(size),
                (_, None) => {}
            },
            Job::TakeUp => {
                self.ours = !self.unread;
                for entry in std::mem::take(&mut self.held) {
                    let size = entry.size();
                    // (Kept whatever the limit: it was within it before the stop.)
                    self.shared.room(size, u64::MAX);
                    self.push(entry, size, true);
                }
            }
            Job::Flush(a) => answers.push(a),
        }
    }

    fn push(&mut self, entry: Entry, size: u64, again: bool) {
        // (Now, not once it is written: while it waits for the store its file is needed too.)
        if let Entry::Transmission(t) | Entry::Recorded(t) = &entry
            && t.object.is_none()
        {
            self.here.add(t.id);
        }
        self.pending.push_back(Item { entry, size, again });
        self.changed = true;
    }

    /// Everything that waits written, [`BATCH`] a transaction, or why not: what isn't
    /// written stays, in its order.
    fn write_pending(&mut self) -> Result<(), String> {
        while !self.pending.is_empty() {
            let n = self.pending.len().min(BATCH);
            if let Err(e) = self.commit(n) {
                let e = e.to_string();
                self.failed(&e);
                return Err(e);
            }
            self.changed = true;
            for i in self.pending.drain(..n) {
                self.shared.done(i.size);
                if let Entry::Recorded(t) = &i.entry {
                    // (Listed: its file needs its note no more.)
                    if let Some(d) = &self.dir {
                        crate::record::remove_note(d, t.id);
                    }
                    for hook in [&self.to_send, &self.to_tell] {
                        if let Some(h) = hook.get() {
                            h(t.id);
                        }
                    }
                }
            }
        }
        self.all_written();
        Ok(())
    }

    /// The first `n` that wait, in one transaction.
    fn commit(&self, n: usize) -> io::Result<()> {
        #[cfg(test)]
        if self.shared.refuse.load(Ordering::SeqCst) {
            return Err(db_err("the store takes no write"));
        }
        // A bucket set: each recording indexed now is marked to be sent, in this same
        // write (sent again after a restart until its upload is confirmed).
        let mark = self.to_send.get().is_some();
        self.kv.write(|w| {
            let next_at_least = |key: &str, next: u64| -> io::Result<()> {
                if meta_u64(w.get(META, key)?) < next {
                    w.insert(META, key, next.to_le_bytes().as_slice())?;
                }
                Ok(())
            };
            for i in self.pending.iter().take(n) {
                match &i.entry {
                    Entry::Message(m) => {
                        let v = serde_json::to_vec(m).map_err(db_err)?;
                        let k = message_key(&m.conv, m.seq);
                        w.insert(MESSAGES, k.as_slice(), v.as_slice())?;
                        next_at_least("next_message", m.seq + 1)?;
                    }
                    Entry::Transmission(t) | Entry::Recorded(t) => {
                        next_at_least("next_transmission", t.id + 1)?;
                        if i.again && w.get(TRANSMISSIONS, &t.id)?.is_some() {
                            continue;
                        }
                        let v = serde_json::to_vec(t).map_err(db_err)?;
                        w.insert(TRANSMISSIONS, &t.id, v.as_slice())?;
                        // (Put whole in place of one there may be; one just recorded has a
                        // number no other had.)
                        if matches!(i.entry, Entry::Transmission(_)) {
                            w.remove(PEAKS, &t.id)?;
                        }
                        if mark && matches!(i.entry, Entry::Recorded(_)) {
                            w.insert(CLIP_UPLOADS, &t.id, &[][..])?;
                        }
                    }
                    Entry::Sos(r) => {
                        next_at_least("next_sos", r.key + 1)?;
                        let acknowledged = || -> io::Result<bool> {
                            Ok(w.get(SOS_LOG, &r.key)?
                                .and_then(|v| serde_json::from_slice::<SosRecord>(&v).ok())
                                .is_some_and(|x| x.ack_ms.is_some()))
                        };
                        if i.again && acknowledged()? {
                            continue;
                        }
                        let v = serde_json::to_vec(r).map_err(db_err)?;
                        w.insert(SOS_LOG, &r.key, v.as_slice())?;
                    }
                }
            }
            Ok(())
        })
    }

    /// A write failed: said once, and what waits kept in the file too.
    fn failed(&mut self, e: &str) {
        let first = {
            let mut f = self.shared.failing.lock_ok();
            match f.as_mut() {
                Some(f) => {
                    e.clone_into(&mut f.1);
                    false
                }
                None => {
                    *f = Some((crate::hub::now_ms(), e.to_owned()));
                    true
                }
            }
        };
        if first {
            self.log(&format!(
                "writing messages and recordings: {e} (kept, tried again until it works)"
            ));
        }
        if self.changed {
            match self.save() {
                Ok(()) => {}
                Err(e) if first => self.log(&format!("{WAITING_FILE}: {e}")),
                Err(_) => {}
            }
        }
    }

    /// Nothing waits: the file is gone (but for what the last stop left, not taken up
    /// yet), and writing that failed works again.
    fn all_written(&mut self) {
        if let Some((since, _)) = self.shared.failing.lock_ok().take() {
            let s = (crate::hub::now_ms() - since).max(0) / 1000;
            self.log(&format!(
                "writing messages and recordings works again (after {s} s): all that waited is \
                 written"
            ));
        }
        if self.ours {
            let r = if self.held.is_empty() {
                self.dir.as_deref().map_or(Ok(()), |d| {
                    match std::fs::remove_file(d.join(WAITING_FILE)) {
                        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                        _ => Ok(()),
                    }
                })
            } else {
                self.save()
            };
            match r {
                Ok(()) => self.ours = false,
                Err(e) => self.log(&format!("{WAITING_FILE}: {e}")),
            }
        }
        self.changed = false;
    }

    /// What waits written into the file, in place of what it held.
    fn save(&mut self) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        if self.unread {
            // (What it holds that can't be read isn't written over: moved aside first.)
            match std::fs::rename(dir.join(WAITING_FILE), unread_name(dir)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => self.unread = false,
            }
        }
        let part = dir.join("waiting.part");
        let mut f = io::BufWriter::new(std::fs::File::create(&part)?);
        for e in self
            .held
            .iter()
            .chain(self.pending.iter().map(|i| &i.entry))
        {
            serde_json::to_writer(&mut f, e)?;
            f.write_all(b"\n")?;
        }
        f.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        std::fs::rename(&part, dir.join(WAITING_FILE))?;
        self.ours = true;
        self.changed = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Store;
    use super::*;

    fn quick() -> WriteSettings {
        WriteSettings {
            retry_first: Duration::from_millis(10),
            retry_max: Duration::from_millis(40),
            stop_wait: Duration::from_millis(50),
            ..WriteSettings::default()
        }
    }

    fn dir(name: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("voice-writer-{name}"))
    }

    /// The files kept beside [`WAITING_FILE`] for what couldn't be read of it.
    fn unread(d: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.starts_with("waiting.unread-")
            })
            .collect()
    }

    /// The store opened, what waited taken up and written, and closed.
    fn run(d: &Path) -> Store {
        let s = Store::open_with(d, None, quick()).unwrap();
        s.take_up_waiting();
        s.flush().unwrap();
        s
    }

    /// A line of the file: a message in channel 1.
    fn line(text: &str) -> String {
        let m = {
            let d = dir("line");
            let s = Store::open_with(&d, None, quick()).unwrap();
            s.add_message("c:1", "ann", text, 1).unwrap()
        };
        serde_json::to_string(&Entry::Message(m)).unwrap()
    }

    /// A file that can't be read (here a folder in its place) is kept under another name
    /// once the store has written everything, not removed.
    #[test]
    fn a_waiting_file_that_cant_be_read_is_kept() {
        let d = dir("unread");
        std::fs::create_dir(d.join(WAITING_FILE)).unwrap();
        std::fs::write(d.join(WAITING_FILE).join("in it"), b"kept").unwrap();
        drop(run(&d));
        assert!(!d.join(WAITING_FILE).exists());
        let kept = unread(&d);
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(kept[0].join("in it")).unwrap(), b"kept");
    }

    /// Lines that can't be read are kept, those of a second such file beside the first's;
    /// the others are written.
    #[test]
    fn lines_that_cant_be_read_are_kept_each_time() {
        let d = dir("bad-lines");
        let good = line("late");
        for bad in ["first", "second"] {
            std::fs::write(d.join(WAITING_FILE), format!("{good}\n{bad}\n")).unwrap();
            let s = run(&d);
            assert_eq!(s.history("c:1", 10).unwrap()[0].text, "late");
            assert!(!d.join(WAITING_FILE).exists());
        }
        let mut kept: Vec<String> = unread(&d)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [format!("{good}\nfirst\n"), format!("{good}\nsecond\n")]
        );
    }

    /// A file whose unread lines could be kept nowhere else is neither removed once all is
    /// written nor written over while the store takes nothing: it is moved aside first.
    #[test]
    fn a_file_not_kept_elsewhere_is_never_lost() {
        let d = dir("left");
        let s = Store::open_with(&d, None, quick()).unwrap();
        std::fs::write(d.join(WAITING_FILE), "not read\n").unwrap();
        let waited = Waited {
            entries: Vec::new(),
            unread: true,
        };
        let mut w = Writer::new(
            s.kv.clone(),
            quick(),
            Some(d.path().to_path_buf()),
            None,
            waited,
        );
        w.take(Job::TakeUp, &mut Vec::new());
        w.write_pending().unwrap();
        assert!(d.join(WAITING_FILE).exists());
        w.shared.refuse.store(true, Ordering::SeqCst);
        let entry: Entry = serde_json::from_str(&line("waits")).unwrap();
        let size = entry.size();
        w.shared.room(size, u64::MAX);
        w.take(Job::Entry(entry, size), &mut Vec::new());
        assert!(w.write_pending().is_err());
        let now = std::fs::read_to_string(d.join(WAITING_FILE)).unwrap();
        assert!(now.contains("waits"));
        let kept = unread(&d);
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), "not read\n");
    }
}
