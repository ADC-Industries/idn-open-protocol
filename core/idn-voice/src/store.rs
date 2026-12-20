//! What Voice keeps (§V.1): channels, the site's settings, messages, the recordings' index
//! and users' settings, in one store (idn-store.md): the `voice.redb` file in the Site
//! Manager's `voice/` folder, or one the host program gives it (a schema of its Postgres);
//! the recordings themselves are files in that folder (`record.rs`).

use crate::model::{Channel, Handset, Person, Settings, UserSettings};
use idn_common::sync::LockOk as _;
use idn_store::{Table, Write};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};

const CHANNELS: Table<u32, [u8]> = Table::new("channels");
const META: Table<str, [u8]> = Table::new("meta");
/// Messages by conversation (`c:ID` a channel, `d:A\nB` two users, names sorted) and
/// sequence: the key is the conversation, a NUL, the sequence (u64 BE).
const MESSAGES: Table<[u8], [u8]> = Table::new("messages");
const TRANSMISSIONS: Table<u64, [u8]> = Table::new("transmissions");
const USERS: Table<str, [u8]> = Table::new("users");
/// Handsets by id (§V.13).
const HANDSETS: Table<str, [u8]> = Table::new("handsets");
/// People the site's program signed in, by its id for them (§V.13).
const PEOPLE: Table<str, [u8]> = Table::new("people");

/// Every table of Voice's store, for a program moving an old `voice.redb` into its own
/// store (`idn_store::snapshot::move_from_redb`).
pub const TABLES: &[&dyn idn_store::snapshot::AnyTable] = &[
    &CHANNELS,
    &META,
    &MESSAGES,
    &TRANSMISSIONS,
    &USERS,
    &HANDSETS,
    &PEOPLE,
];

fn db_err(e: impl std::fmt::Display) -> io::Error {
    idn_common::err::other(e)
}

/// A number kept in `meta` (u64 little-endian); 0 when missing or damaged.
fn meta_u64(v: Option<Vec<u8>>) -> u64 {
    v.and_then(|v| <[u8; 8]>::try_from(v.as_slice()).ok())
        .map(u64::from_le_bytes)
        .unwrap_or(0)
}

/// A text message (§V.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub seq: u64,
    pub conv: String,
    pub from: String,
    pub text: String,
    pub time_ms: i64,
    /// The handset it came from, when a handset sent it (`from` is its driver then, §V.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handset: Option<String>,
    /// Who sent it when that isn't `from` (a handset's key, `driver:…`, §V.13.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_id: Option<String>,
}

/// A recorded transmission (§V.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transmission {
    pub id: u64,
    /// The channel it went into, or none for a user's own (instant talk, a call).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    /// The users it went to, for one not in a channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    pub from: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Opus frames recorded.
    pub frames: u32,
    /// The handset it came from, when a handset talked (`from` is its driver then, §V.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handset: Option<String>,
    /// Who talked when that isn't `from` (a handset's key, `driver:…`, §V.13.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_id: Option<String>,
}

/// Which transmissions [`Store::transmissions`] gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// Started at or after this (ms).
    pub since_ms: i64,
    /// Started before this (ms); `None`: any time.
    pub until_ms: Option<i64>,
    /// Only ids below this (paging back from the last one given).
    pub before_id: Option<u64>,
    /// At most this many, the newest.
    pub limit: usize,
    /// Newest first; else oldest first.
    pub newest_first: bool,
}

impl Default for Pick {
    fn default() -> Self {
        Pick {
            since_ms: 0,
            until_ms: None,
            before_id: None,
            limit: usize::MAX,
            newest_first: false,
        }
    }
}

impl Transmission {
    /// Who talked ([`crate::hub::Who::key`]).
    pub fn from_key(&self) -> &str {
        self.from_id.as_deref().unwrap_or(&self.from)
    }
}

/// The conversation key of two users' messages.
pub fn direct(a: &str, b: &str) -> String {
    let (x, y) = if a <= b { (a, b) } else { (b, a) };
    format!("d:{x}\n{y}")
}

/// The conversation key of a channel's messages.
pub fn in_channel(id: u32) -> String {
    format!("c:{id}")
}

pub struct Store {
    kv: idn_store::Store,
    /// The next message and transmission numbers, given here at once; written down with
    /// what has them.
    next_message: AtomicU64,
    next_transmission: AtomicU64,
    /// The writer: messages and transmissions are written down on a thread of their own,
    /// so that a talk's start or end or a message never waits for the disk in the hub's
    /// lock; what reads them waits for what was handed in before.
    writer: Mutex<Option<mpsc::Sender<Job>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// What the writer does.
enum Job {
    /// A message: its key, its value, the next number.
    Message(Vec<u8>, Vec<u8>, u64),
    /// A transmission: its id, its value.
    Transmission(u64, Vec<u8>),
    /// A transmission whose recording is still being written: run (outside the write)
    /// to wait for it, the transmission to keep or none.
    Recorded(Box<dyn FnOnce() -> Option<Transmission> + Send>),
    /// Answered once everything handed in before is written.
    Flush(mpsc::SyncSender<()>),
}

/// The writer's loop: each batch of jobs waiting in one transaction.
fn write_jobs(kv: &idn_store::Store, rx: &mpsc::Receiver<Job>, log_name: Option<&str>) {
    while let Ok(first) = rx.recv() {
        let mut jobs = vec![first];
        while jobs.len() < 256 {
            match rx.try_recv() {
                Ok(j) => jobs.push(j),
                Err(_) => break,
            }
        }
        // Recordings waited for before the write, so no transaction stays open on them.
        let mut jobs: Vec<Job> = jobs
            .into_iter()
            .filter_map(|j| match j {
                Job::Recorded(wait) => {
                    let t = wait()?;
                    let v = serde_json::to_vec(&t).ok()?;
                    Some(Job::Transmission(t.id, v))
                }
                j => Some(j),
            })
            .collect();
        let mut answers = Vec::new();
        let r = kv.write(|w| {
            let stored = |w: &Write<'_>, k: &str| meta_u64(w.get(META, k).ok().flatten());
            for j in jobs.drain(..) {
                match j {
                    Job::Message(k, v, next) => {
                        w.insert(MESSAGES, k.as_slice(), v.as_slice())?;
                        if stored(w, "next_message") < next {
                            w.insert(META, "next_message", next.to_le_bytes().as_slice())?;
                        }
                    }
                    Job::Transmission(id, v) => {
                        w.insert(TRANSMISSIONS, &id, v.as_slice())?;
                        if stored(w, "next_transmission") <= id {
                            w.insert(META, "next_transmission", (id + 1).to_le_bytes().as_slice())?;
                        }
                    }
                    Job::Flush(a) => answers.push(a),
                    // (Made into a `Transmission` or dropped above.)
                    Job::Recorded(_) => {}
                }
            }
            Ok(())
        });
        if let Err(e) = r {
            crate::log_as(
                log_name,
                &format!("voice: writing messages and recordings: {e}"),
            );
        }
        for a in answers {
            let _ = a.send(());
        }
    }
}

impl Store {
    /// Voice's own redb file, `dir/voice.redb` (the folder made if missing).
    pub fn open(dir: &Path, log_name: Option<String>) -> io::Result<Store> {
        std::fs::create_dir_all(dir)?;
        Store::open_store(
            idn_store::Store::open_redb(&dir.join("voice.redb"))?,
            log_name,
        )
    }

    /// Voice in a store the host program gives it (a redb file, or a schema of the host's
    /// Postgres: `Backend::sibling(…, "voice")`).
    pub fn open_store(kv: idn_store::Store, log_name: Option<String>) -> io::Result<Store> {
        kv.write(|w| {
            w.create_table(CHANNELS)?;
            w.create_table(META)?;
            w.create_table(MESSAGES)?;
            w.create_table(TRANSMISSIONS)?;
            w.create_table(USERS)?;
            w.create_table(HANDSETS)?;
            w.create_table(PEOPLE)
        })?;
        let (next_message, next_transmission) = kv.read(|r| {
            let get = |k: &str| -> io::Result<u64> { Ok(meta_u64(r.get(META, k)?).max(1)) };
            Ok((get("next_message")?, get("next_transmission")?))
        })?;
        let (tx, rx) = mpsc::channel();
        let d = kv.clone();
        let thread = std::thread::Builder::new()
            .name("idn-voice-store".into())
            .spawn(move || write_jobs(&d, &rx, log_name.as_deref()))?;
        Ok(Store {
            kv,
            next_message: AtomicU64::new(next_message),
            next_transmission: AtomicU64::new(next_transmission),
            writer: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
        })
    }

    fn hand(&self, j: Job) {
        if let Some(w) = self.writer.lock_ok().as_ref() {
            let _ = w.send(j);
        }
    }

    /// Waits until what was handed to the writer is written.
    pub fn flush(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.hand(Job::Flush(tx));
        let _ = rx.recv();
    }

    // ---- channels

    pub fn channels(&self) -> io::Result<Vec<Channel>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CHANNELS, .., false, |_, v| {
                if let Ok(c) = serde_json::from_slice::<Channel>(&v) {
                    out.push(c);
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|c| c.name.to_lowercase());
        Ok(out)
    }

    /// Stores a channel; `id` 0 gives it a new number. Returns it as stored.
    pub fn put_channel(&self, mut c: Channel) -> io::Result<Channel> {
        self.kv.write(|w| {
            if c.id == 0 {
                let n = meta_u64(w.get(META, "next_channel")?).max(1);
                c.id = n as u32;
                w.insert(META, "next_channel", (n + 1).to_le_bytes().as_slice())?;
            }
            w.insert(
                CHANNELS,
                &c.id,
                serde_json::to_vec(&c).map_err(db_err)?.as_slice(),
            )
        })?;
        Ok(c)
    }

    pub fn remove_channel(&self, id: u32) -> io::Result<bool> {
        self.kv.write(|w| Ok(w.remove(CHANNELS, &id)?.is_some()))
    }

    // ---- settings

    pub fn settings(&self) -> Settings {
        self.kv
            .read(|r| r.get(META, "settings"))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    pub fn put_settings(&self, s: &Settings) -> io::Result<()> {
        let v = serde_json::to_vec(s).map_err(db_err)?;
        self.kv.write(|w| w.insert(META, "settings", v.as_slice()))
    }

    pub fn user_settings(&self, name: &str) -> UserSettings {
        self.kv
            .read(|r| r.get(USERS, name))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    pub fn put_user_settings(&self, name: &str, s: &UserSettings) -> io::Result<()> {
        let v = serde_json::to_vec(s).map_err(db_err)?;
        self.kv.write(|w| w.insert(USERS, name, v.as_slice()))
    }

    // ---- handsets (§V.13)

    pub fn handsets(&self) -> io::Result<Vec<Handset>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(HANDSETS, .., false, |_, v| {
                if let Ok(h) = serde_json::from_slice::<Handset>(&v) {
                    out.push(h);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    pub fn put_handset(&self, h: &Handset) -> io::Result<()> {
        let v = serde_json::to_vec(h).map_err(db_err)?;
        self.kv
            .write(|w| w.insert(HANDSETS, h.id.as_str(), v.as_slice()))
    }

    pub fn remove_handset(&self, id: &str) -> io::Result<()> {
        self.kv.write(|w| w.remove(HANDSETS, id).map(|_| ()))
    }

    // ---- people the site's program signed in (§V.13)

    pub fn people(&self) -> io::Result<Vec<Person>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(PEOPLE, .., false, |_, v| {
                if let Ok(p) = serde_json::from_slice::<Person>(&v) {
                    out.push(p);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    pub fn put_person(&self, p: &Person) -> io::Result<()> {
        let v = serde_json::to_vec(p).map_err(db_err)?;
        self.kv
            .write(|w| w.insert(PEOPLE, p.assigned.id.as_str(), v.as_slice()))
    }

    pub fn remove_person(&self, id: &str) -> io::Result<()> {
        self.kv.write(|w| w.remove(PEOPLE, id).map(|_| ()))
    }

    // ---- messages

    /// A message, numbered at once and written down by the writer.
    pub fn add_message(
        &self,
        conv: &str,
        from: &str,
        text: &str,
        time_ms: i64,
    ) -> io::Result<Message> {
        self.add_message_by(conv, from, None, None, text, time_ms)
    }

    /// [`add_message`](Self::add_message) from a handset (`from` its driver's name shown,
    /// `from_id` its key, §V.13).
    pub fn add_message_by(
        &self,
        conv: &str,
        from: &str,
        from_id: Option<&str>,
        handset: Option<&str>,
        text: &str,
        time_ms: i64,
    ) -> io::Result<Message> {
        let seq = self.next_message.fetch_add(1, Ordering::Relaxed);
        let m = Message {
            seq,
            conv: conv.to_owned(),
            from: from.to_owned(),
            text: text.to_owned(),
            time_ms,
            handset: handset.map(str::to_owned),
            from_id: from_id.map(str::to_owned),
        };
        let mut k = conv.as_bytes().to_vec();
        k.push(0);
        k.extend_from_slice(&seq.to_be_bytes());
        self.hand(Job::Message(
            k,
            serde_json::to_vec(&m).map_err(db_err)?,
            seq + 1,
        ));
        Ok(m)
    }

    /// A conversation's last `n` messages, oldest first.
    pub fn history(&self, conv: &str, n: usize) -> io::Result<Vec<Message>> {
        self.flush();
        let mut lo = conv.as_bytes().to_vec();
        lo.push(0);
        let mut hi = conv.as_bytes().to_vec();
        hi.push(1);
        let rows = self
            .kv
            .read(|r| r.range_rev(MESSAGES, lo.as_slice()..hi.as_slice(), n))?;
        let mut out: Vec<Message> = rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect();
        out.reverse();
        Ok(out)
    }

    // ---- transmissions

    /// A transmission's number, given at once (written down with it).
    pub fn next_transmission(&self) -> io::Result<u64> {
        Ok(self.next_transmission.fetch_add(1, Ordering::Relaxed))
    }

    /// A transmission, written down by the writer.
    pub fn put_transmission(&self, t: &Transmission) -> io::Result<()> {
        self.hand(Job::Transmission(
            t.id,
            serde_json::to_vec(t).map_err(db_err)?,
        ));
        Ok(())
    }

    /// A transmission whose recording is still being written: `wait` runs on the writer
    /// (never under the hub's lock), waits for the file and gives the transmission to keep,
    /// or none (its file couldn't be made). What reads transmissions waits for it as for
    /// every write handed in before, so a recording is listed only once its file is.
    pub fn put_transmission_when_recorded(
        &self,
        wait: impl FnOnce() -> Option<Transmission> + Send + 'static,
    ) {
        self.hand(Job::Recorded(Box::new(wait)));
    }

    pub fn transmission(&self, id: u64) -> io::Result<Option<Transmission>> {
        self.flush();
        Ok(self
            .kv
            .read(|r| r.get(TRANSMISSIONS, &id))?
            .and_then(|v| serde_json::from_slice(&v).ok()))
    }

    /// Transmissions that started at or after `since_ms` and match `keep`, oldest first, at
    /// most `n` (the newest).
    pub fn transmissions_since(
        &self,
        since_ms: i64,
        n: usize,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        let pick = Pick {
            since_ms,
            limit: n,
            ..Pick::default()
        };
        self.transmissions(&pick, keep)
    }

    /// The transmissions `pick` names that match `keep`: the newest [`Pick::limit`], in
    /// the order it asks. `keep` is asked in the scan, newest first, which stops at the
    /// limit or at one older than [`Pick::since_ms`] (ids grow with time).
    pub fn transmissions(
        &self,
        pick: &Pick,
        keep: impl Fn(&Transmission) -> bool,
    ) -> io::Result<Vec<Transmission>> {
        use std::ops::Bound;
        self.flush();
        let mut out = Vec::new();
        let below = pick
            .before_id
            .as_ref()
            .map_or(Bound::Unbounded, Bound::Excluded);
        self.kv.read(|r| {
            r.scan(TRANSMISSIONS, (Bound::Unbounded, below), true, |_, v| {
                let Ok(x) = serde_json::from_slice::<Transmission>(&v) else {
                    return Ok(true);
                };
                if x.start_ms < pick.since_ms {
                    return Ok(false);
                }
                if pick.until_ms.is_some_and(|u| x.start_ms >= u) || !keep(&x) {
                    return Ok(true);
                }
                out.push(x);
                Ok(out.len() < pick.limit)
            })
        })?;
        if !pick.newest_first {
            out.reverse();
        }
        Ok(out)
    }

    pub fn remove_transmission(&self, id: u64) -> io::Result<()> {
        self.flush();
        self.kv.write(|w| w.remove(TRANSMISSIONS, &id).map(|_| ()))
    }

    /// Forgets messages and transmissions older than `before_ms`; the transmissions' ids
    /// (their files are the caller's to delete).
    pub fn prune(&self, before_ms: i64) -> io::Result<Vec<u64>> {
        self.flush();
        self.kv.write(|w| {
            let mut gone = Vec::new();
            // A record that doesn't read as a transmission is kept (it names no file).
            w.retain(TRANSMISSIONS, |id, v| {
                let old =
                    serde_json::from_slice::<Transmission>(v).is_ok_and(|x| x.end_ms < before_ms);
                if old {
                    gone.push(*id);
                }
                !old
            })?;
            w.retain(MESSAGES, |_, v| {
                serde_json::from_slice::<Message>(v)
                    .map(|x| x.time_ms >= before_ms)
                    .unwrap_or(false)
            })?;
            Ok(gone)
        })
    }
}

impl Drop for Store {
    /// What was handed in is written before the database closes.
    fn drop(&mut self) {
        self.writer.lock_ok().take();
        if let Some(t) = self.thread.lock_ok().take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Access, Kind};

    fn dir(name: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("voice-store-{name}"))
    }

    /// Messages and transmissions written by the writer thread are there after a restart,
    /// and their numbers go on from where they were.
    #[test]
    fn numbers_go_on_after_a_restart() {
        let d = dir("restart");
        let t = |id| Transmission {
            id,
            channel: Some(1),
            to: Vec::new(),
            from: "a".into(),
            start_ms: 1,
            end_ms: 2,
            frames: 3,
            handset: None,
            from_id: None,
        };
        {
            let s = Store::open(&d, None).unwrap();
            for i in 0..5 {
                s.add_message("c:1", "a", &format!("m{i}"), i).unwrap();
            }
            let id = s.next_transmission().unwrap();
            s.put_transmission(&t(id)).unwrap();
            assert_eq!(s.history("c:1", 10).unwrap().len(), 5);
        }
        let s = Store::open(&d, None).unwrap();
        let m = s.add_message("c:1", "a", "after", 9).unwrap();
        assert_eq!(m.seq, 6);
        assert_eq!(s.next_transmission().unwrap(), 2);
        assert!(s.transmission(1).unwrap().is_some());
        let h = s.history("c:1", 10).unwrap();
        assert_eq!(h.len(), 6);
        assert_eq!(h.last().unwrap().text, "after");
        drop(s);
    }

    #[test]
    fn channels_messages_and_transmissions_are_kept() {
        let d = dir("keep");
        let s = Store::open(&d, None).unwrap();
        let c = s
            .put_channel(Channel {
                id: 0,
                name: "Crew".into(),
                description: String::new(),
                kind: Kind::Walkie {
                    half_duplex: false,
                    limit_s: 60,
                },
                access: Access::Open,
                record: true,
                talk_source: None,
                as_source: false,
                store_forward_s: None,
                jitter_start_ms: None,
                jitter_max_ms: None,
                latency: None,
                talkback: false,
            })
            .unwrap();
        assert_eq!(c.id, 1);
        let c2 = s
            .put_channel(Channel {
                id: 0,
                name: "B".into(),
                ..c.clone()
            })
            .unwrap();
        assert_eq!(c2.id, 2);
        assert_eq!(s.channels().unwrap().len(), 2);
        for i in 0..5 {
            s.add_message(&in_channel(1), "ann", &format!("m{i}"), 1000 + i)
                .unwrap();
        }
        s.add_message(&direct("bob", "ann"), "bob", "hi", 2000)
            .unwrap();
        let h = s.history(&in_channel(1), 3).unwrap();
        assert_eq!(
            h.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            ["m2", "m3", "m4"]
        );
        assert_eq!(s.history(&direct("ann", "bob"), 10).unwrap().len(), 1);
        let id = s.next_transmission().unwrap();
        s.put_transmission(&Transmission {
            id,
            channel: Some(1),
            to: vec![],
            from: "ann".into(),
            start_ms: 5000,
            end_ms: 6000,
            frames: 50,
            handset: Some("Truck 12".into()),
            from_id: Some("driver:D1".into()),
        })
        .unwrap();
        assert_eq!(s.transmissions_since(4000, 10, |_| true).unwrap().len(), 1);
        assert!(
            s.transmissions_since(5001, 10, |_| true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.prune(7000).unwrap(), vec![id]);
        assert!(s.history(&in_channel(1), 10).unwrap().is_empty());
        drop(s);
        let s = Store::open(&d, None).unwrap();
        assert_eq!(s.channels().unwrap().len(), 2);
    }

    /// Handsets (§V.13) are kept, changed and removed; a record from before a field was
    /// added loads with its default.
    #[test]
    fn handsets_are_kept() {
        let d = dir("handsets");
        let h: Handset = serde_json::from_value(serde_json::json!({
            "id": "habc", "name": "Truck 12", "created_ms": 1
        }))
        .unwrap();
        assert!(h.driver.is_none() && !h.revoked && h.secret_sha256.is_empty());
        {
            let s = Store::open(&d, None).unwrap();
            s.put_handset(&h).unwrap();
            s.put_handset(&Handset {
                id: "hdef".into(),
                name: "Truck 7".into(),
                revoked: true,
                ..h.clone()
            })
            .unwrap();
            s.remove_handset("hdef").unwrap();
        }
        let s = Store::open(&d, None).unwrap();
        assert_eq!(s.handsets().unwrap(), vec![h]);
        drop(s);
    }

    /// Transmissions picked by time, by id (paging back), by a filter in the scan, at most
    /// a number (the newest), oldest or newest first.
    #[test]
    fn transmissions_are_picked() {
        let d = dir("pick");
        let s = Store::open(&d, None).unwrap();
        // Ids 1 to 10, started at 1000, 2000, … ; the even ones in channel 2.
        for i in 1..=10u64 {
            let id = s.next_transmission().unwrap();
            assert_eq!(id, i);
            s.put_transmission(&Transmission {
                id,
                channel: Some(if i % 2 == 0 { 2 } else { 1 }),
                to: Vec::new(),
                from: "ann".into(),
                start_ms: i as i64 * 1000,
                end_ms: i as i64 * 1000 + 500,
                frames: 1,
                handset: None,
                from_id: None,
            })
            .unwrap();
        }
        let ids = |p: Pick, even: bool| -> Vec<u64> {
            s.transmissions(&p, |t| !even || t.channel == Some(2))
                .unwrap()
                .iter()
                .map(|t| t.id)
                .collect()
        };
        // The newest 3, oldest first (as before), or newest first.
        let three = Pick {
            limit: 3,
            ..Pick::default()
        };
        assert_eq!(ids(three.clone(), false), [8, 9, 10]);
        let newest = Pick {
            newest_first: true,
            ..three.clone()
        };
        assert_eq!(ids(newest.clone(), false), [10, 9, 8]);
        // The next page back.
        let back = Pick {
            before_id: Some(8),
            ..newest
        };
        assert_eq!(ids(back, false), [7, 6, 5]);
        // A time window: started at 3000 up to before 7000; the even ones.
        let window = Pick {
            since_ms: 3000,
            until_ms: Some(7000),
            ..Pick::default()
        };
        assert_eq!(ids(window.clone(), false), [3, 4, 5, 6]);
        assert_eq!(ids(window, true), [4, 6]);
        assert_eq!(ids(three, true), [6, 8, 10]);
        drop(s);
    }
}
