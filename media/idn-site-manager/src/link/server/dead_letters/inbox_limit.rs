//! The inbox's limit for one machine: its oldest items out when it has more, and a
//! dead letter made of each, without the item.

use super::*;

/// The code of a dead letter made of an item the inbox's limit for its machine pushed
/// out.
pub(crate) const INBOX_FULL: &str = "inbox_full";

/// What a machine over the inbox's limit `most` is brought down to: the limit less 1%,
/// so its oldest items go in groups, not one at every batch.
fn inbox_trim_to(most: u64) -> u64 {
    most - most / 100
}

/// Machine `fp`'s oldest inbox items taken out in the write `w` when it has more there
/// than `most_items` or `most_bytes`, until it is 1% under both ([`inbox_trim_to`]), its
/// index rows and counts with them: each one's sequence and record (`None`: an index row
/// whose item had gone).
fn inbox_trim_rows(
    w: &idn_store::Write<'_>,
    fp: &str,
    most_items: u64,
    most_bytes: u64,
) -> io::Result<Vec<(u64, Option<Vec<u8>>)>> {
    let (mut items, mut bytes) = inbox_held(w, fp)?;
    let mut taken = Vec::new();
    if items <= most_items && bytes <= most_bytes {
        return Ok(taken);
    }
    let (to_items, to_bytes) = (inbox_trim_to(most_items), inbox_trim_to(most_bytes));
    let (lo, hi) = (inbox_by_key(fp, 0), inbox_by_key(fp, u64::MAX));
    'trim: while items > to_items || bytes > to_bytes {
        let rows = w.range(INBOX_BY, lo.as_slice()..=hi.as_slice(), 256)?;
        if rows.is_empty() {
            // Nothing of it indexed: nothing of it counted either.
            (items, bytes) = (0, 0);
            break;
        }
        for (key, size) in rows {
            if items <= to_items && bytes <= to_bytes {
                break 'trim;
            }
            w.remove(INBOX_BY, key.as_slice())?;
            items = items.saturating_sub(1);
            bytes = bytes.saturating_sub(size);
            let Some(seq) = key
                .get(fp.len()..)
                .and_then(|b| <[u8; 8]>::try_from(b).ok())
                .map(u64::from_be_bytes)
            else {
                continue;
            };
            let rec = w.remove(INBOX, &seq)?;
            w.remove(INBOX_TAGS, &seq)?;
            // (Looked at first: a removal would make the table where there is none.)
            if w.get(sidecar::STREAM_RETRIES, &seq)?.is_some() {
                w.remove(sidecar::STREAM_RETRIES, &seq)?;
            }
            taken.push((seq, rec));
        }
    }
    inbox_held_set(w, fp, items, bytes)?;
    Ok(taken)
}

impl SiteManager {
    /// Machine `fp`'s oldest items out of the inbox, in the write `w`, when it has more
    /// there than the inbox's limit for one machine ([`InboxLimits::max_items`],
    /// [`InboxLimits::max_mb`]; a stopped application, or a hold of 0, would otherwise
    /// fill the disk), until it is 1% under it. Each is kept as a
    /// dead letter by `site manager`, code `inbox_full`, the reason saying so, without
    /// its item (kept, the items would fill the disk all the same). The dead letters'
    /// numbers, to be told once the write is done ([`inbox_trimmed`](Self::inbox_trimmed)).
    pub(in crate::link::server) fn inbox_trim_in(
        &self,
        w: &idn_store::Write<'_>,
        fp: &str,
    ) -> io::Result<Vec<u64>> {
        let inbox = &self.0.cfg.inbox;
        let (most_items, most_bytes) = (inbox.max_items, inbox.max_mb.saturating_mul(1 << 20));
        let taken = inbox_trim_rows(w, fp, most_items, most_bytes)?;
        let mut made = Vec::with_capacity(taken.len());
        if taken.is_empty() {
            return Ok(made);
        }
        let reason = format!(
            "the inbox held more of this machine's items than its limit ({most_items} items, \
             {} MiB: IDN_INBOX_MAX_ITEMS, IDN_INBOX_MAX_MB) while the application's side \
             didn't take them: the oldest left the inbox, not kept",
            most_bytes >> 20
        );
        let m = self.machine(fp);
        let tags = m.as_ref().map(|m| tags_text(&m.tags));
        let topic = m.map(|m| m.topic);
        for (_, rec) in taken {
            let Some((_, at, it)) = rec.as_deref().and_then(rec_parts) else {
                continue;
            };
            let d = Dead {
                id: it.id_hex(),
                machine: topic.clone(),
                fingerprint: Some(fp.to_owned()),
                kind: Some(it.kind.clone()),
                op: Some(it.op),
                tags: tags.clone(),
                time_ms: Some(it.time_ms),
                arrived_ms: Some(at),
                payload: None,
                code: Some(INBOX_FULL.to_owned()),
                reason: reason.clone(),
                by: "site manager".to_owned(),
                at_ms: wire::now_ms(),
                times: 1,
                retries: 0,
                resolved: None,
                down: false,
            };
            made.push(dead_new(w, &d)?);
        }
        Ok(made)
    }

    /// Dead letters `made` of machine `fp`'s items the inbox's limit pushed out
    /// ([`inbox_trim_in`](Self::inbox_trim_in)), told once for them all: the open count,
    /// one `inbox_full` event in the journal (on `idn/site/events`), one audit line and
    /// one log line.
    pub(in crate::link::server) fn inbox_trimmed(&self, fp: &str, made: &[u64]) {
        let (Some(first), Some(last)) = (made.first(), made.last()) else {
            return;
        };
        // (Past the machine's limit of dead letters, its oldest go: else these fill the
        // disk in the inbox's place.)
        self.dead_prune_soon();
        self.dead_announce();
        let machine = self.machine(fp).map(|m| m.topic).unwrap_or_default();
        let ev = serde_json::json!({
            "machine": machine, "fingerprint": fp, "code": INBOX_FULL,
            "items": made.len(), "dead_letters": [first, last],
        });
        let mut journal = ev.clone();
        journal["event"] = INBOX_FULL.into();
        journal["name"] = self.name_of(fp).into();
        self.journal(journal);
        self.audit("site manager", fp, "inbox.full", ev);
        self.log(&format!(
            "site manager: {machine}: more in the inbox than its limit; its {} oldest items \
             are dead letters {first}-{last}, not kept",
            made.len()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine over the inbox's limit loses its oldest items, down to 1% under it, its
    /// counts following; another machine's items stay; an item taken twice is counted off
    /// once.
    #[test]
    fn the_inbox_keeps_a_machine_under_its_limit() {
        let dir = idn_common::testing::TempDir::new("idn-sm-inbox-limit");
        let db = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let (a, b) = (a.as_str(), b.as_str());
        let rec = |fp: &str, n: u8| {
            let mut r = fp.as_bytes().to_vec();
            r.extend_from_slice(&0i64.to_le_bytes());
            r.extend_from_slice(&store::encode(&Item::new(
                wire::OP_MESSAGE,
                "x",
                vec![n; 10],
            )));
            r
        };
        let size = rec(a, 0).len() as u64;
        // 300 items: every third machine b's (100), the rest machine a's (200).
        db.write(|w| {
            for seq in 1..=300u64 {
                let fp = if seq % 3 == 0 { b } else { a };
                let r = rec(fp, seq as u8);
                w.insert(INBOX, &seq, r.as_slice())?;
                inbox_by_put(w, seq, &r)?;
            }
            Ok(())
        })
        .unwrap();
        let held = |fp: &str| db.read(|r| inbox_held(r, fp)).unwrap();
        assert_eq!(held(a), (200, 200 * size));
        assert_eq!(held(b), (100, 100 * size));
        // At the limit: nothing goes.
        let taken = db.write(|w| inbox_trim_rows(w, a, 200, u64::MAX)).unwrap();
        assert!(taken.is_empty());
        // Over the item limit: the oldest go, down to 1% under it (100 → 99).
        let a_seqs: Vec<u64> = (1..=300).filter(|s| s % 3 != 0).collect();
        let taken = db.write(|w| inbox_trim_rows(w, a, 100, u64::MAX)).unwrap();
        let seqs: Vec<u64> = taken.iter().map(|(s, _)| *s).collect();
        assert_eq!(seqs, a_seqs[..101].to_vec());
        assert!(taken.iter().all(|(_, r)| r.is_some()));
        assert_eq!(held(a), (99, 99 * size));
        assert_eq!(held(b), (100, 100 * size), "another machine's items stay");
        assert!(db.read(|r| r.get(INBOX, &a_seqs[100])).unwrap().is_none());
        assert!(db.read(|r| r.get(INBOX, &a_seqs[101])).unwrap().is_some());
        // Over the byte limit: as many as bring it 1% under.
        let most = 50 * size;
        let taken = db.write(|w| inbox_trim_rows(w, b, u64::MAX, most)).unwrap();
        let left = held(b);
        assert!(left.1 <= most - most / 100, "{left:?}");
        assert!(
            left.1 + size > most - most / 100,
            "no more than needed: {left:?}"
        );
        assert_eq!(left.0 + taken.len() as u64, 100);
        // An item done (as `inbox_done_in` does it) is counted off once, however often.
        let seq = a_seqs[101];
        db.write(|w| {
            let r = w.remove(INBOX, &seq)?.unwrap();
            inbox_by_take(w, seq, &r)?;
            inbox_by_take(w, seq, &r)
        })
        .unwrap();
        assert_eq!(held(a), (98, 98 * size));
        // A limit of none takes them all; the counts go with the last.
        let taken = db.write(|w| inbox_trim_rows(w, a, 0, u64::MAX)).unwrap();
        assert_eq!(taken.len(), 98);
        assert_eq!(held(a), (0, 0));
        let key = format!("inbox_items/{a}");
        assert!(db.read(|r| r.get(COUNTS, key.as_str())).unwrap().is_none());
    }

    /// A machine over the limit is brought 1% under it (a limit under 100: to the limit).
    #[test]
    fn the_inbox_is_trimmed_a_little_under_its_limit() {
        assert_eq!(inbox_trim_to(100_000), 99_000);
        assert_eq!(inbox_trim_to(99), 99);
        assert_eq!(inbox_trim_to(1), 1);
        assert_eq!(inbox_trim_to(0), 0);
    }
}
