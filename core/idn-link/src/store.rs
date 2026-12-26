//! Store and forward on disk (idn-link.md §L.6.3), in a redb file through idn-store (crash-safe
//! transactions): the Node's outbox, and the Site Manager's tokens, machines, inbox and
//! the ids it has seen.

use crate::wire::Item;
use idn_common::sync::LockOk as _;
use idn_store::{Store, Table};
use std::io;
use std::path::Path;

/// Items by sequence number (their order of arrival).
const OUTBOX: Table<u64, [u8]> = Table::new("outbox");
/// Counters: `dropped` (items dropped over the limits), `bytes` (the queue's size),
/// `seq` (the last sequence number given).
const COUNTS: Table<str, u64> = Table::new("counts");
/// Commands the Node has taken (idn-site-manager.md §SM.6.3), by item id: `0` while running, then the status
/// and the answer. A command sent again (a Site Manager restart, a retry) is never run
/// twice.
const CLAIMS: Table<[u8], [u8]> = Table::new("claims");
/// The claims in the order they were made (a sequence → the id), to keep the newest.
const CLAIM_ORDER: Table<u64, [u8]> = Table::new("claim_order");
/// Claims kept (the oldest beyond go): the spec's 10 000.
const CLAIMS_KEPT: u64 = 10_000;
/// An answer kept for the same command again, at most (a bigger one is said to have been
/// given: 10 000 × 4 KiB keeps the table under 40 MB).
const ANSWER_KEPT: usize = 4 * 1024;

/// What a command's id says when it arrives.
#[derive(Debug, Clone, PartialEq)]
pub enum Claim {
    /// Never seen: claimed now; run it.
    New,
    /// Claimed before and never answered: it was running when the Node stopped.
    CutShort,
    /// Answered before: the same answer again.
    Answered(u8, Vec<u8>),
}

/// An item's stored form: op, id, time, type and payload as on the wire.
pub fn encode(it: &Item) -> Vec<u8> {
    let mut b = Vec::with_capacity(30 + it.kind.len() + it.payload.len());
    b.push(it.op);
    b.extend_from_slice(&it.id);
    b.extend_from_slice(&it.time_ms.to_le_bytes());
    b.extend_from_slice(&(it.kind.len() as u16).to_le_bytes());
    b.extend_from_slice(it.kind.as_bytes());
    b.extend_from_slice(&it.payload);
    b
}

/// An item back from its stored form ([`encode`]); `None` if it is damaged.
pub fn decode(b: &[u8]) -> Option<Item> {
    if b.len() < 27 {
        return None;
    }
    let tl = u16::from_le_bytes([b[25], b[26]]) as usize;
    let kind = std::str::from_utf8(b.get(27..27 + tl)?).ok()?.to_owned();
    Some(Item {
        op: b[0],
        id: b[1..17].try_into().ok()?,
        time_ms: i64::from_le_bytes(b[17..25].try_into().ok()?),
        kind,
        payload: b[27 + tl..].to_vec(),
    })
}

/// The Node's outbox: what its programs handed it, until the Site Manager has stored it.
/// Bounded by size only, never by age: the machine's clock may jump (a batch computer's
/// often does), and a jump must never delete what is waiting (idn-link.md §L.6.3).
pub struct Outbox {
    /// `None` once closed ([`Outbox::close`]).
    db: std::sync::RwLock<Option<Store>>,
    /// Bytes allowed in the queue; beyond them the oldest values go, then the oldest of
    /// the rest (idn-link.md §L.6.3).
    pub max_bytes: u64,
    /// Items handed over and not yet committed, each with where its answer goes: the
    /// pushes that arrive while a commit runs go in the next one together (one disk sync
    /// for many: a machine with several programs sending at once).
    waiting: std::sync::Mutex<Vec<(Vec<u8>, Answer)>>,
    /// Held by whoever commits.
    committing: std::sync::Mutex<()>,
    /// File offers (`OP_FILE`) dropped over the limit and not yet taken
    /// ([`Outbox::take_dropped_files`]): the copies they offered are kept elsewhere and
    /// must go too.
    dropped_files: std::sync::Mutex<Vec<Item>>,
    /// Tests: [`Outbox::remove_all`] fails (a store that can't write).
    #[cfg(test)]
    pub(crate) fail_removes: std::sync::atomic::AtomicBool,
}

/// A damaged outbox set aside at a start ([`Outbox::open_or_new`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAside {
    /// Where it is now, with what was waiting in it.
    pub file: std::path::PathBuf,
    /// What was wrong with it.
    pub error: String,
}

/// Where a push's sequence number (or why not) goes.
type Answer = std::sync::mpsc::SyncSender<io::Result<u64>>;

/// Default (`[outbox] max_mb` in the machine's own `node.toml`): 1 GB.
pub const OUTBOX_MAX_BYTES: u64 = 1 << 30;

/// How long [`Outbox::close`] waits for a call still under way.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A trim goes this share of the limit below it (1/32: 32 MB of 1 GB), so the pushes
/// after it don't each scan the whole queue again (they did, at the limit).
const TRIM_SLACK: u64 = 32;

impl Outbox {
    /// The database, while open.
    fn db(&self) -> io::Result<Store> {
        self.db
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the link is stopped"))
    }

    /// Lets go of the database (the client stopped): what is in it stays for the next
    /// start; every call from now on is refused. A call still under way on another thread
    /// is waited for, up to [`CLOSE_WAIT`]: the file is free once this returns (a link
    /// started again at once on the same folder found it still open).
    pub fn close(&self) {
        let db = self
            .db
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(db) = db else {
            return;
        };
        let closed = db.probe();
        drop(db);
        let end = std::time::Instant::now() + CLOSE_WAIT;
        while !closed.is_closed() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Opens (or makes) the outbox at `path`, its folder too.
    pub fn open(path: &Path) -> io::Result<Outbox> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let db = Store::open_redb(path)?;
        db.write(|w| {
            w.create_table(OUTBOX)?;
            w.create_table(COUNTS)?;
            w.create_table(CLAIMS)?;
            w.create_table(CLAIM_ORDER)
        })?;
        Ok(Outbox {
            db: std::sync::RwLock::new(Some(db)),
            max_bytes: OUTBOX_MAX_BYTES,
            waiting: std::sync::Mutex::new(Vec::new()),
            committing: std::sync::Mutex::new(()),
            dropped_files: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            fail_removes: Default::default(),
        })
    }

    /// [`open`](Self::open); a damaged file is set aside beside it (`outbox.redb.bad-…`, never
    /// deleted) and a new one begun, with where the damaged one is and what was wrong with
    /// it. (It failed at every start, and the machine was without its link for good.) Only
    /// for damage: a file in use, or on a disk that is full or fails, is the error and stays
    /// where it is, its items with it.
    pub fn open_or_new(path: &Path) -> io::Result<(Outbox, Option<SetAside>)> {
        let error = match Outbox::open(path) {
            Ok(o) => return Ok((o, None)),
            Err(e) if Store::is_damaged(&e) => e.to_string(),
            Err(e) => return Err(e),
        };
        let file = idn_common::fsutil::set_aside(path)?;
        match Outbox::open(path) {
            Ok(o) => Ok((o, Some(SetAside { file, error }))),
            Err(e) => {
                // (Back in its place: the next try finds it, and says so.)
                let _ = std::fs::rename(&file, path);
                Err(e)
            }
        }
    }

    /// Stores an item; returns its sequence number. Returns only once it is on disk. Items
    /// pushed at the same time share a commit (group commit): each caller still returns
    /// only once its own item is on disk, and items keep the order they were handed over.
    pub fn push(&self, it: &Item) -> io::Result<u64> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.waiting.lock_ok().push((encode(it), tx));
        // One committer at a time; whoever gets here commits everything waiting, so a
        // caller may find its item already committed by the one before.
        let _c = self.committing.lock_ok();
        if let Ok(r) = rx.try_recv() {
            return r;
        }
        let batch = std::mem::take(&mut *self.waiting.lock_ok());
        match self.push_all(batch.iter().map(|(e, _)| e.as_slice())) {
            Ok((seqs, bytes)) => {
                for ((_, tx), seq) in batch.iter().zip(seqs) {
                    let _ = tx.send(Ok(seq));
                }
                if bytes > self.max_bytes
                    && let Err(e) = self.trim()
                {
                    idn_open_protocol::log::log(&format!("link: outbox trim: {e}"));
                }
            }
            Err(e) => {
                for (_, tx) in &batch {
                    let _ = tx.send(Err(io::Error::new(e.kind(), e.to_string())));
                }
            }
        }
        rx.recv()
            .unwrap_or_else(|_| Err(io::Error::other("the outbox's commit went away")))
    }

    /// Stores encoded items in one transaction: their sequence numbers, and the bytes
    /// queued after.
    fn push_all<'a>(&self, items: impl Iterator<Item = &'a [u8]>) -> io::Result<(Vec<u64>, u64)> {
        self.db()?.write(|w| {
            let mut seqs = Vec::new();
            // Never reused, even once the queue has emptied: the sender keeps its place by
            // sequence.
            let last = w.last(OUTBOX)?.map_or(0, |(k, _)| k);
            let mut seq = w.get(COUNTS, "seq")?.unwrap_or(0).max(last);
            let mut bytes = w.get(COUNTS, "bytes")?.unwrap_or(0);
            for enc in items {
                seq += 1;
                w.insert(OUTBOX, &seq, enc)?;
                bytes += enc.len() as u64;
                seqs.push(seq);
            }
            w.insert(COUNTS, "seq", &seq)?;
            w.insert(COUNTS, "bytes", &bytes)?;
            Ok((seqs, bytes))
        })
    }

    /// The items of operation `op` waiting, in order (the others aren't decoded).
    pub fn items_of(&self, op: u8) -> io::Result<Vec<Item>> {
        let mut out = Vec::new();
        self.db()?.read(|r| {
            r.scan(OUTBOX, .., false, |_, v| {
                if v.first() == Some(&op)
                    && let Some(it) = decode(&v)
                {
                    out.push(it);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// File offers (`OP_FILE`) dropped over the limit since the last call: whoever keeps
    /// the copies they offered deletes them.
    pub fn take_dropped_files(&self) -> Vec<Item> {
        std::mem::take(&mut *self.dropped_files.lock_ok())
    }

    /// The oldest `n` items after `after` (sequence numbers), in order. (Read as one page
    /// of `n`: a scan's pages are of 512 whole items.)
    pub fn peek(&self, after: u64, n: usize) -> io::Result<Vec<(u64, Item)>> {
        let rows = self.db()?.read(|r| r.range(OUTBOX, after + 1.., n))?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, v)| Some((k, decode(&v)?)))
            .collect())
    }

    /// The oldest items after `after`, in order: at most `n`, and no more than
    /// `max_bytes` of them (each counted as its stored length and 32), at least one however
    /// large. Read one at a time, no further than that: a batch's [`peek`](Self::peek) read
    /// all `n` whole (each up to 16 MiB) to keep the few within the bytes.
    pub fn peek_within(
        &self,
        after: u64,
        n: usize,
        max_bytes: usize,
    ) -> io::Result<Vec<(u64, Item)>> {
        self.db()?.read(|r| {
            let mut out = Vec::new();
            let (mut next, mut bytes) = (after, 0usize);
            while out.len() < n {
                let Some((k, v)) = r.range(OUTBOX, next + 1.., 1)?.pop() else {
                    break;
                };
                bytes = bytes.saturating_add(v.len() + 32);
                if bytes > max_bytes && !out.is_empty() {
                    break;
                }
                next = k;
                if let Some(it) = decode(&v) {
                    out.push((k, it));
                }
            }
            Ok(out)
        })
    }

    /// Forgets an item the Site Manager has stored.
    pub fn remove(&self, seq: u64) -> io::Result<()> {
        self.remove_all(&[seq])
    }

    /// Forgets items the Site Manager has stored, in one commit.
    pub fn remove_all(&self, seqs: &[u64]) -> io::Result<()> {
        if seqs.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        if self.fail_removes.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::other("the store can't write (a test)"));
        }
        self.db()?.write(|w| {
            let mut gone = 0;
            for seq in seqs {
                gone += w.remove(OUTBOX, seq)?.map_or(0, |v| v.len() as u64);
            }
            let bytes = w.get(COUNTS, "bytes")?.unwrap_or(0);
            w.insert(COUNTS, "bytes", &bytes.saturating_sub(gone))
        })
    }

    /// Items waiting.
    pub fn len(&self) -> io::Result<u64> {
        self.db()?.read(|r| r.len(OUTBOX))
    }

    /// No items waiting.
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Claims a command by its id before it runs (on disk once this returns).
    pub fn claim(&self, id: &[u8; 16]) -> io::Result<Claim> {
        self.db()?.write(|w| {
            let before = w.get(CLAIMS, id.as_slice())?;
            Ok(match before {
                Some(b) if b.len() >= 2 && b[0] == 1 => Claim::Answered(b[1], b[2..].to_vec()),
                Some(_) => Claim::CutShort,
                None => {
                    w.insert(CLAIMS, id.as_slice(), [0u8].as_slice())?;
                    let seq = w.get(COUNTS, "claim")?.unwrap_or(0) + 1;
                    w.insert(COUNTS, "claim", &seq)?;
                    w.insert(CLAIM_ORDER, &seq, id.as_slice())?;
                    // The oldest beyond the limit go.
                    if seq > CLAIMS_KEPT
                        && let Some(old) = w.remove(CLAIM_ORDER, &(seq - CLAIMS_KEPT))?
                    {
                        w.remove(CLAIMS, old.as_slice())?;
                    }
                    Claim::New
                }
            })
        })
    }

    /// Lets a command's claim go when it never ran (not handed to the program): the same
    /// command sent again is new. An answered claim stays. Its place in the claims' order
    /// stays too: claimed again, it may go a little before the newest 10 000.
    pub fn unclaim(&self, id: &[u8; 16]) -> io::Result<()> {
        self.db()?.write(|w| {
            if w.get(CLAIMS, id.as_slice())?
                .is_some_and(|b| b.first() == Some(&0))
            {
                w.remove(CLAIMS, id.as_slice())?;
            }
            Ok(())
        })
    }

    /// Keeps a command's answer, for the same command sent again.
    pub fn answered(&self, id: &[u8; 16], status: u8, payload: &[u8]) -> io::Result<()> {
        self.db()?.write(|w| {
            if w.get(CLAIMS, id.as_slice())?.is_some() {
                let mut v = vec![1, status];
                if payload.len() <= ANSWER_KEPT {
                    v.extend_from_slice(payload);
                } else {
                    v.extend_from_slice(b"(answered before; the answer was too big to keep)");
                }
                w.insert(CLAIMS, id.as_slice(), v.as_slice())?;
            }
            Ok(())
        })
    }

    /// The last sequence number given: what is queued later has a higher one.
    pub(crate) fn last_seq(&self) -> io::Result<u64> {
        let seq = self.db()?.read(|r| r.get(COUNTS, "seq"))?;
        Ok(seq.unwrap_or(0))
    }

    /// The queue's size in bytes.
    pub fn bytes(&self) -> u64 {
        self.db()
            .and_then(|db| db.read(|r| r.get(COUNTS, "bytes")))
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Items dropped over the limits so far.
    pub fn dropped(&self) -> u64 {
        self.db()
            .and_then(|db| db.read(|r| r.get(COUNTS, "dropped")))
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Holds the queue within `max_bytes`: the oldest values first, then the oldest of
    /// the rest, down to [`TRIM_SLACK`] below the limit.
    fn trim(&self) -> io::Result<()> {
        let mut files = Vec::new();
        let target = self.max_bytes - self.max_bytes / TRIM_SLACK;
        self.db()?.write(|w| {
            let mut dropped = 0u64;
            let mut total: u64 = 0;
            let mut entries = Vec::new();
            w.scan(OUTBOX, .., false, |k, v| {
                total += v.len() as u64;
                entries.push((
                    k,
                    v.len() as u64,
                    v.first() == Some(&crate::wire::OP_VALUES),
                ));
                Ok(true)
            })?;
            if total > self.max_bytes {
                for values_first in [true, false] {
                    for (k, len, is_values) in &entries {
                        if total <= target {
                            break;
                        }
                        if *is_values != values_first {
                            continue;
                        }
                        if let Some(v) = w.remove(OUTBOX, k)? {
                            total -= len;
                            dropped += 1;
                            if v.first() == Some(&crate::wire::OP_FILE)
                                && let Some(it) = decode(&v)
                            {
                                files.push(it);
                            }
                        }
                    }
                }
            }
            // The size as recounted above (no second scan), and the drops counted.
            w.insert(COUNTS, "bytes", &total)?;
            let before = w.get(COUNTS, "dropped")?.unwrap_or(0);
            w.insert(COUNTS, "dropped", &(before + dropped))
        })?;
        // Only once the drops are committed.
        if !files.is_empty() {
            self.dropped_files.lock_ok().extend(files);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{OP_MESSAGE, OP_VALUES};

    /// A damaged outbox is set aside whole and a new one begun; one that only can't be opened
    /// now is an error, and stays.
    #[test]
    fn a_damaged_outbox_is_set_aside_never_deleted() {
        let dir = idn_common::testing::TempDir::new("outbox-damaged");
        let path = dir.path().join("outbox.redb");
        let bytes = vec![b'x'; 8192];
        std::fs::write(&path, &bytes).unwrap();
        let (o, aside) = Outbox::open_or_new(&path).unwrap();
        let aside = aside.expect("set aside");
        assert!(!aside.error.is_empty());
        assert_eq!(std::fs::read(&aside.file).unwrap(), bytes);
        assert_eq!(idn_common::fsutil::set_aside_copies(&path), [aside.file]);
        assert!(o.is_empty().unwrap());
        // In use: an error, nothing moved.
        assert!(Outbox::open_or_new(&path).is_err());
        assert_eq!(idn_common::fsutil::set_aside_copies(&path).len(), 1);
        o.close();
        let (o, aside) = Outbox::open_or_new(&path).unwrap();
        assert!(aside.is_none(), "the new one is whole");
        o.close();
    }

    /// A new outbox whose making was cut short (a full disk) held nothing: begun anew, and
    /// nothing is told of a damaged one.
    #[test]
    fn an_outbox_half_made_is_not_a_damaged_one() {
        let dir = idn_common::testing::TempDir::new("outbox-half-made");
        let path = dir.path().join("outbox.redb");
        let part = dir.path().join("outbox.redb.new.tmp");
        // (A folder in the way: it can't be made now.)
        std::fs::create_dir(&part).unwrap();
        assert!(Outbox::open_or_new(&path).is_err());
        std::fs::remove_dir(&part).unwrap();
        std::fs::write(&part, vec![0u8; 4096]).unwrap();
        let (o, aside) = Outbox::open_or_new(&path).unwrap();
        assert_eq!(aside, None);
        assert!(idn_common::fsutil::set_aside_copies(&path).is_empty());
        assert!(o.is_empty().unwrap());
        o.close();
    }

    /// An outbox others may read is made its user's alone at its opening, with what waits
    /// in it.
    #[cfg(unix)]
    #[test]
    fn an_outbox_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = idn_common::testing::TempDir::new("outbox-private");
        let path = dir.path().join("outbox.redb");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let o = Outbox::open(&path).unwrap();
        assert_eq!(mode(), 0o600);
        o.push(&Item::new(OP_MESSAGE, "a.b", vec![1])).unwrap();
        o.close();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (o, aside) = Outbox::open_or_new(&path).unwrap();
        assert_eq!((aside, mode()), (None, 0o600));
        assert_eq!(o.len().unwrap(), 1);
        o.close();
    }

    /// A close waits for a call still under way: the file can be opened again at once.
    #[test]
    fn a_closed_outbox_lets_its_file_go_at_once() {
        let dir = idn_common::testing::TempDir::new("outbox-close");
        let path = dir.path().join("outbox.redb");
        for _ in 0..20 {
            let o = std::sync::Arc::new(Outbox::open(&path).unwrap());
            // (A call under way: it holds the database for a while.)
            let held = o.db().unwrap();
            let t = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(30));
                drop(held);
            });
            o.close();
            Outbox::open(&path).unwrap().close();
            t.join().unwrap();
        }
    }

    #[test]
    fn the_outbox_keeps_order_across_a_reopen_and_drops_values_first() {
        let dir = idn_common::testing::TempDir::new("outbox");
        let path = dir.join("outbox.redb");
        let a = Item::new(OP_MESSAGE, "a.b", vec![1; 100]);
        let b = Item::new(OP_VALUES, "values", vec![2; 100]);
        let c = Item::new(OP_MESSAGE, "a.c", vec![3; 100]);
        {
            let o = Outbox::open(&path).unwrap();
            for it in [&a, &b, &c] {
                o.push(it).unwrap();
            }
        }
        let mut o = Outbox::open(&path).unwrap();
        let got: Vec<Item> = o.peek(0, 10).unwrap().into_iter().map(|(_, i)| i).collect();
        assert_eq!(got, vec![a.clone(), b.clone(), c.clone()]);
        let first = o.peek(0, 1).unwrap()[0].0;
        o.remove(first).unwrap();
        assert_eq!(o.len().unwrap(), 2);
        // Over the limit: the values item goes before the message.
        o.max_bytes = 200;
        o.push(&Item::new(OP_MESSAGE, "a.d", vec![4; 10])).unwrap();
        let kinds: Vec<String> = o
            .peek(0, 10)
            .unwrap()
            .into_iter()
            .map(|(_, i)| i.kind)
            .collect();
        assert_eq!(kinds, ["a.c", "a.d"]);
        assert_eq!(o.dropped(), 1);
        // Emptied, then a new item: a number after every earlier one.
        for (seq, _) in o.peek(0, 10).unwrap() {
            o.remove(seq).unwrap();
        }
        let n = o.push(&Item::new(OP_MESSAGE, "a.e", vec![5])).unwrap();
        assert!(n > 4, "{n}");
    }

    #[test]
    fn file_offers_dropped_over_the_limit_are_handed_back() {
        use crate::wire::OP_FILE;
        let dir = idn_common::testing::TempDir::new("outbox-files");
        let mut o = Outbox::open(&dir.join("outbox.redb")).unwrap();
        let f = Item::new(OP_FILE, "idn.file", vec![1; 100]);
        o.push(&f).unwrap();
        o.push(&Item::new(OP_MESSAGE, "a.b", vec![2; 100])).unwrap();
        assert_eq!(o.items_of(OP_FILE).unwrap(), vec![f.clone()]);
        assert!(o.take_dropped_files().is_empty());
        // Over the limit: the oldest (the offer) goes, and is handed back once.
        o.max_bytes = 250;
        o.push(&Item::new(OP_MESSAGE, "a.c", vec![3; 100])).unwrap();
        assert_eq!(o.take_dropped_files(), vec![f]);
        assert!(o.take_dropped_files().is_empty());
        assert!(o.items_of(OP_FILE).unwrap().is_empty());
    }

    #[test]
    fn a_trim_leaves_room_for_the_next_pushes() {
        let dir = idn_common::testing::TempDir::new("outbox-slack");
        let mut o = Outbox::open(&dir.join("outbox.redb")).unwrap();
        // Items of 130 bytes stored; the limit holds 100 of them.
        let item = || Item::new(OP_MESSAGE, "a.b", vec![1; 100]);
        o.max_bytes = 13_000;
        for _ in 0..100 {
            o.push(&item()).unwrap();
        }
        assert_eq!(o.dropped(), 0);
        // Over: trimmed below the limit by its slack, not just under it...
        o.push(&item()).unwrap();
        let after = o.dropped();
        assert!(after > 1, "{after}");
        assert!(o.bytes() <= 13_000 - 13_000 / TRIM_SLACK, "{}", o.bytes());
        // ...so the next push isn't over again (it scanned the whole queue each time).
        o.push(&item()).unwrap();
        assert_eq!(o.dropped(), after);
        assert_eq!(o.bytes(), o.len().unwrap() * 130);
    }

    #[test]
    fn a_clock_jump_never_drops_anything() {
        let dir = idn_common::testing::TempDir::new("outbox-clock");
        let o = Outbox::open(&dir.join("outbox.redb")).unwrap();
        // Items timed in 1970, now, and far in the future (a clock set wrong, then fixed).
        for t in [1, crate::wire::now_ms(), i64::MAX / 2] {
            let mut it = Item::new(OP_MESSAGE, "scada.loads", vec![7; 100]);
            it.time_ms = t;
            o.push(&it).unwrap();
        }
        assert_eq!(o.len().unwrap(), 3, "under the size, all kept");
        assert_eq!(o.dropped(), 0);
        assert!(o.bytes() > 300);
    }

    #[test]
    fn a_command_is_claimed_once() {
        let dir = idn_common::testing::TempDir::new("claims");
        let path = dir.join("outbox.redb");
        let (a, b) = ([1u8; 16], [2u8; 16]);
        {
            let o = Outbox::open(&path).unwrap();
            assert_eq!(o.claim(&a).unwrap(), Claim::New);
            o.answered(&a, 0, b"done").unwrap();
            assert_eq!(o.claim(&b).unwrap(), Claim::New);
            // b never answered: the Node stops here.
        }
        let o = Outbox::open(&path).unwrap();
        assert_eq!(o.claim(&a).unwrap(), Claim::Answered(0, b"done".to_vec()));
        assert_eq!(o.claim(&b).unwrap(), Claim::CutShort);
    }

    /// A claim let go (the command never ran) is new again; an answered one is kept.
    #[test]
    fn an_unclaimed_command_is_new_again() {
        let dir = idn_common::testing::TempDir::new("unclaim");
        let o = Outbox::open(&dir.join("outbox.redb")).unwrap();
        let (a, b) = ([1u8; 16], [2u8; 16]);
        assert_eq!(o.claim(&a).unwrap(), Claim::New);
        o.unclaim(&a).unwrap();
        assert_eq!(o.claim(&a).unwrap(), Claim::New);
        assert_eq!(o.claim(&b).unwrap(), Claim::New);
        o.answered(&b, 0, b"done").unwrap();
        o.unclaim(&b).unwrap();
        assert_eq!(o.claim(&b).unwrap(), Claim::Answered(0, b"done".to_vec()));
    }
}
