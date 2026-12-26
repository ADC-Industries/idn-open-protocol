//! Dead letters (idn-site-manager.md §SM.6.5): an item an application refused (`idn/<machine>/nack/<id>` or
//! `POST /api/dead-letters`), kept with the reason on the API until someone resolves it
//! (it stays, marked) or sends it again. An item going down that its machine won't take is
//! one too (`down`), and so is a machine's oldest item pushed out of the inbox by its
//! limit (`inbox_full`, without the item). Past a machine's limit of dead letters, or
//! their age, the oldest are dropped, counted (`dead_prune`).
//!
//! So a refusal that comes after the item was handed over still has the item, messages
//! and files the application's side took are kept among the recent ones, the newest
//! 256 MB.

use super::*;

/// How much of what was handed over is kept for a later refusal.
const RECENT_MAX_BYTES: u64 = 256 << 20;

/// Dead letters are pruned past their limits ([`InboxLimits::dead_max_per_machine`],
/// [`InboxLimits::dead_max_age`]) at most this often (as they are made, and hourly), and what
/// a pruning dropped is logged then, once for them all.
const DEAD_PRUNE_EVERY: Duration = Duration::from_secs(60);
/// The most dead letters dropped in one write.
const DEAD_DROP_PER_WRITE: usize = 1_000;
/// The dead letters dropped past their limits so far, in [`COUNTS`].
const DEAD_DROPPED: &str = "dead_dropped";

/// What pruning reads of a dead letter (the rest, its item too, isn't kept).
#[derive(Deserialize)]
struct DeadAge {
    fingerprint: Option<String>,
    at_ms: i64,
}

/// Of the dead letters `rows` (number, machine, last refused; by number, oldest first),
/// those to drop, oldest first: each whose last refusal is before `before_ms` (`true`:
/// for its age alone), and each machine's beyond its newest `per_machine`.
fn dead_to_drop(
    rows: &[(u64, Option<String>, i64)],
    per_machine: u64,
    before_ms: i64,
) -> Vec<(u64, bool)> {
    let mut kept: HashMap<&str, u64> = HashMap::new();
    let mut gone = Vec::new();
    for (seq, fp, at) in rows.iter().rev() {
        if *at < before_ms {
            gone.push((*seq, true));
            continue;
        }
        if let Some(fp) = fp.as_deref() {
            let n = kept.entry(fp).or_insert(0);
            *n += 1;
            if *n > per_machine {
                gone.push((*seq, false));
            }
        }
    }
    gone.reverse();
    gone
}

/// A dead letter as stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Dead {
    /// The item's id (hex).
    id: String,
    machine: Option<String>,
    fingerprint: Option<String>,
    kind: Option<String>,
    /// The item's op (a message, a file, …): sent again as it came (`None` with the item
    /// not kept).
    #[serde(default)]
    op: Option<u8>,
    /// The machine's tags when the item was refused, to send it again with.
    #[serde(default)]
    tags: Option<String>,
    time_ms: Option<i64>,
    arrived_ms: Option<i64>,
    /// The item's payload (base64), if it was still kept.
    payload: Option<String>,
    /// The application's reason: a code and words (e.g. `unsupported_version`,
    /// "unsupported version 2 for scada.silos").
    code: Option<String>,
    reason: String,
    by: String,
    at_ms: i64,
    /// Refused again after being sent again.
    times: u32,
    retries: u32,
    resolved: Option<Resolved>,
    /// An item that was going down to its machine and wasn't taken there:
    /// sent again, it goes down again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    down: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Resolved {
    by: String,
    at_ms: i64,
    note: String,
}

/// The error for a dead letter whose item isn't kept any more.
fn not_kept() -> io::Error {
    idn_common::code::Code::NotFound.io_as(
        io::ErrorKind::InvalidInput,
        "the item isn't kept any more; ask the machine's program to send it again",
    )
}

impl Dead {
    /// The item as it was (its id and time kept) and its machine, to send again: the one
    /// way both a sidecar's retry and the broker's build it back.
    fn to_item(&self) -> io::Result<(String, Item)> {
        let (Some(fp), Some(payload), Some(op)) = (
            self.fingerprint.clone(),
            self.payload.as_deref().and_then(unb64),
            self.op,
        ) else {
            return Err(not_kept());
        };
        if !sidecar::fingerprint_ok(&fp) {
            return Err(not_kept());
        }
        let mut it = Item::new(op, self.kind.as_deref().unwrap_or("x"), payload);
        if let Some(id) = idn_common::hex::unhex(&self.id).filter(|b| b.len() == 16) {
            it.id.copy_from_slice(&id);
        }
        it.time_ms = self.time_ms.unwrap_or(0);
        Ok((fp, it))
    }
}

/// Whether dead letter `d` is of the item `id_hex` from machine `fp`: an item is known by
/// its machine and id together (another machine's item may carry the same id). With the
/// machine unknown (the item no longer kept), by its id alone.
fn same_item(d: &Dead, id_hex: &str, fp: Option<&str>) -> bool {
    d.id == id_hex && fp.is_none_or(|fp| d.fingerprint.as_deref() == Some(fp))
}

fn rec_parts(rec: &[u8]) -> Option<(String, i64, Item)> {
    if rec.len() < 72 {
        return None;
    }
    let fp = String::from_utf8_lossy(&rec[..64]).into_owned();
    let at = i64::from_le_bytes(rec[64..72].try_into().ok()?);
    Some((fp, at, store::decode(&rec[72..])?))
}

/// What the open count reads of a dead letter: whether it was resolved (its item and the
/// rest not decoded).
#[derive(Deserialize)]
struct DeadOpen {
    resolved: Option<serde::de::IgnoredAny>,
}

/// How many dead letters are open (not resolved), each read for that alone, not decoded
/// whole into a list of them all.
fn dead_open(r: &idn_store::Read<'_>) -> io::Result<usize> {
    let mut open = 0;
    r.scan(DEAD, .., false, |_, v| {
        if serde_json::from_slice::<DeadOpen>(&v).is_ok_and(|d| d.resolved.is_none()) {
            open += 1;
        }
        Ok(true)
    })?;
    Ok(open)
}

/// Dead letter `seq` as stored (by its key, not a scan of them all); `None`: no
/// such one, or not readable.
fn dead_get(r: &idn_store::Read<'_>, seq: u64) -> io::Result<Option<Dead>> {
    Ok(r.get(DEAD, &seq)?
        .and_then(|v| serde_json::from_slice::<Dead>(&v).ok()))
}

fn dead_set(w: &idn_store::Write<'_>, seq: u64, d: &Dead) -> io::Result<()> {
    w.insert(
        DEAD,
        &seq,
        serde_json::to_vec(d).unwrap_or_default().as_slice(),
    )
}

/// Keeps a refusal of `fresh`'s item in the write `w`: counted on the open dead letter of
/// the same item when there is one (looked for in this write, so two refusals at once
/// make one), else `fresh` as a new one. Its number, and whether it is new.
fn dead_in(w: &idn_store::Write<'_>, fresh: &Dead) -> io::Result<(u64, bool)> {
    let fp = fresh.fingerprint.as_deref();
    let mut open = None;
    w.scan(DEAD, .., false, |k, v| {
        if let Ok(d) = serde_json::from_slice::<Dead>(&v)
            && d.resolved.is_none()
            && same_item(&d, &fresh.id, fp)
        {
            open = Some((k, d));
            return Ok(false);
        }
        Ok(true)
    })?;
    if let Some((seq, mut d)) = open {
        d.times += 1;
        d.code = fresh.code.clone().or(d.code);
        d.reason = fresh.reason.clone();
        d.at_ms = fresh.at_ms;
        dead_set(w, seq, &d)?;
        return Ok((seq, false));
    }
    Ok((dead_new(w, fresh)?, true))
}

/// `d` kept as a new dead letter in the write `w`, without looking for an open one of
/// the same item; its number.
fn dead_new(w: &idn_store::Write<'_>, d: &Dead) -> io::Result<u64> {
    let seq = w.get(COUNTS, "dead")?.unwrap_or(0) + 1;
    w.insert(COUNTS, "dead", &seq)?;
    dead_set(w, seq, d)?;
    Ok(seq)
}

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
fn item_kept(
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

/// Where a dead letter's item went when sent again.
enum SentAgain {
    /// Down to its machine again (its queue).
    Down,
    /// Back into a sidecar's inbox, under this sequence.
    Inbox(u64),
    /// Published again on the broker (built after the commit).
    Broker(Box<Machine>, String, i64, Item),
}

impl SiteManager {
    /// Keeps a handed-over message or file among the recent ones (values aren't: they
    /// are retained topics already), the oldest going beyond the limit.
    pub(super) fn keep_recent(&self, w: &idn_store::Write<'_>, rec: &[u8]) -> io::Result<()> {
        recent_in(w, rec, RECENT_MAX_BYTES)
    }

    fn dead_all(&self) -> io::Result<Vec<(u64, Dead)>> {
        let mut v = Vec::new();
        self.0.store.read(|r| {
            r.scan(DEAD, .., false, |k, d| {
                if let Ok(d) = serde_json::from_slice::<Dead>(&d) {
                    v.push((k, d));
                }
                Ok(true)
            })
        })?;
        Ok(v)
    }

    /// The open count, retained on `idn/site/dead-letters`, with how many were dropped
    /// past their limits so far (`dropped`).
    fn dead_announce(&self) {
        let open = self.0.store.read(dead_open).unwrap_or(0);
        let dropped = self.dead_dropped();
        let _ = self.0.broker.publish(&Msg::new(
            idn_mqtt::topic::SITE_DEAD_LETTERS,
            serde_json::to_vec(&serde_json::json!({ "open": open, "dropped": dropped }))
                .unwrap_or_default(),
            1,
            true,
        ));
    }

    /// Dead letters dropped past their limits so far.
    fn dead_dropped(&self) -> u64 {
        self.0
            .store
            .read(|r| r.get(COUNTS, DEAD_DROPPED))
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Whether a pruning of the dead letters is due ([`DEAD_PRUNE_EVERY`] since the
    /// last); from now on, not again for a while.
    pub(super) fn dead_prune_due(&self) -> bool {
        let mut last = self.0.dead_pruned.lock_ok();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < DEAD_PRUNE_EVERY) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// A pruning when one is due, off the caller's thread (a machine's batch or a
    /// refusal doesn't wait for it).
    fn dead_prune_soon(&self) {
        if !self.dead_prune_due() {
            return;
        }
        let me = self.clone();
        self.0.rt.spawn_blocking(move || me.dead_prune_logged());
    }

    /// [`dead_prune`](Self::dead_prune), what it dropped logged (once for them all) and
    /// told in the open count.
    pub(super) fn dead_prune_logged(&self) {
        match self.dead_prune() {
            Ok(0) => {}
            Ok(n) => {
                self.log(&format!(
                    "site manager: {n} dead letter(s) dropped past their limits ({} a \
                     machine, {} days; IDN_DEAD_MAX_PER_MACHINE, IDN_DEAD_MAX_DAYS), {} so far",
                    self.0.cfg.inbox.dead_max_per_machine,
                    self.0.cfg.inbox.dead_max_age.as_secs() / 86_400,
                    self.dead_dropped()
                ));
                self.dead_announce();
            }
            Err(e) => self.log(&format!("site manager: dead letters not pruned: {e}")),
        }
    }

    /// Dead letters past their limits dropped, oldest first, in writes of at most
    /// [`DEAD_DROP_PER_WRITE`]: each machine's beyond its newest
    /// [`InboxLimits::dead_max_per_machine`], and each last refused longer than
    /// [`InboxLimits::dead_max_age`] ago (one refused again meanwhile stays). Each counted in
    /// [`COUNTS`]. How many were dropped. (none ever was, and a machine's
    /// full inbox made them without end, filling the disk all the same.)
    pub(super) fn dead_prune(&self) -> io::Result<u64> {
        let before_ms = wire::now_ms() - self.0.cfg.inbox.dead_max_age.as_millis() as i64;
        let mut rows = Vec::new();
        self.0.store.read(|r| {
            r.scan(DEAD, .., false, |k, v| {
                if let Ok(d) = serde_json::from_slice::<DeadAge>(&v) {
                    rows.push((k, d.fingerprint, d.at_ms));
                }
                Ok(true)
            })
        })?;
        let gone = dead_to_drop(&rows, self.0.cfg.inbox.dead_max_per_machine, before_ms);
        let mut dropped = 0;
        for some in gone.chunks(DEAD_DROP_PER_WRITE) {
            dropped += self.0.store.write(|w| {
                let mut n = 0u64;
                for &(seq, for_age) in some {
                    let young = for_age
                        && w.get(DEAD, &seq)?
                            .and_then(|v| serde_json::from_slice::<DeadAge>(&v).ok())
                            .is_some_and(|d| d.at_ms >= before_ms);
                    if !young && w.remove(DEAD, &seq)?.is_some() {
                        n += 1;
                    }
                }
                let total = w.get(COUNTS, DEAD_DROPPED)?.unwrap_or(0) + n;
                w.insert(COUNTS, DEAD_DROPPED, &total)?;
                Ok(n)
            })?;
        }
        Ok(dropped)
    }

    /// An application refused the item `id_hex` (`{"code", "reason"}`). Kept as a dead
    /// letter (with the item, if it is still kept); a second refusal of an open one counts
    /// on it. Returns its number.
    pub fn refuse(&self, id_hex: &str, body: &serde_json::Value, by: &str) -> io::Result<u64> {
        self.refuse_from(id_hex, None, body, by)
    }

    /// [`refuse`](Self::refuse) of the item machine `fp` sent (`None`: not known which, by
    /// its id alone): another machine's item with the same id isn't taken for it.
    pub(super) fn refuse_from(
        &self,
        id_hex: &str,
        fp: Option<&str>,
        body: &serde_json::Value,
        by: &str,
    ) -> io::Result<u64> {
        let id: [u8; 16] = idn_common::hex::unhex(id_hex)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| idn_common::err::invalid_input("an item id is 32 hex digits"))?;
        let found = self.0.store.read(|r| item_kept(r, &id, fp))?;
        let found = found.and_then(|r| rec_parts(&r));
        self.refuse_with(id, found, body, by, |_| Ok(()))
    }

    /// The dead letter for item `id` refused with `body` (`{"code", "reason"}`) by `by`,
    /// `found` its record (machine, arrival, item) when it is known; `also` done in the
    /// same write (a stream's reject: the item out of the inbox), so the two are kept
    /// together or not at all. Returns its number.
    pub(super) fn refuse_with(
        &self,
        id: [u8; 16],
        found: Option<(String, i64, Item)>,
        body: &serde_json::Value,
        by: &str,
        also: impl FnOnce(&idn_store::Write<'_>) -> io::Result<()>,
    ) -> io::Result<u64> {
        let code = body.get("code").and_then(|v| v.as_str()).map(str::to_owned);
        let reason = body
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .chars()
            .take(2000)
            .collect::<String>();
        let d = self.dead_of(id, found, code, reason, by, false);
        let (seq, new) = self.0.store.write(|w| {
            let kept = dead_in(w, &d)?;
            also(w)?;
            Ok(kept)
        })?;
        self.dead_told(seq, new, &d);
        Ok(seq)
    }

    /// A new dead letter of item `id` (its record `found` when known: machine, arrival,
    /// item), the machine's record and tags read now.
    fn dead_of(
        &self,
        id: [u8; 16],
        found: Option<(String, i64, Item)>,
        code: Option<String>,
        reason: String,
        by: &str,
        down: bool,
    ) -> Dead {
        let m = found.as_ref().and_then(|(fp, _, _)| self.machine(fp));
        let tags = m.as_ref().map(|m| tags_text(&m.tags));
        Dead {
            id: idn_common::hex::hex(&id),
            machine: m.map(|m| m.topic),
            fingerprint: found.as_ref().map(|f| f.0.clone()),
            kind: found.as_ref().map(|f| f.2.kind.clone()),
            op: found.as_ref().map(|f| f.2.op),
            tags,
            time_ms: found.as_ref().map(|f| f.2.time_ms),
            arrived_ms: found.as_ref().map(|f| f.1),
            payload: found.as_ref().map(|f| b64(&f.2.payload)),
            code,
            reason,
            by: by.to_owned(),
            at_ms: wire::now_ms(),
            times: 1,
            retries: 0,
            resolved: None,
            down,
        }
    }

    /// A dead letter kept (`new`: made now, else refused again): the open count, the
    /// journal's event (published on `idn/site/events` as it is kept, §SM.6.2) and, for a
    /// new one, the audit.
    fn dead_told(&self, seq: u64, new: bool, d: &Dead) {
        self.dead_announce();
        self.journal_dead_letter(seq);
        if !new {
            return;
        }
        self.dead_prune_soon();
        let ev = serde_json::json!({
            "dead_letter": seq, "id": d.id, "machine": d.machine,
            "type": d.kind, "code": d.code, "reason": d.reason, "time_ms": d.at_ms,
            "down": d.down,
        });
        self.audit(
            &d.by,
            d.fingerprint.as_deref().unwrap_or(""),
            "dead_letter",
            ev,
        );
    }

    /// An item going down to machine `fp` (its queue's `key`) that won't be taken there:
    /// out of the queue and kept as a dead letter (`down`), in one write, so it no longer
    /// holds up the items behind it; sent again from there by
    /// hand ([`retry_dead`](Self::retry_dead)). `None`: it had left the queue meanwhile
    /// (dropped through the API).
    pub(crate) fn down_to_dead(
        &self,
        fp: &str,
        key: &[u8],
        it: &Item,
        code: &str,
        why: &str,
    ) -> io::Result<Option<u64>> {
        let d = self.dead_of(
            it.id,
            Some((fp.to_owned(), it.time_ms, it.clone())),
            Some(code.to_owned()),
            why.chars().take(2000).collect(),
            "site manager",
            true,
        );
        let kept = self.0.store.write(|w| {
            if w.remove(OUTBOUND, key)?.is_none() {
                return Ok(None);
            }
            dead_in(w, &d).map(Some)
        })?;
        let Some((seq, new)) = kept else {
            return Ok(None);
        };
        self.dead_told(seq, new, &d);
        Ok(Some(seq))
    }

    /// Machine `fp`'s oldest items out of the inbox, in the write `w`, when it has more
    /// there than the inbox's limit for one machine ([`InboxLimits::max_items`],
    /// [`InboxLimits::max_mb`]; a stopped application, or a hold of 0, would otherwise
    /// fill the disk), until it is 1% under it. Each is kept as a
    /// dead letter by `site manager`, code `inbox_full`, the reason saying so, without
    /// its item (kept, the items would fill the disk all the same). The dead letters'
    /// numbers, to be told once the write is done ([`inbox_trimmed`](Self::inbox_trimmed)).
    pub(super) fn inbox_trim_in(&self, w: &idn_store::Write<'_>, fp: &str) -> io::Result<Vec<u64>> {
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
    pub(super) fn inbox_trimmed(&self, fp: &str, made: &[u64]) {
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

    fn dead_view(seq: u64, d: &Dead, with_payload: bool) -> serde_json::Value {
        let mut v = serde_json::json!({
            "n": seq, "id": d.id, "machine": d.machine, "type": d.kind,
            "time_ms": d.time_ms, "arrived_ms": d.arrived_ms, "code": d.code,
            "reason": d.reason, "by": d.by, "at_ms": d.at_ms, "times": d.times,
            "retries": d.retries, "resolved": d.resolved.as_ref().map(|r| serde_json::json!({
                "by": r.by, "at_ms": r.at_ms, "note": r.note })),
            "kept": d.payload.is_some(), "down": d.down,
        });
        if with_payload && let Some(p) = d.payload.as_deref().and_then(unb64) {
            match String::from_utf8(p) {
                Ok(t) => v["text"] = serde_json::Value::String(t),
                Err(e) => v["payload"] = serde_json::Value::String(b64(e.as_bytes())),
            }
        }
        v
    }

    /// Dead letters, newest first (open ones only unless `all`), without their items.
    pub fn dead_letters(&self, all: bool) -> io::Result<Vec<serde_json::Value>> {
        let mut v = self.dead_all()?;
        v.reverse();
        Ok(v.iter()
            .filter(|(_, d)| all || d.resolved.is_none())
            .take(1000)
            .map(|(s, d)| Self::dead_view(*s, d, false))
            .collect())
    }

    /// One dead letter with its item (`text`, or `payload` in base64).
    pub fn dead_letter(&self, seq: u64) -> io::Result<Option<serde_json::Value>> {
        Ok(self
            .0
            .store
            .read(|r| dead_get(r, seq))?
            .map(|d| Self::dead_view(seq, &d, true)))
    }

    /// Marks a dead letter resolved (it stays, marked), read and written in one write.
    pub fn resolve_dead(&self, seq: u64, by: &str, note: &str) -> io::Result<bool> {
        let done = self.0.store.write(|w| {
            let Some(mut d) = dead_get(w, seq)? else {
                return Ok(None);
            };
            d.resolved = Some(Resolved {
                by: by.to_owned(),
                at_ms: wire::now_ms(),
                note: note.chars().take(2000).collect(),
            });
            dead_set(w, seq, &d)?;
            Ok(Some(d))
        })?;
        let Some(d) = done else {
            return Ok(false);
        };
        self.dead_announce();
        self.audit(
            by,
            d.fingerprint.as_deref().unwrap_or(""),
            "dead_letter.resolve",
            serde_json::json!({ "dead_letter": seq, "id": d.id, "note": note }),
        );
        Ok(true)
    }

    /// Sends a dead letter's item again, as it was (its id, times and tags), with `retry`,
    /// how many times it was: an item that was going down to its machine goes down again (to the end of its
    /// queue); one from a machine goes to the application's side again: a sidecar's back
    /// into the inbox (the event stream), else published on the broker (`retry` among its
    /// user properties). Its count and where it goes are written in one write: two callers
    /// at once each send it, each counted. `Ok(false)`: no such dead letter.
    pub fn retry_dead(&self, seq: u64, by: &str) -> io::Result<bool> {
        let sidecar = self.sidecar().is_some();
        let done = self.0.store.write(|w| {
            let Some(mut d) = dead_get(w, seq)? else {
                return Ok(None);
            };
            let (fp, it) = d.to_item()?;
            let m = self.find_machine(&fp)?.ok_or_else(|| {
                idn_common::code::Code::NotFound
                    .io_as(io::ErrorKind::InvalidInput, "the machine is gone")
            })?;
            d.retries += 1;
            dead_set(w, seq, &d)?;
            let tags = d.tags.clone().unwrap_or_else(|| tags_text(&m.tags));
            let arrived = d.arrived_ms.unwrap_or_else(wire::now_ms);
            let to = if d.down {
                Self::send_down_in(w, &fp, &it)?;
                SentAgain::Down
            } else if sidecar {
                let last = w.last(INBOX)?.map_or(0, |(k, _)| k);
                let n = w.get(COUNTS, "inbox")?.unwrap_or(0).max(last) + 1;
                w.insert(COUNTS, "inbox", &n)?;
                let mut rec = fp.as_bytes().to_vec();
                rec.extend_from_slice(&arrived.to_le_bytes());
                rec.extend_from_slice(&store::encode(&it));
                w.insert(INBOX, &n, rec.as_slice())?;
                w.insert(INBOX_TAGS, &n, tags.as_str())?;
                inbox_by_put(w, n, &rec)?;
                w.insert(sidecar::STREAM_RETRIES, &n, &d.retries)?;
                SentAgain::Inbox(n)
            } else {
                SentAgain::Broker(Box::new(m), tags, arrived, it)
            };
            Ok(Some((d, fp, to)))
        })?;
        let Some((d, fp, to)) = done else {
            return Ok(false);
        };
        match to {
            SentAgain::Down => self.downlink_notify(&fp).notify_one(),
            SentAgain::Inbox(n) => self.emit(Event::Stored(n)),
            SentAgain::Broker(m, tags, arrived, it) => {
                for mut msg in Self::to_mqtt(&m, arrived, &it, &tags) {
                    msg.props.user.push(("retry".into(), d.retries.to_string()));
                    let _ = self.0.broker.publish(&msg);
                }
            }
        }
        self.audit(
            by,
            &fp,
            "dead_letter.retry",
            serde_json::json!({ "dead_letter": seq, "id": d.id, "retry": d.retries }),
        );
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dead(id: &str, fp: Option<&str>) -> Dead {
        Dead {
            id: id.to_owned(),
            machine: None,
            fingerprint: fp.map(str::to_owned),
            kind: None,
            op: None,
            tags: None,
            time_ms: None,
            arrived_ms: None,
            payload: None,
            code: None,
            reason: String::new(),
            by: String::new(),
            at_ms: 0,
            times: 1,
            retries: 0,
            resolved: None,
            down: false,
        }
    }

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

    /// Another machine's item with the same id is another dead letter.
    #[test]
    fn a_dead_letter_is_its_machines_item() {
        let d = dead("ab", Some("fp-a"));
        assert!(same_item(&d, "ab", Some("fp-a")));
        assert!(!same_item(&d, "ab", Some("fp-b")));
        assert!(!same_item(&d, "cd", Some("fp-a")));
        // The machine unknown: by id.
        assert!(same_item(&d, "ab", None));
        assert!(!same_item(&dead("ab", None), "ab", Some("fp-a")));
    }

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

    /// The open count reads only whether each was resolved: the resolved ones aren't
    /// counted, a dead letter with its item kept is.
    #[test]
    fn the_open_dead_letters_are_counted() {
        let dir = idn_common::testing::TempDir::new("idn-sm-dead-open");
        let db = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        assert_eq!(db.read(dead_open).unwrap(), 0);
        db.write(|w| {
            dead_new(w, &dead("aa", Some("fp-a")))?;
            let mut kept = dead("bb", Some("fp-a"));
            kept.payload = Some("aGVsbG8=".into());
            kept.op = Some(wire::OP_MESSAGE);
            dead_new(w, &kept)?;
            let mut done = dead("cc", None);
            done.resolved = Some(Resolved {
                by: "admin".into(),
                at_ms: 5,
                note: "seen".into(),
            });
            dead_new(w, &done)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.read(dead_open).unwrap(), 2);
    }

    /// A machine over the limit is brought 1% under it (a limit under 100: to the limit).
    #[test]
    fn the_inbox_is_trimmed_a_little_under_its_limit() {
        assert_eq!(inbox_trim_to(100_000), 99_000);
        assert_eq!(inbox_trim_to(99), 99);
        assert_eq!(inbox_trim_to(1), 1);
        assert_eq!(inbox_trim_to(0), 0);
    }

    /// Each machine keeps its newest dead letters up to its limit; any past its age goes
    #[test]
    fn the_oldest_dead_letters_past_the_limits_go() {
        let (a, b) = (Some("a".to_owned()), Some("b".to_owned()));
        let rows: Vec<(u64, Option<String>, i64)> = vec![
            (1, None, 5),
            (2, a.clone(), 50),
            (3, b.clone(), 50),
            (4, a.clone(), 50),
            (5, a.clone(), 50),
            (6, None, 50),
            (7, a.clone(), 50),
            (8, b.clone(), 5),
        ];
        // Two a machine, refused at 10 or later.
        assert_eq!(
            dead_to_drop(&rows, 2, 10),
            [(1, true), (2, false), (4, false), (8, true)]
        );
        assert!(dead_to_drop(&rows, 4, 0).is_empty());
    }

    /// An item sent again and then taken over HTTP (`POST /api/inbox/{seq}/done`, not the
    /// stream's ack) leaves no retry count behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_item_taken_over_http_leaves_no_retry_count() {
        let d = idn_common::testing::TempDir::new("idn-sm-retry-done");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let retried = |sm: &SiteManager| {
            sm.0.store
                .read(|r| r.get(sidecar::STREAM_RETRIES, &120u64))
                .unwrap()
        };
        sm.0.store
            .write(|w| w.insert(sidecar::STREAM_RETRIES, &120u64, &1u32))
            .unwrap();
        assert_eq!(retried(&sm), Some(1));
        sm.inbox_done(120).unwrap();
        assert_eq!(retried(&sm), None);
        sm.shutdown().await;
    }

    /// The inbox read by a call gives an item as the event stream does, a binary payload's
    /// bytes too. It, a dead letter and a held command are as the Node.js binding's
    /// types say.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_inbox_lists_an_item_as_the_stream_gives_it() {
        use crate::dts::{interface, keys};
        let d = idn_common::testing::TempDir::new("idn-sm-inbox-form");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            // (Its inbox waits for the event stream: none goes to the broker meanwhile.)
            endpoint: Some(SidecarOptions::default()),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let fp = "a".repeat(64);
        sm.0.store
            .write(|w| {
                for (seq, body) in [(1u64, &b"{\"level\":5}"[..]), (2, &[0xff, 0x00, 0x01][..])] {
                    let mut r = fp.as_bytes().to_vec();
                    r.extend_from_slice(&7i64.to_le_bytes());
                    let it = Item::new(wire::OP_MESSAGE, "app.level", body.to_vec());
                    r.extend_from_slice(&store::encode(&it));
                    w.insert(INBOX, &seq, r.as_slice())?;
                }
                w.insert(sidecar::STREAM_RETRIES, &2u64, &3u32)
            })
            .unwrap();
        let listed = crate::site_api::messages::inbox_list(&sm, 0, None)
            .await
            .unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["payload"], serde_json::json!({ "level": 5 }));
        assert_eq!(listed[0]["fingerprint"], fp.as_str());
        assert_eq!(listed[0]["op"], "message");
        assert_eq!(listed[0]["arrived_ms"], 7);
        assert_eq!(listed[1]["payload_b64"], b64([0xff, 0x00, 0x01]));
        assert_eq!(listed[1]["retry"], 3, "how many times it was sent again");
        let mut every = keys(&listed[0]);
        every.extend(keys(&listed[1]));
        every.insert("msg".into());
        assert_eq!(interface("ItemMessage"), every);

        let mut full = dead("ab", Some(fp.as_str()));
        full.payload = Some(b64(b"text"));
        let short = SiteManager::dead_view(1, &full, false);
        assert_eq!(interface("DeadLetter"), keys(&short));
        sm.shutdown().await;
    }

    /// A Site Manager prunes its dead letters: a machine's beyond its limit, the oldest
    /// first, and one past its age; counted, the count in what is retained on
    /// `idn/site/dead-letters` (a full inbox made them without end).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dead_letters_past_their_limits_are_dropped() {
        let d = idn_common::testing::TempDir::new("idn-sm-dead-prune");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            inbox: InboxLimits {
                dead_max_per_machine: 3,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let now = wire::now_ms();
        let made: Vec<u64> =
            sm.0.store
                .write(|w| {
                    let mut made = Vec::new();
                    for i in 0..5u8 {
                        let mut x = dead(&format!("{i:02x}"), Some(a.as_str()));
                        x.at_ms = now;
                        made.push(dead_new(w, &x)?);
                    }
                    let mut x = dead("bb", Some(b.as_str()));
                    x.at_ms = now;
                    made.push(dead_new(w, &x)?);
                    // Last refused long ago (`at_ms` 0): past any age.
                    made.push(dead_new(w, &dead("cc", Some(b.as_str())))?);
                    Ok(made)
                })
                .unwrap();
        // (The start's own hourly pruning may run meanwhile: what is left is looked at.)
        sm.dead_prune().unwrap();
        let left: Vec<u64> = sm
            .dead_letters(true)
            .unwrap()
            .iter()
            .filter_map(|v| v["n"].as_u64())
            .collect();
        // Newest first: a's newest three and b's young one.
        assert_eq!(left, [made[5], made[4], made[3], made[2]]);
        assert_eq!(sm.dead_dropped(), 3);
        assert_eq!(sm.dead_prune().unwrap(), 0, "nothing more to drop");
        assert_eq!(sm.dead_dropped(), 3);
        sm.shutdown().await;
    }
}
