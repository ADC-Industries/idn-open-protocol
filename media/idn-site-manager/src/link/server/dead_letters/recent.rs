//! The recent items: messages and files the application's side took, kept a while for a
//! refusal that comes later, and found again by their id and machine.

use super::*;

/// How much of what was handed over is kept for a later refusal.
const RECENT_MAX_BYTES: u64 = 256 << 20;

/// The row key in [`RECENT_IDS`] of item `id` from machine `fp`.
fn recent_key(id: &[u8; 16], fp: &str) -> Vec<u8> {
    let mut k = id.to_vec();
    k.extend_from_slice(fp.as_bytes());
    k
}

/// Record `rec` of a handed-over message or file kept in the write `w` among the recent
/// ones, the oldest going while they hold more than `max_bytes`.
fn recent_in(w: &idn_store::Write<'_>, rec: &[u8], max_bytes: u64) -> io::Result<()> {
    let Some((fp, _, it)) = rec_parts(rec) else {
        return Ok(());
    };
    if it.op == wire::OP_VALUES {
        return Ok(());
    }
    let seq = w.get(COUNTS, "recent")?.unwrap_or(0) + 1;
    w.insert(COUNTS, "recent", &seq)?;
    let mut bytes = w.get(COUNTS, "recent_bytes")?.unwrap_or(0);
    w.insert(RECENT, &seq, rec)?;
    w.insert(RECENT_IDS, recent_key(&it.id, &fp).as_slice(), &seq)?;
    bytes += rec.len() as u64;
    while bytes > max_bytes {
        let Some((gone, old)) = w.pop_first(RECENT)? else {
            break;
        };
        bytes = bytes.saturating_sub(old.len() as u64);
        if let Some((fp, _, o)) = rec_parts(&old) {
            // (Handed over again since, sent again by hand: the row is the newer one's.)
            let key = recent_key(&o.id, &fp);
            if w.get(RECENT_IDS, key.as_slice())? == Some(gone) {
                w.remove(RECENT_IDS, key.as_slice())?;
            }
        }
    }
    w.insert(COUNTS, "recent_bytes", &bytes)
}

/// The stored record of item `id` from machine `fp` (`None`: whichever machine's, the
/// newest): among the recent ones, else still in the inbox.
pub(super) fn item_kept(
    r: &idn_store::Read<'_>,
    id: &[u8; 16],
    fp: Option<&str>,
) -> io::Result<Option<Vec<u8>>> {
    let newest = match fp {
        Some(fp) => r.get(RECENT_IDS, recent_key(id, fp).as_slice())?,
        None => {
            let (lo, mut hi) = (id.to_vec(), id.to_vec());
            hi.extend_from_slice(&[0xff; 64]);
            let mut newest: Option<u64> = None;
            r.scan(
                RECENT_IDS,
                lo.as_slice()..=hi.as_slice(),
                false,
                |_, seq| {
                    newest = newest.max(Some(seq));
                    Ok(true)
                },
            )?;
            newest
        }
    };
    if let Some(seq) = newest
        && let Some(v) = r.get(RECENT, &seq)?
    {
        return Ok(Some(v));
    }
    let mut found = None;
    r.scan(INBOX, .., false, |_, v| {
        if let Some((from, _, it)) = rec_parts(&v)
            && it.id == *id
            && fp.is_none_or(|fp| fp == from)
        {
            found = Some(v);
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(found)
}

impl SiteManager {
    /// Keeps a handed-over message or file among the recent ones (values aren't: they
    /// are retained topics already), the oldest going beyond the limit.
    pub(in crate::link::server) fn keep_recent(
        &self,
        w: &idn_store::Write<'_>,
        rec: &[u8],
    ) -> io::Result<()> {
        recent_in(w, rec, RECENT_MAX_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recent item is found while a copy of it is kept: the oldest going takes only its
    /// own place in the index. Two machines' items with one id are told apart.
    #[test]
    fn a_recent_item_is_found_by_its_machine_while_one_is_kept() {
        let dir = idn_common::testing::TempDir::new("idn-sm-recent");
        let db = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        db.write(|w| {
            w.create_table(INBOX)?;
            w.create_table(COUNTS)?;
            w.create_table(RECENT)?;
            w.create_table(RECENT_IDS)
        })
        .unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let rec = |fp: &str, id: u8, body: u8| {
            let mut it = Item::new(wire::OP_MESSAGE, "x", vec![body; 10]);
            it.id = [id; 16];
            let mut r = fp.as_bytes().to_vec();
            r.extend_from_slice(&0i64.to_le_bytes());
            r.extend_from_slice(&store::encode(&it));
            r
        };
        let max = 2 * rec(&a, 1, 0).len() as u64;
        let keep = |r: Vec<u8>| db.write(|w| recent_in(w, &r, max)).unwrap();
        let find = |id: u8, fp: Option<&str>| {
            db.read(|r| item_kept(r, &[id; 16], fp))
                .unwrap()
                .map(|v| rec_parts(&v).unwrap().2.payload[0])
        };
        // Handed over twice, then another: the first copy goes, the second is found.
        keep(rec(&a, 1, 10));
        keep(rec(&a, 1, 11));
        keep(rec(&a, 2, 20));
        assert_eq!(find(1, Some(&a)), Some(11));
        assert_eq!(find(1, None), Some(11));
        // Another machine's with the id of the one there: each its own; by the id alone,
        // the newest.
        keep(rec(&b, 2, 21));
        assert_eq!(find(1, None), None, "gone with its last copy");
        assert_eq!(find(2, Some(&a)), Some(20));
        assert_eq!(find(2, Some(&b)), Some(21));
        assert_eq!(find(2, None), Some(21));
        // Still in the inbox: found there, its machine's only.
        db.write(|w| w.insert(INBOX, &1, rec(&a, 3, 30).as_slice()))
            .unwrap();
        assert_eq!(find(3, Some(&a)), Some(30));
        assert_eq!(find(3, Some(&b)), None);
    }
}
