//! Reading the journal: by place, the newest, and waiting for the next.

use super::*;

/// The longest [`Journal::wait`] pauses after a read that failed, before it answers.
const READ_PAUSE: Duration = Duration::from_millis(250);

impl Journal {
    /// The newest event's number (0: none yet).
    pub fn last(&self) -> u64 {
        *self.0.newest_now.lock_ok()
    }

    /// Changes as events are added (the newest number).
    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.newest.subscribe()
    }

    /// Events after `after`, at most `n` and some MiB ([`PAGE_BYTES`]), oldest first: every
    /// one, for a reader that keeps its own place (the application's stream, `GET
    /// /api/events`) and goes on from the last while it isn't the newest.
    pub fn after(&self, after: u64, n: usize) -> io::Result<Vec<Value>> {
        let rows = self.0.store.read(|r| events_page(r, after, u64::MAX, n))?;
        Ok(rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect())
    }

    /// The newest `n` events, newest first (`GET /api/v1/events/recent`).
    pub fn newest(&self, n: usize) -> Vec<Value> {
        let read = self.0.store.read(|r| {
            let (mut out, mut bytes) = (Vec::new(), 0);
            let mut before = u64::MAX;
            while out.len() < n && bytes < PAGE_BYTES {
                let most = ROWS.min(n - out.len());
                let rows = r.range_rev(STREAM_EVENTS, ..before, most)?;
                let more = rows.len() == most;
                for (k, v) in rows {
                    before = k;
                    bytes += v.len();
                    out.push((k, v));
                    if bytes >= PAGE_BYTES {
                        break;
                    }
                }
                if !more {
                    break;
                }
            }
            Ok(out)
        });
        read.unwrap_or_default()
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect()
    }

    /// For a reader that follows the newest (a push channel, a host): the events after
    /// place `seq`, oldest first, each with its number; the place to ask from next; and
    /// whether some after `seq` were skipped (more than a page behind, or `seq` past the
    /// newest: a store put back): the reader then reads the whole state again. While the
    /// store can't be read: none, and `seq` to ask from again. (The place moved on to the
    /// newest, past events the reader never got.)
    pub fn since(&self, seq: u64) -> Page {
        self.read_since(seq).unwrap_or((Vec::new(), seq, false))
    }

    /// [`since`](Self::since); `Err`: the store can't be read now.
    fn read_since(&self, seq: u64) -> io::Result<Page> {
        let last = self.last();
        let page = self.0.page as u64;
        let (from, missed) = if seq > last || last - seq > page {
            (last.saturating_sub(page), true)
        } else {
            (seq, false)
        };
        self.store_answers()?;
        let rows = self
            .0
            .store
            .read(|r| events_page(r, from, last, self.0.page))?;
        // The oldest kept may be past `seq + 1` (pruned): missed too.
        let gap = rows.first().is_some_and(|(n, _)| *n > from + 1) && from < last;
        let list: Vec<(u64, Value)> = rows
            .into_iter()
            .filter_map(|(n, v)| Some((n, serde_json::from_slice(&v).ok()?)))
            .collect();
        let next = list.last().map_or(last.max(from), |(n, _)| *n);
        Ok((list, next, missed || gap))
    }

    /// [`since`](Self::since), waiting up to `timeout` for one when there is none after
    /// `seq` yet (a host's thread, instead of polling).
    pub fn wait(&self, seq: u64, timeout: Duration) -> (Vec<(u64, Value)>, u64, bool) {
        let end = Instant::now() + timeout;
        let mut g = self.0.newest_now.lock_ok();
        // (A place past the newest: answered at once, as missed.)
        while *g == seq {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = self
                .0
                .added
                .wait_timeout(g, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        drop(g);
        self.read_since(seq).unwrap_or_else(|_| {
            // (A moment's pause: a reader that asks again at once doesn't spin.)
            let left = end.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(READ_PAUSE));
            (Vec::new(), seq, false)
        })
    }

    /// A push channel's new events since `seen` (each a message), `seen` moved on; for a
    /// caller below Operator (`payloads: false`) without a request's payload (§SM.3.2).
    /// A channel more than a page behind is told first (`events_missed`, §SM.7.5).
    pub fn pushed(&self, seen: &mut u64, payloads: bool) -> Vec<String> {
        if *seen == self.last() {
            return Vec::new();
        }
        let (list, next, missed) = self.since(*seen);
        *seen = next;
        let missed = missed.then(|| {
            serde_json::json!({"msg": "events_missed", "type": "events_missed"}).to_string()
        });
        missed
            .into_iter()
            .chain(list.into_iter().map(|(_, mut v)| {
                if !payloads {
                    without_payload(&mut v);
                }
                v.to_string()
            }))
            .collect()
    }
}

/// The events after `after` up to `last`, oldest first: at most `n`, and no further than the
/// one that takes them past [`PAGE_BYTES`].
fn events_page(
    r: &idn_store::Read<'_>,
    after: u64,
    last: u64,
    n: usize,
) -> io::Result<Vec<(u64, Vec<u8>)>> {
    let (mut out, mut from, mut bytes) = (Vec::new(), after, 0);
    while out.len() < n && from < last {
        let most = ROWS.min(n - out.len());
        let rows = r.range(STREAM_EVENTS, from + 1..=last, most)?;
        let more = rows.len() == most;
        for (k, v) in rows {
            from = k;
            bytes += v.len();
            out.push((k, v));
            if bytes >= PAGE_BYTES {
                return Ok(out);
            }
        }
        if !more {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fails, journal};
    use super::*;
    use serde_json::json;

    /// Large events are read a few at a time, by every reader, none skipped; one too large is
    /// kept without what made it so.
    #[test]
    fn large_events_are_read_a_few_at_a_time() {
        let (_d, j) = journal(1000, 500);
        let large = "x".repeat(200 << 10);
        for i in 0..100 {
            j.add(json!({"event": "note", "i": i, "value": large}));
        }
        let (mut after, mut reads) = (0, 0);
        while after < j.last() {
            let got = j.after(after, 256).unwrap();
            assert!(!got.is_empty() && got.len() < 50, "{}", got.len());
            assert_eq!(got[0]["n"], after + 1, "none skipped");
            after = got.last().unwrap()["n"].as_u64().unwrap();
            reads += 1;
        }
        assert!(reads > 2);
        let (list, next, missed) = j.since(0);
        assert!(list.len() < 50 && next == list.len() as u64 && !missed);
        let newest = j.newest(100);
        assert!(newest.len() < 50 && newest[0]["i"] == 99);
        let huge = "x".repeat(1 << 20);
        let kept = j.add(json!({"event": "note", "name": huge, "value": [huge], "i": 1}));
        assert!(kept.to_string().len() < EVENT_MOST);
        assert!(kept["cut"] == true && kept["i"] == 1 && kept["event"] == "note");
        assert!(kept["value"].is_null() && kept["name"].as_str().unwrap().len() == 256);
    }

    /// The application's reader (every event, its own place) and the push channel's (the
    /// newest, a page at most) read the same entries.
    #[test]
    fn both_readers_read_one_store() {
        let (_d, j) = journal(KEPT_DEFAULT, 3);
        for i in 0..5 {
            j.put(json!({"event": "x", "i": i}));
        }
        let all = j.after(0, 100).unwrap();
        assert_eq!(all.len(), 5);
        // Behind by more than a page: the newest page, missed.
        let (list, next, missed) = j.since(0);
        assert!(missed);
        assert_eq!(list.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [3, 4, 5]);
        assert_eq!(next, 5);
        assert_eq!(list[2].1, all[4]);
        // Within a page: each after the place, none missed.
        let (list, next, missed) = j.since(3);
        assert!(!missed);
        assert_eq!(list.len(), 2);
        assert_eq!(next, 5);
        // A place past the newest (a store put back): the newest, missed.
        let (_, _, missed) = j.since(99);
        assert!(missed);
        let mut seen = 4;
        assert_eq!(j.pushed(&mut seen, true).len(), 1);
        assert_eq!(seen, 5);
        assert!(j.pushed(&mut seen, true).is_empty());
        assert_eq!(j.newest(2)[0]["i"], 4);
    }

    /// A waiting reader is woken by an event added from another thread.
    #[test]
    fn a_waiting_reader_is_woken() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let j2 = j.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            j2.put(json!({"event": "late"}));
        });
        let (list, next, _) = j.wait(0, Duration::from_secs(5));
        t.join().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(next, 1);
    }

    /// A read that fails leaves the reader where it is: it gets the events at its next ask.
    #[test]
    fn a_failed_read_skips_no_events() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        for i in 0..3 {
            j.put(json!({"event": "x", "i": i}));
        }
        fails(&j, &[true]);
        assert_eq!(j.since(1), (Vec::new(), 1, false));
        assert_eq!(j.since(1).0.len(), 2);
        fails(&j, &[true]);
        assert_eq!(j.wait(1, Duration::from_millis(20)), (Vec::new(), 1, false));
        let mut seen = 1;
        fails(&j, &[true]);
        assert!(j.pushed(&mut seen, true).is_empty());
        assert_eq!(seen, 1);
        assert_eq!(j.pushed(&mut seen, true).len(), 2);
        assert_eq!(seen, 3);
    }
}
