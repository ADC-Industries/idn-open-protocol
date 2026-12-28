//! What the recordings' timeline shows beside them: who listened to what, the SOS log and
//! the notes.

use super::prune::judged;
use super::*;

impl Store {
    // ---- who listened to what

    /// `user` listened to recording `id` (`ms` of it, when said) at `at_ms`: numbered and
    /// written at once.
    pub fn add_listened(
        &self,
        id: u64,
        user: &str,
        at_ms: i64,
        ms: Option<u64>,
    ) -> io::Result<Listened> {
        self.kv.write(|w| {
            let seq = meta_u64(w.get(META, "next_listened")?).max(1);
            let l = Listened {
                seq,
                at: at_ms.max(0) as u64 / 1000,
                id: id.to_string(),
                user: user.to_owned(),
                machine: String::new(),
                how: idn_common::listened::PLAY.to_owned(),
                ms,
            };
            let v = serde_json::to_vec(&l).map_err(db_err)?;
            w.insert(LISTENED, &seq, v.as_slice())?;
            w.insert(META, "next_listened", (seq + 1).to_le_bytes().as_slice())?;
            Ok(l)
        })
    }

    /// The page of listens `pick` asks for, oldest first (numbers grow with time).
    pub fn listened(&self, pick: &ListenedPick) -> io::Result<ListenedPage> {
        use std::ops::Bound;
        let read = |v: &[u8]| serde_json::from_slice::<Listened>(v).ok();
        let mut page = ListenedPage::new(true);
        self.kv.read(|r| {
            let mut after = pick.after;
            if after == 0 && pick.from > 0 {
                // (Looked for from the newest back: a read of the last days doesn't go
                // through the years before them. A later page starts past them anyway.)
                r.scan(LISTENED, .., true, |seq, v| {
                    let older = read(&v).is_some_and(|l| l.at < pick.from);
                    if older {
                        after = seq;
                    }
                    Ok(!older)
                })?;
            }
            let above = (Bound::Excluded(&after), Bound::Unbounded);
            r.scan(LISTENED, above, false, |_, v| {
                Ok(read(&v).is_none_or(|l| page.take(pick, l)))
            })
        })?;
        Ok(page)
    }

    /// Forgets listens before `before_ms` (one that can't be read stays); how many went.
    pub fn prune_listened(&self, before_ms: i64) -> io::Result<u64> {
        self.prune_listened_while(before_ms, Numbers::ALL, &mut || true)
    }

    /// [`prune_listened`](Self::prune_listened) in small writes, while `go` (asked before
    /// each) says so, of those below `numbers`.
    pub(crate) fn prune_listened_while(
        &self,
        before_ms: i64,
        numbers: Numbers,
        go: &mut dyn FnMut() -> bool,
    ) -> io::Result<u64> {
        let before = before_ms.max(0) as u64;
        let old =
            judged(|x: &Listened| x.at.saturating_mul(1000) < before && x.seq < numbers.listened);
        self.prune_table(LISTENED, old, go)
    }

    // ---- the SOS log

    /// A number for a new SOS record, given at once.
    pub fn next_sos(&self) -> u64 {
        self.next_sos.fetch_add(1, Ordering::Relaxed)
    }

    /// An SOS record as it is now (raised, pressed again, acknowledged): written down by
    /// the writer, never waited for.
    pub fn put_sos(&self, r: &SosRecord) {
        let entry = Entry::Sos(Box::new(r.clone()));
        let size = entry.size();
        if self.room_kept(size, "an SOS record") {
            self.hand(Job::Entry(entry, size));
        }
    }

    /// The SOS alerts nobody acknowledged whose last press is at `since_ms` or after, by
    /// first press, and the highest alert number in the log.
    pub fn open_sos(&self, since_ms: i64) -> io::Result<(Vec<SosRecord>, u64)> {
        let (mut out, mut highest) = (Vec::new(), 0);
        self.kv.read(|r| {
            r.scan(SOS_LOG, .., false, |_, v| {
                if let Ok(x) = serde_json::from_slice::<SosRecord>(&v) {
                    highest = highest.max(x.alert);
                    if x.ack_ms.is_none() && x.time_ms >= since_ms {
                        out.push(x);
                    }
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|x| (x.first_ms, x.key));
        Ok((out, highest))
    }

    /// The SOS records open at some time from `since_ms` until before `until_ms` (from
    /// their first press to their acknowledgement, or their last press while open), by
    /// first press.
    pub fn sos_records(&self, since_ms: i64, until_ms: i64) -> io::Result<Vec<SosRecord>> {
        let _ = self.flush();
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(SOS_LOG, .., false, |_, v| {
                if let Ok(x) = serde_json::from_slice::<SosRecord>(&v) {
                    let end = x.ack_ms.unwrap_or(x.time_ms).max(x.first_ms);
                    if x.first_ms < until_ms && end >= since_ms {
                        out.push(x);
                    }
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|x| (x.first_ms, x.key));
        Ok(out)
    }

    // ---- notes on the timeline

    /// A note, numbered and written at once (its `id` is set here).
    pub fn add_note(&self, mut n: Note) -> io::Result<Note> {
        self.kv.write(|w| {
            let id = meta_u64(w.get(META, "next_note")?).max(1);
            n.id = id;
            let v = serde_json::to_vec(&n).map_err(db_err)?;
            w.insert(NOTES, &id, v.as_slice())?;
            w.insert(META, "next_note", (id + 1).to_le_bytes().as_slice())?;
            Ok(n)
        })
    }

    /// Forgets note `id`: whether it was there.
    pub fn remove_note(&self, id: u64) -> io::Result<bool> {
        self.kv.write(|w| w.remove(NOTES, &id).map(|v| v.is_some()))
    }

    /// The notes from `since_ms` until before `until_ms` (any part of them), by time.
    pub fn notes(&self, since_ms: i64, until_ms: i64) -> io::Result<Vec<Note>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(NOTES, .., false, |_, v| {
                if let Ok(x) = serde_json::from_slice::<Note>(&v) {
                    let end = x.end_ms.unwrap_or(x.at_ms).max(x.at_ms);
                    if x.at_ms < until_ms && end >= since_ms {
                        out.push(x);
                    }
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|x| (x.at_ms, x.id));
        Ok(out)
    }
}
