//! The event stream's side (sidecar §SC.3): inbox items as the application takes them,
//! acknowledged or refused one by one, and a journal of events (joins, revocations, dead
//! letters, online and offline, recoveries) kept on the volume, so a stream that comes
//! back after either side restarted carries on where it was.

use super::*;

impl SiteManager {
    /// This volume's stream id: a stream's event numbers belong to it. A snapshot gets a
    /// new one, and every restore another ([`renew_after_restore`](super::renew_after_restore)),
    /// so after a restore the application sees another id and reads the journal from its
    /// start (the events' `id`s tell repeats).
    pub fn stream_id(&self) -> io::Result<String> {
        if let Some(id) = self.0.store.read(|r| r.get(STREAM_META, "stream_id"))? {
            return Ok(id);
        }
        // Made in a write that looks again: two callers at once agree on one.
        self.0.store.write(|w| {
            if let Some(id) = w.get(STREAM_META, "stream_id")? {
                return Ok(id);
            }
            let id = idn_open_protocol::random::token_hex(16);
            w.insert(STREAM_META, "stream_id", id.as_str())?;
            Ok(id)
        })
    }

    /// Adds an event to the journal (`event` names it); its number and id are added, and
    /// it is published on `idn/site/events` as it was kept (one schema for both,
    /// §SM.6.2). Failures are logged: an event is never worth stopping for.
    pub fn journal(&self, mut ev: serde_json::Value) {
        let r = self.0.store.write(|w| {
            let n = w.get(COUNTS, "stream_events")?.unwrap_or(0) + 1;
            w.insert(COUNTS, "stream_events", &n)?;
            ev["msg"] = "event".into();
            ev["n"] = n.into();
            ev["id"] = idn_open_protocol::random::token_hex(16).into();
            if ev.get("time_ms").is_none() {
                ev["time_ms"] = wire::now_ms().into();
            }
            w.insert(
                STREAM_EVENTS,
                &n,
                serde_json::to_vec(&ev).map_err(err)?.as_slice(),
            )?;
            if n % 1000 == 0 && n > JOURNAL_KEPT {
                // Only the newest JOURNAL_KEPT stay.
                w.remove_range(STREAM_EVENTS, ..=(n - JOURNAL_KEPT))?;
            }
            Ok(n)
        });
        match r {
            Ok(n) => {
                self.0.sidecar.journal.send_replace(n);
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!("site manager: event journal: {e}"));
                // (Still said on the broker, with an id of its own.)
                if ev.get("id").is_none() {
                    ev["id"] = idn_open_protocol::random::token_hex(16).into();
                }
                if ev.get("time_ms").is_none() {
                    ev["time_ms"] = wire::now_ms().into();
                }
            }
        }
        let _ = self.0.broker.publish(&Msg::new(
            "idn/site/events",
            serde_json::to_vec(&ev).unwrap_or_default(),
            1,
            false,
        ));
    }

    /// The newest journal event's number (0: none yet).
    pub fn journal_last(&self) -> io::Result<u64> {
        self.0
            .store
            .read(|r| Ok(r.get(COUNTS, "stream_events")?.unwrap_or(0)))
    }

    /// Journal events after `after`, at most `n`, oldest first.
    pub fn journal_after(&self, after: u64, n: usize) -> io::Result<Vec<serde_json::Value>> {
        let mut out: Vec<serde_json::Value> = Vec::new();
        self.0.store.read(|r| {
            r.scan(STREAM_EVENTS, after.saturating_add(1).., false, |_, v| {
                if let Ok(j) = serde_json::from_slice(&v) {
                    out.push(j);
                }
                Ok(out.len() < n)
            })
        })?;
        Ok(out)
    }

    /// Changes as journal events are added (the newest number).
    pub fn journal_watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.sidecar.journal.subscribe()
    }

    /// A stream begins: the one before (if any) is told to end. `None` while stopping.
    pub fn stream_take_over(&self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        if self.stopping() {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        if let Some(old) = self.0.sidecar.stream.lock_ok().replace(tx) {
            let _ = old.send(());
        }
        Some(rx)
    }

    /// A stream ended (its slot freed, unless another took it already).
    pub fn stream_ended(&self) {
        let mut s = self.0.sidecar.stream.lock_ok();
        if s.as_ref().is_some_and(|tx| tx.is_closed()) {
            *s = None;
        }
    }

    /// An inbox item as the stream sends it: its sequence (to acknowledge it by) and id
    /// (to tell repeats), the machine, its tags when the item arrived, the item's type,
    /// its format version (an SQL module envelope's `version`), the machine's and the
    /// arrival times, the retry's number for a dead letter sent again, and the payload:
    /// JSON as it is, anything else (a file) in base64.
    pub fn stream_item(&self, seq: u64, fp: &str, at: i64, it: &Item) -> serde_json::Value {
        let m = self.machine(fp);
        let tags = self
            .inbox_tags(seq)
            .or_else(|| m.as_ref().map(|m| tags_text(&m.tags)))
            .unwrap_or_default();
        let op = match it.op {
            wire::OP_VALUES => "values",
            wire::OP_FILE => "file",
            _ => "message",
        };
        // (A large file's event, `idn.file`, is JSON: its description and download.)
        let json: Option<serde_json::Value> =
            if it.op == wire::OP_FILE && it.kind != idn_link::files::KIND {
                None
            } else {
                serde_json::from_slice(&it.payload).ok()
            };
        let version = json
            .as_ref()
            .and_then(|j| j.get("version"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let mut v = serde_json::json!({
            "msg": "item",
            "seq": seq,
            "id": it.id_hex(),
            "machine": m.as_ref().map(|m| m.topic.clone()),
            "name": m.as_ref().map(|m| m.name.clone()),
            "fingerprint": fp,
            "tags": tags_of(&tags),
            "op": op,
            "type": it.kind,
            "version": version,
            "time_ms": it.time_ms,
            "arrived_ms": at,
        });
        if let Some(n) = self.stream_retry(seq) {
            v["retry"] = n.into();
        }
        match json {
            Some(j) => v["payload"] = j,
            None => v["payload_b64"] = b64(&it.payload).into(),
        }
        v
    }

    fn stream_retry(&self, seq: u64) -> Option<u32> {
        self.0
            .store
            .read(|r| r.get(STREAM_RETRIES, &seq))
            .ok()
            .flatten()
    }

    /// Acknowledges inbox items (the application has committed them): gone from the
    /// inbox, messages kept a while among the recent ones for a later refusal.
    pub fn stream_ack(&self, seqs: &[u64]) -> io::Result<()> {
        self.inbox_done_all(seqs)?;
        self.forget_retries(seqs);
        Ok(())
    }

    fn forget_retries(&self, seqs: &[u64]) {
        let r = (|| {
            // Most items were never retried: no commit for them.
            if self.0.store.read(|r| r.is_empty(STREAM_RETRIES))? {
                return Ok(());
            }
            self.0.store.write(|w| {
                for s in seqs {
                    w.remove(STREAM_RETRIES, s)?;
                }
                Ok(())
            })
        })();
        if let Err(e) = r {
            idn_open_protocol::log::log(&format!("site manager: retries: {e}"));
        }
    }

    /// Of `seqs`, those no longer in the inbox (acknowledged some other way).
    pub fn inbox_gone(&self, seqs: &[u64]) -> io::Result<Vec<u64>> {
        self.0.store.read(|r| {
            let mut out = Vec::new();
            for s in seqs {
                if r.get(INBOX, s)?.is_none() {
                    out.push(*s);
                }
            }
            Ok(out)
        })
    }

    /// The application refuses inbox item `seq`: it becomes a dead letter (idn-site-manager.md §SM.6.5, the
    /// item kept with it), leaves the inbox, and the journal says so. Returns the dead
    /// letter's number.
    pub fn reject_item(
        &self,
        seq: u64,
        code: Option<&str>,
        reason: &str,
        by: &str,
    ) -> io::Result<u64> {
        let Some((_, fp, at, it)) = self
            .inbox(seq.saturating_sub(1), 1)?
            .into_iter()
            .next()
            .filter(|(s, ..)| *s == seq)
        else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("item {seq} isn't waiting (acknowledged already?)"),
            ));
        };
        let body = serde_json::json!({ "code": code, "reason": reason });
        // The item as it is in the inbox: no search for it by id.
        let n = self.refuse_found(it.id, Some((fp, at, it)), &body, by)?;
        self.stream_ack(&[seq])?;
        Ok(n)
    }

    /// Dead letter `n` (just made, or refused again) into the journal (and onto
    /// `idn/site/events`), without its item.
    pub fn journal_dead_letter(&self, n: u64) {
        let Ok(Some(mut d)) = self.dead_letter(n) else {
            return;
        };
        if let Some(o) = d.as_object_mut() {
            o.remove("text");
            o.remove("payload");
            o.remove("time_ms");
            if let Some(n) = o.remove("n") {
                o.insert("dead_letter".into(), n);
            }
            if let Some(t) = o.remove("type") {
                o.insert("item_type".into(), t);
            }
            // (The event's own `id` is the journal's.)
            if let Some(id) = o.remove("id") {
                o.insert("item_id".into(), id);
            }
        }
        d["event"] = "dead_letter".into();
        self.journal(d);
    }

    /// Sends a dead letter's item again through the stream: back into the inbox, as it
    /// was (its id, times and tags), with `retry` = n. `Ok(false)`: no such dead letter.
    pub fn retry_dead_to_inbox(&self, n: u64, by: &str) -> io::Result<bool> {
        let gone = || {
            idn_common::err::invalid_input(
                "the item isn't kept any more; ask the machine's program to send it again",
            )
        };
        let done = self.0.store.write(|w| {
            let Some(raw) = w.get(DEAD, &n)? else {
                return Ok(None);
            };
            let mut d: serde_json::Value = serde_json::from_slice(&raw).map_err(err)?;
            let fp = d["fingerprint"].as_str().unwrap_or("").to_owned();
            let payload = d["payload"].as_str().and_then(unb64).ok_or_else(gone)?;
            let op = d["op"].as_u64().ok_or_else(gone)? as u8;
            if !fingerprint_ok(&fp) {
                return Err(gone());
            }
            let m = self
                .machine(&fp)
                .ok_or_else(|| idn_common::err::invalid_input("the machine is gone"))?;
            let mut it = Item::new(op, d["kind"].as_str().unwrap_or("x"), payload);
            let id = d["id"].as_str().unwrap_or("").to_owned();
            if let Some(b) = idn_common::hex::unhex(&id).filter(|b| b.len() == 16) {
                it.id.copy_from_slice(&b);
            }
            it.time_ms = d["time_ms"].as_i64().unwrap_or(0);
            let retries = d["retries"].as_u64().unwrap_or(0) + 1;
            d["retries"] = retries.into();
            w.insert(DEAD, &n, serde_json::to_vec(&d).map_err(err)?.as_slice())?;
            let tags = d["tags"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| tags_text(&m.tags));
            let arrived = d["arrived_ms"].as_i64().unwrap_or_else(wire::now_ms);
            let last = w.last(INBOX)?.map_or(0, |(k, _)| k);
            let seq = w.get(COUNTS, "inbox")?.unwrap_or(0).max(last) + 1;
            w.insert(COUNTS, "inbox", &seq)?;
            let mut rec = fp.as_bytes().to_vec();
            rec.extend_from_slice(&arrived.to_le_bytes());
            rec.extend_from_slice(&store::encode(&it));
            w.insert(INBOX, &seq, rec.as_slice())?;
            w.insert(INBOX_TAGS, &seq, tags.as_str())?;
            w.insert(STREAM_RETRIES, &seq, &(retries.min(u32::MAX as u64) as u32))?;
            Ok(Some((seq, fp, id, retries)))
        })?;
        let Some((seq, fp, id, retries)) = done else {
            return Ok(false);
        };
        self.emit(Event::Stored(seq));
        self.audit(
            by,
            &fp,
            "dead_letter.retry",
            serde_json::json!({ "dead_letter": n, "id": id, "retry": retries }),
        );
        Ok(true)
    }

    /// The Site Manager's events into the journal as they happen (a sidecar's task), from
    /// [`emit`](SiteManager::emit)'s own channel: none is lost however many items arrive.
    pub(super) async fn journal_events(
        self,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
    ) {
        while let Some(e) = rx.recv().await {
            let me = self.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let v = me.event_json(&e);
                me.journal(v)
            })
            .await;
        }
    }

    fn event_json(&self, e: &Event) -> serde_json::Value {
        let (what, fp) = match e {
            Event::Online(fp) => ("online", fp.as_str()),
            Event::Offline(fp) => ("offline", fp.as_str()),
            Event::Enrolled(m, _) => ("joined", m.fingerprint.as_str()),
            Event::Revoked(fp) => ("revoked", fp.as_str()),
            Event::Stored(_) => ("stored", ""),
        };
        let m = self.machine(fp);
        let mut v = serde_json::json!({
            "event": what,
            "fingerprint": fp,
            "machine": m.as_ref().map(|m| m.topic.clone()),
            "name": m.as_ref().map(|m| m.name.clone()),
            "tags": m.as_ref().map(|m| m.tags.clone()),
            "version": m.as_ref().map(|m| m.version.clone()),
        });
        // How it joined: `code`, `approval` or `token` (§SM.4.1).
        if let Event::Enrolled(_, method) = e {
            v["method"] = (*method).into();
        }
        if let Event::Online(_) = e
            && let Some((_, o, _)) = self.0.online.lock_ok().get(fp)
        {
            v["transport"] = o.transport.clone().into();
            v["address"] = o.address.clone().into();
            v["clock_offset_ms"] = o.clock_offset_ms.into();
        }
        // Every link says whether the machine's version works with this Site Manager, so
        // the application can clear a warning a `version` event raised.
        if let Event::Online(_) = e
            && let Some(m) = &m
        {
            v["compat"] = crate::link::server::compat::compat_json(&m.version);
        }
        v
    }
}
