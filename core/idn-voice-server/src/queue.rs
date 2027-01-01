//! What waits for the Site Manager: audit records and publications, in order, on disk in
//! Voice's folder ([`FILE`]), so neither a restart of the Site Manager nor one of the Voice
//! server loses them. Each has a queue's name and a number in it, by which the Site Manager
//! takes it once; it keeps both while it waits. Each start of the Voice server gives its
//! numbers under a name of its own: a file older than what the Site Manager remembers (a power
//! cut, a copy put back) never gives a number again that was taken for another record.
//! Bounded: past the limits the oldest go, an SOS last; of a retained topic only the newest is
//! kept.

use crate::wire::{Record, What};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// The queue's file in Voice's folder.
pub const FILE: &str = "host-queue.jsonl";

/// Lines beyond those that wait before the file is written anew.
const SPARE_LINES: usize = 1000;

/// One that waits, as it is a line of the file; a hand-over is `{"queue", "done"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Item {
    /// The queue its number is one of.
    queue: String,
    record: Record,
    /// How often in a row it wasn't taken, handed over by itself.
    #[serde(skip)]
    tried: u32,
}

/// The queue. (Its file: a line for each record as it came and one for each hand-over.)
pub struct Queue {
    path: PathBuf,
    /// The name this start gives its numbers under.
    id: String,
    /// The next record's number.
    next: u64,
    items: VecDeque<Item>,
    /// The most audit records and publications that wait.
    most: (usize, usize),
    /// Appended to; `None`: it couldn't be opened (tried again at the next record).
    file: Option<std::fs::File>,
    lines: usize,
    /// Why it can't be written, once said.
    failing: bool,
    /// A file is there that couldn't be read, nor moved out of the way: never written over.
    unread: bool,
}

/// Records to hand over in one call.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    /// The queue their numbers are of.
    pub queue: String,
    /// One at least.
    pub records: Vec<Record>,
    /// Those that wait before them, passed over.
    pub passed: Vec<Record>,
}

/// What became of a record given to the queue.
#[derive(Debug, Default, PartialEq)]
pub struct Pushed {
    /// The oldest one, gone for it.
    pub dropped: Option<Record>,
    /// Why it is kept in memory alone, when that is news.
    pub unkept: Option<String>,
}

impl Queue {
    /// The queue in folder `dir`, with what waited there; at most `audits` audit records and
    /// `events` publications wait. A last line cut off (by a power cut) is passed over; for
    /// another that can't be read a copy of the file is kept beside it, and a file that can't
    /// be read at all is moved aside: both told to `say`.
    pub fn open(dir: &Path, audits: usize, events: usize, say: &dyn Fn(&str)) -> Queue {
        let mut q = Queue {
            path: dir.join(FILE),
            id: idn_open_protocol::random::token_hex(8),
            next: 1,
            items: VecDeque::new(),
            most: (audits, events),
            file: None,
            lines: 0,
            failing: false,
            unread: false,
        };
        let bad = match std::fs::read(&q.path) {
            Ok(text) => q.read(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => {
                q.unread = true;
                say(&format!(
                    "{}: {e}; what waited there for the Site Manager isn't handed over",
                    q.path.display()
                ));
                0
            }
        };
        if bad > 0 {
            let copy = match idn_common::fsutil::copy_aside(&q.path) {
                Ok(p) => format!("the file as it was: {}", p.display()),
                Err(e) => format!("no copy could be kept: {e}"),
            };
            say(&format!(
                "{}: {bad} lines that can't be read left out ({copy})",
                q.path.display()
            ));
        }
        if let Err(e) = q.rewrite() {
            q.failing = true;
            say(&format!(
                "what waits for the Site Manager isn't on disk: {}: {e}",
                q.path.display()
            ));
        }
        q
    }

    /// The file's lines taken in; how many can't be read, a last one cut off not counted.
    fn read(&mut self, text: &[u8]) -> usize {
        let mut bad = 0;
        let mut lines = text.split(|b| *b == b'\n').peekable();
        while let Some(line) = lines.next() {
            if line.trim_ascii().is_empty() {
                continue;
            }
            let v = serde_json::from_slice::<Value>(line).unwrap_or_default();
            if let (Some(queue), Some(done)) = (v["queue"].as_str(), v["done"].as_u64()) {
                self.taken(queue, done);
            } else if let Ok(i) = serde_json::from_value::<Item>(v) {
                let _ = self.keep(i);
            } else if lines.peek().is_some() {
                bad += 1;
            }
        }
        bad
    }

    /// How many audit records and publications wait.
    pub fn waiting(&self) -> (usize, usize) {
        let audits = self.items.iter().filter(|i| is_audit(&i.record)).count();
        (audits, self.items.len() - audits)
    }

    /// `what`, which happened at `at_ms`, put last in line.
    pub fn push(&mut self, at_ms: u64, what: What) -> Pushed {
        let i = Item {
            queue: self.id.clone(),
            record: Record {
                seq: self.next,
                at_ms,
                what,
            },
            tried: 0,
        };
        self.next += 1;
        let line = serde_json::to_value(&i).unwrap_or_default();
        // (These outlast a power cut.)
        let sync = is_audit(&i.record) || is_sos(&i.record);
        let dropped = self.keep(i).map(|i| i.record);
        let written = self.append(&line, sync);
        Pushed {
            dropped,
            unkept: self.news(written),
        }
    }

    /// The first records that wait, in order, all of one queue: up to `most` of them and about
    /// `bytes` of JSON (one at least). With `tries`, those at the front that each weren't taken
    /// that often ([`not_taken`](Self::not_taken)) are passed over, while one is left. `None`:
    /// none waits.
    pub fn batch(&self, tries: Option<u32>, most: usize, bytes: usize) -> Option<Batch> {
        let last = self.items.len().checked_sub(1)?;
        let pass = tries.map_or(0, |t| {
            self.items.iter().take_while(|i| i.tried >= t).count()
        });
        let pass = pass.min(last);
        let queue = &self.items[pass].queue;
        let mut size = 0;
        let records = self
            .items
            .iter()
            .skip(pass)
            .take(most.max(1))
            .take_while(|i| i.queue == *queue)
            .map(|i| &i.record)
            .take_while(|r| {
                let first = size == 0;
                size += serde_json::to_string(r).map_or(0, |t| t.len());
                first || size <= bytes
            })
            .cloned()
            .collect();
        let passed = self.items.iter().take(pass).map(|i| i.record.clone());
        Some(Batch {
            queue: queue.clone(),
            records,
            passed: passed.collect(),
        })
    }

    /// Record `seq` of queue `queue`, handed over by itself, wasn't taken. (One that no longer
    /// waits takes its tries with it.)
    pub fn not_taken(&mut self, queue: &str, seq: u64) {
        let it = |i: &&mut Item| i.record.seq == seq && i.queue == queue;
        if let Some(i) = self.items.iter_mut().find(it) {
            i.tried = i.tried.saturating_add(1);
        }
    }

    /// The Site Manager has all up to number `seq` of queue `queue`, or has done with them. The
    /// others' tries are counted from the start.
    pub fn done(&mut self, queue: &str, seq: u64) {
        self.taken(queue, seq);
        for i in &mut self.items {
            i.tried = 0;
        }
        let written = if self.lines > self.items.len() + SPARE_LINES {
            self.rewrite()
        } else {
            self.append(&json!({"queue": queue, "done": seq}), false)
        };
        let _ = self.news(written);
    }

    /// Those up to number `seq` of `queue` gone, and all that came before them.
    fn taken(&mut self, queue: &str, seq: u64) {
        let of = |i: &Item| i.queue == queue && i.record.seq <= seq;
        if let Some(last) = self.items.iter().rposition(of) {
            self.items.drain(..=last);
        }
    }

    /// `i` put last in memory: of a retained topic in place of the one before it, and past the
    /// limits in place of the oldest of its kind (an SOS only when nothing else waits).
    fn keep(&mut self, i: Item) -> Option<Item> {
        if let What::Publish {
            topic,
            retain: true,
            ..
        } = &i.record.what
        {
            self.items.retain(|o| {
                !matches!(&o.record.what, What::Publish { topic: t, retain: true, .. } if t == topic)
            });
        }
        let audit = is_audit(&i.record);
        self.items.push_back(i);
        let (audits, events) = self.waiting();
        let over = if audit {
            audits > self.most.0
        } else {
            events > self.most.1
        };
        if !over {
            return None;
        }
        let oldest = |sos: bool| {
            self.items
                .iter()
                .position(|i| is_audit(&i.record) == audit && (sos || !is_sos(&i.record)))
        };
        let i = oldest(false).or_else(|| oldest(true))?;
        self.items.remove(i)
    }

    /// Why writing failed, when it hadn't before.
    fn news(&mut self, written: io::Result<()>) -> Option<String> {
        let failed = written.err().map(|e| {
            // (Opened anew at the next one.)
            self.file = None;
            format!("{}: {e}", self.path.display())
        });
        let before = std::mem::replace(&mut self.failing, failed.is_some());
        failed.filter(|_| !before)
    }

    fn append(&mut self, line: &Value, sync: bool) -> io::Result<()> {
        let Some(f) = &mut self.file else {
            // (With all that waits, this one too.)
            return self.rewrite();
        };
        f.write_all(format!("{line}\n").as_bytes())?;
        self.lines += 1;
        if sync { f.sync_data() } else { Ok(()) }
    }

    /// The file written anew with what waits; one that couldn't be read is moved aside first.
    fn rewrite(&mut self) -> io::Result<()> {
        if self.unread {
            idn_common::fsutil::set_aside(&self.path)?;
            self.unread = false;
        }
        let mut text = String::new();
        for i in &self.items {
            text.push_str(&serde_json::to_string(i).map_err(io::Error::other)?);
            text.push('\n');
        }
        idn_common::fsutil::write_private(&self.path, text.as_bytes())?;
        self.file = Some(std::fs::OpenOptions::new().append(true).open(&self.path)?);
        self.lines = self.items.len();
        Ok(())
    }
}

/// Of those kept as the audit is: few, and each of them matters (an event of Voice failing is
/// one too).
fn is_audit(r: &Record) -> bool {
    matches!(r.what, What::Audit { .. } | What::Event { .. })
}

fn is_sos(r: &Record) -> bool {
    matches!(&r.what, What::Publish { topic, body, .. } if idn_voice::hub::is_sos(topic, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit(n: u64) -> What {
        What::Audit {
            who: "ann".into(),
            action: format!("a{n}"),
            detail: json!({}),
        }
    }

    fn event(body: Value) -> What {
        What::Publish {
            topic: "events".into(),
            body,
            retain: false,
        }
    }

    fn open(dir: &Path, most: (usize, usize)) -> (Queue, Vec<String>) {
        let said = std::cell::RefCell::new(Vec::new());
        let q = Queue::open(dir, most.0, most.1, &|l| {
            said.borrow_mut().push(l.to_owned());
        });
        (q, said.into_inner())
    }

    fn all(q: &Queue) -> Vec<Record> {
        q.batch(None, 100, 1 << 20)
            .map_or(Vec::new(), |b| b.records)
    }

    fn actions(q: &Queue) -> Vec<String> {
        let action = |i: &Item| match &i.record.what {
            What::Audit { action, .. } => action.clone(),
            other => format!("{other:?}"),
        };
        q.items.iter().map(action).collect()
    }

    /// What waits is there after a restart, with its queue and numbers; what was handed over
    /// isn't. What comes after the restart is of a queue of its own, handed over apart.
    #[test]
    fn what_waits_outlives_a_restart() {
        let dir = idn_common::testing::TempDir::new("idn-voice-queue");
        let (mut q, said) = open(&dir, (100, 100));
        for n in 1..=5 {
            assert_eq!(q.push(n, audit(n)), Pushed::default());
        }
        let first = q.batch(None, 3, 1 << 20).unwrap();
        assert_eq!(first.records.len(), 3);
        q.done(&first.queue, 3);
        drop(q);
        let (mut q, more) = open(&dir, (100, 100));
        assert!(said.is_empty() && more.is_empty());
        q.push(6, audit(6));
        assert_eq!(actions(&q), ["a4", "a5", "a6"]);
        let left = q.batch(None, 10, 1 << 20).unwrap();
        assert_eq!(left.queue, first.queue);
        let numbers: Vec<u64> = left.records.iter().map(|r| r.seq).collect();
        assert_eq!(numbers, [4, 5]);
        q.done(&left.queue, 5);
        let new = q.batch(None, 10, 1 << 20).unwrap();
        assert_ne!(new.queue, first.queue);
        assert_eq!(new.records.len(), 1);
        q.done(&new.queue, new.records[0].seq);
        drop(q);
        let (q, _) = open(&dir, (100, 100));
        assert_eq!((q.waiting(), q.batch(None, 1, 1)), ((0, 0), None));
    }

    /// The oldest go past the limits, an SOS last; a retained topic has its newest alone; a
    /// last line cut off is passed over, and nothing said of it.
    #[test]
    fn it_is_bounded() {
        let dir = idn_common::testing::TempDir::new("idn-voice-queue-most");
        let (mut q, _) = open(&dir, (2, 3));
        q.push(0, event(json!({"event": "sos", "id": 1})));
        for n in 0..5 {
            q.push(0, event(json!({"event": "talk_start", "n": n})));
        }
        for n in 0..3 {
            let gone = q.push(0, audit(n)).dropped;
            assert_eq!(gone.is_some(), n == 2);
        }
        assert_eq!(q.waiting(), (2, 3));
        let first = q.batch(None, 1, 1).unwrap();
        assert!(
            matches!(&first.records[0].what, What::Publish { body, .. } if body["event"] == "sos")
        );
        q.done(&first.queue, u64::MAX);
        for n in 0..3 {
            q.push(
                0,
                What::Publish {
                    topic: "presence".into(),
                    body: json!({ "n": n }),
                    retain: true,
                },
            );
        }
        assert_eq!(q.waiting(), (0, 1));
        drop(q);
        let path = dir.join(FILE);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}{{\"queue\": \"9\", \"rec")).unwrap();
        let (q, said) = open(&dir, (2, 3));
        assert!(said.is_empty(), "{said:?}");
        assert!(
            matches!(&all(&q)[..], [r] if matches!(&r.what, What::Publish { body, .. } if body["n"] == 2))
        );
    }

    /// A damaged line costs that line alone, and the file as it was is kept beside it; one
    /// that can't be read at all is moved aside, never written over.
    #[test]
    fn a_damaged_file_keeps_its_good_lines() {
        let dir = idn_common::testing::TempDir::new("idn-voice-queue-damaged");
        let (mut q, _) = open(&dir, (100, 100));
        for n in 1..=3 {
            q.push(n, audit(n));
        }
        drop(q);
        let path = dir.join(FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        let second = bytes.iter().position(|b| *b == b'\n').unwrap() + 5;
        bytes[second] = 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let (q, said) = open(&dir, (100, 100));
        assert_eq!(actions(&q), ["a1", "a3"]);
        assert_eq!(said.len(), 1, "{said:?}");
        let copies = idn_common::fsutil::set_aside_copies(&path);
        assert_eq!(copies.len(), 1);
        assert_eq!(std::fs::read(&copies[0]).unwrap(), bytes);
        drop(q);

        // (A folder in its place: there, and not to be read.)
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let (mut q, said) = open(&dir, (100, 100));
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(q.push(9, audit(9)), Pushed::default());
        assert!(path.is_file());
        assert_eq!(idn_common::fsutil::set_aside_copies(&path).len(), 2);
        drop(q);
        assert_eq!(actions(&open(&dir, (100, 100)).0), ["a9"]);
    }

    /// Those tried often enough are passed over, no other, and at least one is left to hand
    /// over; it done, so are they, and the rest is counted anew.
    #[test]
    fn those_passed_over_go_with_the_next_one() {
        let dir = idn_common::testing::TempDir::new("idn-voice-queue-pass");
        let (mut q, _) = open(&dir, (100, 100));
        assert!(q.batch(Some(1), 1, 1).is_none());
        for n in 1..=3 {
            q.push(n, audit(n));
        }
        let next = |q: &Queue| {
            let b = q.batch(Some(2), 1, 1).unwrap();
            (b.records[0].seq, b.passed.len())
        };
        let queue = q.batch(None, 1, 1).unwrap().queue;
        q.not_taken(&queue, 1);
        q.not_taken("another", 1);
        assert_eq!(next(&q), (1, 0));
        q.not_taken(&queue, 1);
        assert_eq!(next(&q), (2, 1));
        for n in [2, 2, 3, 3] {
            q.not_taken(&queue, n);
        }
        assert_eq!(next(&q), (3, 2));
        q.done(&queue, 2);
        assert_eq!((actions(&q), next(&q)), (vec!["a3".to_owned()], (3, 0)));
        q.push(4, audit(4));
        assert_eq!(next(&q), (3, 0));
    }
}
