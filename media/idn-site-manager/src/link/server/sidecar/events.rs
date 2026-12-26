//! The event stream's side (sidecar §SC.3): inbox items as the application takes them,
//! acknowledged or refused one by one, and a journal of events (joins, revocations, dead
//! letters, online and offline, recoveries) kept on the volume, so a stream that comes
//! back after either side restarted carries on where it was.

use super::*;
use crate::journal::Way;

impl SiteManager {
    /// This volume's stream id: a stream's event numbers belong to it
    /// ([`Journal::stream_id`](crate::journal::Journal::stream_id)).
    pub fn stream_id(&self) -> io::Result<String> {
        self.0.journal.stream_id()
    }

    /// Adds an event to the site's journal (`event` names it,
    /// [`Journal::add`](crate::journal::Journal::add)): numbered, kept and published on
    /// `idn/site/events` (one schema for both, §SM.6.2).
    pub fn journal(&self, ev: serde_json::Value) {
        self.0.journal.add(ev);
    }

    /// The site's journal itself (the one event log: the LAN API's and the host's
    /// readers too).
    pub fn site_journal(&self) -> &crate::journal::Journal {
        &self.0.journal
    }

    /// The newest journal event's number (0: none yet).
    pub fn journal_last(&self) -> io::Result<u64> {
        Ok(self.0.journal.last())
    }

    /// Journal events after `after`, at most `n`, oldest first.
    pub fn journal_after(&self, after: u64, n: usize) -> io::Result<Vec<serde_json::Value>> {
        self.0.journal.after(after, n)
    }

    /// Changes as journal events are added (the newest number).
    pub fn journal_watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.journal.watch()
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

    /// The last message of a stream that is told to end: `closing`, its `cause` for a program
    /// (`taken_over`: another stream began, so opening one again would end that one;
    /// `stopping`: the Site Manager stops) and the same in words.
    pub fn stream_closing(&self) -> serde_json::Value {
        let (cause, reason) = if self.stopping() {
            ("stopping", "the Site Manager is stopping")
        } else {
            ("taken_over", "another stream took over")
        };
        serde_json::json!({ "msg": "closing", "cause": cause, "reason": reason })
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
    /// arrival times, how many times a dead letter was sent again (`retry`), and the payload:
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
            self.log(&format!("site manager: retries: {e}"));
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
    /// item kept with it), leaves the inbox in the same write (a stop between the two no
    /// longer leaves both), and the journal says so. Returns the
    /// dead letter's number.
    pub fn reject_item(
        &self,
        seq: u64,
        code: Option<&str>,
        reason: &str,
        by: &str,
    ) -> io::Result<u64> {
        let waiting = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("item {seq} isn't waiting (acknowledged already?)"),
            )
        };
        let Some((_, fp, at, it)) = self
            .inbox(seq.saturating_sub(1), 1)?
            .into_iter()
            .next()
            .filter(|(s, ..)| *s == seq)
        else {
            return Err(waiting());
        };
        let body = serde_json::json!({ "code": code, "reason": reason });
        // The item as it is in the inbox: no search for it by id. Still there when the
        // dead letter is written (acknowledged meanwhile: nothing kept).
        let n = self.refuse_with(it.id, Some((fp, at, it)), &body, by, |w| {
            if w.get(INBOX, &seq)?.is_none() {
                return Err(waiting());
            }
            self.inbox_done_in(w, &[seq])
        })?;
        self.forget_retries(&[seq]);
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
        if let Some(name) = d["fingerprint"].as_str().map(|fp| self.name_of(fp)) {
            d["name"] = name.into();
        }
        d["event"] = "dead_letter".into();
        self.journal(d);
    }

    /// The Site Manager's events into the journal as they happen (a sidecar's task), from
    /// [`emit`](SiteManager::emit)'s own channel: none is lost however many items arrive.
    pub(super) async fn journal_events(self, mut rx: tokio::sync::mpsc::UnboundedReceiver<Event>) {
        while let Some(e) = rx.recv().await {
            let me = self.clone();
            let _ = tokio::task::spawn_blocking(move || me.journal_event(&e)).await;
            // (Written: a stop waiting for the queue to drain sees it.)
            self.0
                .life
                .journal_queued
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// One of the Site Manager's events into the journal: a machine's link beginning or
    /// ending only as its first connection or its last
    /// ([`Journal::connected`](crate::journal::Journal::connected)), and never of a machine
    /// gone from the site meanwhile.
    fn journal_event(&self, e: &Event) {
        let v = self.event_json(e);
        let journal = &self.0.journal;
        match e {
            Event::Online(fp) => {
                journal.connected(fp, Way::Link, true, || !self.gone_from_site(fp), || v);
            }
            // (Not while a link of the machine is there: one that came in after this was
            // sent. Its own `Online` was no news, so nothing would say it is back.)
            Event::Offline(fp) if self.0.online.lock_ok().contains_key(fp) => {}
            Event::Offline(fp) => {
                journal.connected(fp, Way::Link, false, || !self.gone_from_site(fp), || v);
            }
            Event::Revoked(fp) => {
                journal.gone(fp);
                journal.put(v);
            }
            Event::Enrolled(..) | Event::Stored(_) => journal.put(v),
        }
    }

    /// The task that tells, once their time is over, the machines connected before this start
    /// that haven't come back ([`Journal::not_back`](crate::journal::Journal::not_back)).
    pub(in crate::link::server) fn keep_telling_who_isnt_back(&self) {
        let me = self.clone();
        self.keep_task(tokio::spawn(async move {
            tokio::time::sleep(me.0.journal.back_in()).await;
            let _ = tokio::task::spawn_blocking(move || {
                let away = me.0.journal.not_back(
                    |fp| !me.gone_from_site(fp),
                    |fp| me.event_json(&Event::Offline(fp.to_owned())),
                );
                for fp in away {
                    me.log(&format!(
                        "site manager: {} hasn't come back since the start: offline",
                        me.name_of(&fp).unwrap_or(fp)
                    ));
                }
            })
            .await;
        }));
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
        // Its name by the machine list's one rule: every event about a machine names it so
        // (a renamed machine's events mixed its names).
        let name = crate::machines::name_on_site(
            &self.0.authority,
            fp,
            m.as_ref().map(|m| m.name.as_str()),
        );
        let topic = m.as_ref().map(|m| m.topic.as_str());
        let mut v = crate::journal::machine_event(what, fp, &name, topic);
        v["tags"] = serde_json::json!(m.as_ref().map(|m| &m.tags));
        v["version"] = serde_json::json!(m.as_ref().map(|m| &m.version));
        // How it joined: `code`, `approval` or `token` (§SM.4.1).
        if let Event::Enrolled(_, method) = e {
            v["method"] = (*method).into();
            v["kind"] = self.device_kind(fp).into();
        }
        if let Event::Online(_) = e
            && let Some((_, o, _)) = self.0.online.lock_ok().get(fp)
        {
            v["transport"] = o.transport.clone().into();
            v["address"] = o.address.clone().into();
            v["clock_offset_ms"] = o.clock_offset_ms.into();
        }
        // Every link says whether the machine's version works with this Site Manager, so
        // the application can clear a warning a `compat_changed` event raised.
        if let Event::Online(_) = e
            && let Some(m) = &m
        {
            v["compat"] = crate::link::server::compat::compat_json(&m.version);
        }
        v
    }
}
