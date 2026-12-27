//! What the store didn't take: held, put on the disk, and written once the store takes it.

use super::*;
use std::collections::BTreeSet;

/// The most of them written in one transaction.
const LATE_BATCH: usize = 200;

/// How long the store is left alone before what it didn't take is tried again.
const LATE_RETRY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });

/// The entries a program left in `file` as it ended ([`LATE_FILE`]), without those `store` has
/// after all (it ended between their write and the file's): they are written in order, so all
/// up to the last one there. A file that can't be read is said, and none.
pub(super) fn left_waiting(
    store: &idn_store::Store,
    file: &Path,
    log_name: Option<&str>,
) -> io::Result<VecDeque<Entry>> {
    let mut left: VecDeque<Entry> = match idn_common::fsutil::load_json(file) {
        Ok(l) => l.unwrap_or_default(),
        Err(e) => {
            crate::link::server::log_as(
                log_name,
                &format!("site manager: event journal: events kept as the store was away: {e}"),
            );
            return Ok(VecDeque::new());
        }
    };
    if left.is_empty() {
        return Ok(left);
    }
    let ids: BTreeSet<String> = store
        .read(|r| r.range_rev(STREAM_EVENTS, .., LATE_MOST))?
        .iter()
        .filter_map(|(_, v)| serde_json::from_slice::<Value>(v).ok())
        .filter_map(|v| v["id"].as_str().map(str::to_owned))
        .collect();
    let there = |e: &Entry| {
        let id = e.ev.as_ref().and_then(|v| v["id"].as_str());
        id.is_some_and(|id| ids.contains(id))
    };
    if let Some(last) = left.iter().rposition(there) {
        left.drain(..=last);
    }
    if left.is_empty() {
        let _ = std::fs::remove_file(file);
    }
    Ok(left)
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.spill();
    }
}

impl Inner {
    /// What waits for the store written to [`LATE_FILE`], when it isn't there as it is; with
    /// nothing waiting the file goes. A request's payload isn't written there: the sender's
    /// own words, which may be secret (its event says `payload_hidden`).
    fn spill(&self) {
        let Some(file) = &self.late_file else {
            return;
        };
        let mut failed = self.late_file_failed.lock_ok();
        let mut list: Vec<Entry> = {
            let mut late = self.late.lock_ok();
            if !std::mem::take(&mut late.unsaved) {
                return;
            }
            let over = late.waiting.len().saturating_sub(LATE_MOST);
            late.waiting.iter().skip(over).cloned().collect()
        };
        let r = if list.is_empty() {
            match std::fs::remove_file(file) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        } else {
            for ev in list.iter_mut().filter_map(|e| e.ev.as_mut()) {
                without_payload(ev);
            }
            serde_json::to_vec(&list)
                .map_err(idn_common::err::other)
                .and_then(|b| idn_common::fsutil::write_private(file, &b))
        };
        if let Err(e) = &r {
            self.late.lock_ok().unsaved = true;
            if !*failed {
                self.say(&format!("{LATE_FILE}: {e}"));
            }
        }
        *failed = r.is_err();
    }
}

impl Journal {
    /// Whether the store takes a write at all now: the count written as it is.
    fn takes_writes(&self) -> io::Result<()> {
        self.store_answers()?;
        self.0.store.write(|w| {
            let n = w.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0);
            w.insert(COUNTS, EVENTS_COUNT, &n)
        })
    }

    /// Writes `batch`, the first of what waits, one by one, after it failed whole with `why`:
    /// those written. One the store refuses twice while it takes other writes is dropped, and
    /// said. (It held back every event after it, until the oldest were lost.) `Err`: the store
    /// takes nothing now; what isn't written waits on. For the one who holds `late_writing`.
    fn write_each(&self, batch: Vec<Entry>, why: io::Error) -> io::Result<Vec<Entry>> {
        if self.takes_writes().is_err() {
            return Err(why);
        }
        let mut written = Vec::with_capacity(batch.len());
        for mut e in batch {
            let mut r = self.write(std::slice::from_mut(&mut e));
            if r.is_err() {
                // (Once more, the store seen to answer: it may have been away for a moment.)
                self.takes_writes()?;
                r = self.write(std::slice::from_mut(&mut e));
            }
            if let Err(why) = r {
                self.takes_writes()?;
                let ev = e.ev.as_ref();
                let what = |k: &str| ev.and_then(|v| v[k].as_str()).unwrap_or("-");
                self.say(&format!(
                    "an event the store refuses is left out ({}, id {}): {why}",
                    what("event"),
                    what("id")
                ));
            } else {
                written.push(e);
            }
            let mut late = self.0.late.lock_ok();
            late.waiting.pop_front();
            late.unsaved = true;
        }
        Ok(written)
    }

    /// Writes what the store didn't take before, oldest first, as far as it takes it now
    /// (one it refuses by itself left out, [`write_each`](Self::write_each)); `mine`, when it is among them, as it was kept. Nothing while another thread does so.
    pub(super) fn write_late(&self, mut mine: Option<&mut Entry>) -> io::Result<()> {
        let Some(_one) = self.0.late_writing.try_lock_ok() else {
            return Ok(());
        };
        loop {
            let (mut batch, lost) = {
                let mut late = self.0.late.lock_ok();
                let lost = late.waiting.len().saturating_sub(LATE_MOST);
                late.waiting.drain(..lost);
                late.unsaved |= lost > 0;
                let batch: Vec<Entry> = late.waiting.iter().take(LATE_BATCH).cloned().collect();
                (batch, lost)
            };
            if lost > 0 {
                self.say(&format!(
                    "{lost} events lost: the store has taken none for too long"
                ));
            }
            if batch.is_empty() {
                self.0.spill();
                return Ok(());
            }
            // (Only added to meanwhile, at the end: this thread alone takes away.)
            match self.write(&mut batch) {
                Ok(()) => {
                    let mut late = self.0.late.lock_ok();
                    late.waiting.drain(..batch.len());
                    late.unsaved = true;
                }
                Err(why) => batch = self.write_each(batch, why)?,
            }
            if !batch.is_empty() {
                self.say(&format!(
                    "the store takes events again: {} written late",
                    batch.len()
                ));
            }
            if let Some(mine) = mine.as_deref_mut()
                && let Some(ev) = &mut mine.ev
                && let Some(kept) = batch
                    .into_iter()
                    .filter_map(|e| e.ev)
                    .find(|k| k["id"] == ev["id"])
            {
                *ev = kept;
            }
        }
    }

    /// A thread that tries what the store didn't take again every [`LATE_RETRY`] until it is
    /// written: a quiet site has no next event to bring it along. Nothing when there is
    /// none, or one does so already. It doesn't keep the journal open. Before each wait what
    /// is left is put on the disk ([`Inner::spill`]).
    pub(super) fn retry_late(&self) {
        {
            let mut late = self.0.late.lock_ok();
            if late.retrying || late.waiting.is_empty() {
                return;
            }
            late.retrying = true;
        }
        let weak = self.downgrade();
        let started = std::thread::Builder::new()
            .name("idn-sm-journal".into())
            .spawn(move || {
                loop {
                    let Some(j) = weak.upgrade() else {
                        return;
                    };
                    j.0.spill();
                    drop(j);
                    std::thread::sleep(LATE_RETRY);
                    let Some(j) = weak.upgrade() else {
                        return;
                    };
                    // (Its failure was said as the event came.)
                    let _ = j.write_late(None);
                    let mut late = j.0.late.lock_ok();
                    if late.waiting.is_empty() {
                        late.retrying = false;
                        return;
                    }
                }
            });
        if started.is_err() {
            // (The next event tries again.)
            self.0.late.lock_ok().retrying = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{BACK_WITHIN, fails, journal, names};
    use super::*;
    use serde_json::json;

    /// An event the store doesn't take is written before the next one, in order and with the
    /// `id` it had; what the journal knows of the machine goes with it.
    #[test]
    fn an_event_the_store_didnt_take_is_written_before_the_next() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let j = open();
        let set = |on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", None);
            j.connected("ab", Way::Link, on, || true, ev)
        };
        // (Its own tries kept out of the way: only the next event brings it along.)
        j.0.late.lock_ok().retrying = true;
        assert!(set(true));
        // (Not for the offline, nor for the next event, nor asked whether it takes anything.)
        fails(&j, &[true, true, true]);
        assert!(set(false));
        let lost = j.add(json!({"event": "a"}));
        assert!(lost.get("n").is_none(), "not kept yet: no number");
        assert_eq!(names(&j), ["online"]);
        assert_eq!(j.add(json!({"event": "b"}))["n"], 4);
        assert_eq!(names(&j), ["online", "offline", "a", "b"]);
        let all = j.after(0, 10).unwrap();
        assert_eq!(all[2]["id"], lost["id"]);
        assert_eq!(all[2]["n"], 3);
        assert_eq!(j.last(), 4);
        assert!(j.0.late.lock_ok().waiting.is_empty());
        // Known as offline in the store too.
        assert!(open().0.here.lock_ok().is_empty());
    }

    /// An event the store refuses each time holds back none after it: it is left out, the
    /// others written in order; a store that is away for a moment loses none.
    #[test]
    fn an_event_the_store_refuses_holds_back_no_other() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        // (Its own tries kept out of the way: only the next event brings it along.)
        j.0.late.lock_ok().retrying = true;
        *j.0.refusing.lock_ok() = Some("bad");
        assert!(j.add(json!({"event": "bad"})).get("n").is_none());
        assert_eq!(j.add(json!({"event": "a"}))["n"], 1);
        assert!(j.0.late.lock_ok().waiting.is_empty());
        // Between two others, and the last one: it has no number.
        fails(&j, &[true]);
        j.add(json!({"event": "b"}));
        assert!(j.add(json!({"event": "bad"})).get("n").is_none());
        assert_eq!(j.add(json!({"event": "c"}))["n"], 3);
        assert_eq!(names(&j), ["a", "b", "c"]);
        // Away: the write, the batch; there again; away once for the entry alone.
        fails(&j, &[true, true, false, true]);
        j.add(json!({"event": "d"}));
        assert_eq!(j.add(json!({"event": "e"}))["n"], 5);
        assert_eq!(names(&j), ["a", "b", "c", "d", "e"]);
        assert!(j.0.late.lock_ok().waiting.is_empty());
    }

    /// A machine's version and the versions this Site Manager works with wait for the store as
    /// an event does, in their place among the events.
    #[test]
    fn a_version_the_store_didnt_take_is_remembered() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late-version");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let range = compat::Range {
            min: (0, 3, 2),
            newest_series: (0, 3),
        };
        let j = open();
        // (Its own tries kept out of the way: only the next event brings them along.)
        j.0.late.lock_ok().retrying = true;
        fails(&j, &[true, true, true]);
        assert_eq!(j.machine_version("ab", "0.4.1").as_deref(), Some(""));
        j.range_seen(&range);
        assert_eq!(j.0.late.lock_ok().waiting.len(), 2);
        assert_eq!(open().version_of("ab"), None);
        assert_eq!(j.add(json!({"event": "a"}))["n"], 1);
        assert!(j.0.late.lock_ok().waiting.is_empty());
        let j = open();
        assert_eq!(j.machine_version("ab", "0.4.1"), None);
        let other = compat::Range {
            min: (0, 4, 2),
            newest_series: (0, 4),
        };
        assert_eq!(j.range_before(&other), Some(range));
    }

    /// What the store didn't take is written by the next start, in order and once, when the
    /// program ends before: what was known of the machines with it, a request's payload left
    /// out. A file that can't be read stops nothing.
    #[test]
    fn what_waits_for_the_store_outlives_the_program() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late-file");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let file = dir.join(LATE_FILE);
        let open = || Journal::open(&store, &dir, None).unwrap();
        let j = open();
        // (Its own tries kept out of the way.)
        j.0.late.lock_ok().retrying = true;
        let set = |j: &Journal, on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", None);
            j.connected("ab", Way::Link, on, || true, ev)
        };
        assert!(set(&j, true));
        assert!(!file.exists());
        fails(&j, &[true; 16]);
        assert!(set(&j, false));
        assert_eq!(j.machine_version("ab", "0.4.1").as_deref(), Some(""));
        let late = j.add(json!({"event": "request", "payload": {"pin": "very-secret"}}));
        drop(j);
        let kept = std::fs::read(&file).expect("kept as it ends");
        assert!(!String::from_utf8_lossy(&kept).contains("very-secret"));

        let j = open();
        assert_eq!(names(&j), ["online", "offline", "request"]);
        let all = j.after(0, 10).unwrap();
        assert_eq!((&all[2]["id"], &all[2]["n"]), (&late["id"], &json!(3)));
        assert_eq!(all[2]["payload_hidden"], true);
        assert!(!file.exists(), "written: gone");
        assert!(j.0.here.lock_ok().is_empty(), "known as offline");
        assert_eq!(j.version_of("ab").as_deref(), Some("0.4.1"));
        assert!(set(&j, true));
        drop(j);

        // Ended between the write and the file's removal: written once all the same, and
        // what changed since stands.
        std::fs::write(&file, &kept).unwrap();
        let j = open();
        assert_eq!(names(&j), ["online", "offline", "request", "online"]);
        assert!(!file.exists());
        assert!(j.0.here.lock_ok().contains_key("ab"));
        drop(j);

        std::fs::write(&file, b"[{").unwrap();
        assert_eq!(open().last(), 4);
        assert!(!file.exists(), "set aside");
    }

    /// While the store stays away what waits is put on the disk by itself, not only as the
    /// program ends in order; it goes from there once written.
    #[test]
    fn what_waits_is_put_on_the_disk_at_once() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late-disk");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let file = dir.join(LATE_FILE);
        let j = Journal::open(&store, &dir, None).unwrap();
        fails(&j, &[true; 10_000]);
        j.put(json!({"event": "a"}));
        let within = Duration::from_secs(20);
        assert!(idn_common::testing::wait_until(within, || file.exists()));
        fails(&j, &[]);
        assert!(idn_common::testing::wait_until(within, || !file.exists()));
        assert_eq!(names(&j), ["a"]);
    }

    /// With no next event, what the store didn't take is written all the same.
    #[test]
    fn a_quiet_site_writes_what_the_store_didnt_take() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        fails(&j, &[true, true]);
        let ev = json!({"event": CLOCK_UNLOCKED, "fingerprint": "ab"});
        assert!(j.outage(ev.clone()));
        assert!(!j.outage(ev), "told");
        let written = || j.last() == 1;
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(20),
            written
        ));
        assert_eq!(names(&j), [CLOCK_UNLOCKED]);
    }

    /// While the store takes nothing the entries held are bounded, the oldest let go.
    #[test]
    fn what_waits_for_the_store_is_bounded() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        {
            let mut late = j.0.late.lock_ok();
            late.retrying = true;
            late.waiting = (0..LATE_MOST + 3)
                .map(|i| Entry {
                    ev: Some(complete(json!({"event": "x", "i": i}))),
                    also: Vec::new(),
                })
                .collect();
        }
        fails(&j, &[true, true]);
        assert!(j.write_late(None).is_err());
        let late = j.0.late.lock_ok();
        assert_eq!(late.waiting.len(), LATE_MOST);
        assert_eq!(late.waiting[0].ev.as_ref().unwrap()["i"], 3);
    }
}
