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

mod inbox_limit;
mod prune;
mod recent;

use recent::item_kept;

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

    /// Dead letter `seq` for its event: as the list gives it (without its item), and its
    /// machine's fingerprint, which the list doesn't give.
    pub(super) fn dead_for_event(
        &self,
        seq: u64,
    ) -> io::Result<Option<(serde_json::Value, Option<String>)>> {
        Ok(self
            .0
            .store
            .read(|r| dead_get(r, seq))?
            .map(|d| (Self::dead_view(seq, &d, false), d.fingerprint)))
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

    pub(super) fn dead(id: &str, fp: Option<&str>) -> Dead {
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
}
