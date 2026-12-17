//! The machines' links, either transport: each served, and what it sends stored (unless
//! a repeat) before it is acknowledged; the inbox read back. A link on the WebSocket is
//! offered QUIC (idn-link.md §L.4.4): the addresses where it can be reached, sent only over the
//! authenticated link and again whenever they change; hole punching from the QUIC socket.

use super::*;

impl SiteManager {
    /// A link, either transport: joining, or an enrolled machine.
    pub async fn link(&self, link: Link) {
        if self.stopping() {
            link.close("the Site Manager is stopping");
            return;
        }
        // Counted for its address while this task runs (`_counted` dropped on every way
        // out); one past the limit is closed (`IDN_LINK_PER_ADDRESS`).
        let _counted = match self.0.per_address.take(&link.remote) {
            Ok(c) => c,
            Err(refused) => {
                self.say_refused(&refused);
                link.close("too many links from this address");
                return;
            }
        };
        self.link_counted(link).await;
    }

    /// A refusal for the per-address limit, logged at most once a minute per address.
    fn say_refused(&self, refused: &per_address::Refused) {
        if refused.log {
            idn_open_protocol::log::log(&format!(
                "site manager: links from {} refused: {} open from there already (IDN_LINK_PER_ADDRESS; said once a minute)",
                refused.from, self.0.cfg.links_per_address
            ));
        }
    }

    /// Whether a WebSocket link from `remote` would be refused for its address's limit
    /// now (logged as a refusal is): the HTTP side answers 429 instead of upgrading.
    pub fn link_refused(&self, remote: &str) -> bool {
        match self.0.per_address.full(remote) {
            Some(refused) => {
                self.say_refused(&refused);
                true
            }
            None => false,
        }
    }

    /// A WebSocket the HTTP side upgraded, from `remote`: counted for its address from
    /// here on, before the TLS inside it, and then served as a link. (Counted only once
    /// the TLS was done, any number of upgraded sockets from one address each sat for
    /// the handshake's whole timeout: a lab round.)
    pub async fn link_ws(&self, ws: axum::extract::ws::WebSocket, remote: String) {
        if self.stopping() {
            return;
        }
        let _counted = match self.0.per_address.take(&remote) {
            Ok(c) => c,
            Err(refused) => {
                self.say_refused(&refused);
                return;
            }
        };
        match idn_link::transport::accept_ws(ws, self.tls(), remote.clone()).await {
            Ok(l) => self.link_counted(l).await,
            Err(e) => idn_open_protocol::log::log(&format!(
                "site manager: WebSocket link from {remote}: {e}"
            )),
        }
    }

    /// [`link`](Self::link), its address counted already.
    async fn link_counted(&self, link: Link) {
        if self.stopping() {
            link.close("the Site Manager is stopping");
            return;
        }
        if link.alpn == idn_link::tls::ALPN_JOIN {
            if let Err(e) = self.join(&link).await {
                idn_open_protocol::log::log(&format!(
                    "site manager: join from {}: {e}",
                    link.remote
                ));
            }
            // The machine hangs up once it has the answer; closing first would throw the
            // answer away unsent.
            let _ = tokio::time::timeout(Duration::from_secs(5), link.closed()).await;
            link.close("done");
            return;
        }
        let anchor = self.0.authority.server_creds().anchor.clone();
        let info = match idn_link::tls::peer(&anchor, link.peer_certs.as_deref()) {
            Ok(Some(i)) => i,
            Ok(None) => {
                link.close("no certificate");
                return;
            }
            Err(e) => {
                link.close(&e.to_string());
                return;
            }
        };
        self.machine_link(link, info.fingerprint).await;
    }

    pub(super) async fn machine_link(&self, link: Link, fp: String) {
        // Hello first: the settings answered.
        let hello = async {
            let (s, mut r) = link.accept().await?;
            let it = wire::read_item(&mut r).await?;
            Ok::<_, io::Error>((s, it))
        };
        let (mut s, it) = match tokio::time::timeout(Duration::from_secs(10), hello).await {
            Ok(Ok(x)) => x,
            _ => {
                link.close("no hello");
                return;
            }
        };
        let h: serde_json::Value = serde_json::from_slice(&it.payload).unwrap_or_default();
        if it.op != wire::OP_HELLO {
            let _ = wire::write_answer(&mut s, wire::ST_REFUSED, b"no hello").await;
            link.close("no hello");
            return;
        }
        // Admitted, and its record read or made at this first link (a commit and its
        // audit line), off the runtime's workers.
        let (fp2, h2) = (fp.clone(), h.clone());
        let admitted = sidecar::blocking(self, move |sm| {
            Ok(match sm.admit_machine(&fp2) {
                Err(why) => Err(Some(why)),
                Ok(()) => sm
                    .machine(&fp2)
                    .or_else(|| sm.record_at_link(&fp2, &h2))
                    .ok_or(None),
            })
        })
        .await
        .unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("site manager: a link's admission: {e}"));
            Err(Some("the Site Manager is stopping; try again"))
        });
        let mut m = match admitted {
            Ok(m) => m,
            Err(Some(why)) => {
                let _ = wire::write_answer(&mut s, wire::ST_REFUSED, why.as_bytes()).await;
                link.close("not admitted");
                return;
            }
            Err(None) => {
                let _ = wire::write_answer(&mut s, wire::ST_REFUSED, b"unknown machine").await;
                link.close("unknown");
                return;
            }
        };
        let cfg = self.config_for(&m);
        if wire::write_answer(
            &mut s,
            wire::ST_OK,
            &serde_json::to_vec(&cfg).unwrap_or_default(),
        )
        .await
        .is_err()
        {
            return;
        }
        // The version it had, to tell whether its compatibility changed (sidecar §SC.3.5).
        let was_version = m.version.clone();
        let version = h
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let carrier = super::updates::carrier_of(&h);
        let seen = wire::now_ms();
        // The machine's own name (its Node's set name, else the computer's) is its name
        // everywhere, as on the LAN; a token's name stays the enrolment's label
        // (`enrolled_as`). Its topic stays as made.
        let own_name = super::enrol::hello_name(&h);
        // (A commit: off the runtime's workers.)
        let fp2 = fp.clone();
        let updated = sidecar::blocking(self, move |sm| {
            sm.update_machine(&fp2, |r| {
                r.version = version;
                r.carrier = carrier;
                r.last_seen_ms = seen;
                if let Some(n) = &own_name {
                    r.name = n.clone();
                }
            })
        })
        .await;
        match updated {
            Ok(Some(fresh)) => m = fresh,
            Ok(None) => {
                link.close("unknown");
                return;
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!("site manager: {}'s record: {e}", m.name))
            }
        }
        if m.revoked {
            link.close("revoked");
            return;
        }
        // A version this Site Manager doesn't work with is shown (API, journal, log), not
        // refused: the machine's update comes over this same link. (A sidecar's journal
        // commit: off the runtime's workers.)
        let (m2, was) = (m.clone(), was_version.clone());
        let _ = sidecar::blocking(self, move |sm| {
            sm.version_linked(&m2, &was);
            Ok(())
        })
        .await;
        let clock_offset_ms = h
            .get("time_ms")
            .and_then(|t| t.as_i64())
            .map_or(0, |t| wire::now_ms() - t);
        if clock_offset_ms.abs() > 2000 {
            idn_open_protocol::log::log(&format!(
                "site manager: {}'s clock is {:.1} s {} the Site Manager's",
                m.name,
                clock_offset_ms.abs() as f64 / 1000.0,
                if clock_offset_ms > 0 {
                    "behind"
                } else {
                    "ahead of"
                }
            ));
        }
        let said = |k: &str| {
            h.get(k)
                .and_then(|v| v.as_str())
                .map(|v| v.chars().take(300).collect::<String>())
        };
        let on_ws = link.transport == "websocket";
        let online = Online {
            transport: link.transport.to_owned(),
            address: link.remote.clone(),
            since_ms: wire::now_ms(),
            clock_offset_ms,
            quic_via: said("quic_via")
                .filter(|v| !on_ws && ["direct", "punched"].contains(&v.as_str())),
            quic_error: said("quic_error").filter(|_| on_ws),
            rtt_ms: None,
            bandwidth: Default::default(),
        };
        // A machine connected twice (a reconnect racing the old link): the newer wins.
        static LINKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let me_id = LINKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let replaced = {
            let mut on = self.0.online.lock_ok();
            // Checked again under the lock: a revoke (or the stop) between the admission
            // above and here would otherwise leave a revoked machine linked, its link
            // missed by the revoke's own closing.
            if let Err(why) = self.still_admitted(&fp) {
                drop(on);
                link.close(why);
                return;
            }
            on.insert(fp.clone(), (link.clone(), online, me_id))
        };
        // Counted until this task ends: a stop waits for its `Offline` to be journalled.
        let _running = super::LinkRunning::new(&self.0.life.links_running);
        if let Some((old, _, _)) = replaced {
            old.close("replaced by a newer link");
        }
        self.emit(Event::Online(fp.clone()));
        tokio::spawn(self.clone().deliver_down(fp.clone(), link.clone()));
        // Its files offered and not yet fetched, fetched while it is online (idn-link.md §L.9.2).
        tokio::spawn(self.clone().follow_files(fp.clone(), link.clone()));
        if on_ws {
            tokio::spawn(self.clone().offer_quic(link.clone()));
        }
        // Its round trip, traffic and loss sampled while it lasts (idn-link.md §L.4.9).
        tokio::spawn(self.clone().measure_link(fp.clone(), link.clone(), me_id));
        // On the WebSocket, a link that has said nothing for longer than the machine's
        // pings allow is dead (a machine cut off: TCP would hold it for many minutes).
        // QUIC finds that itself (its idle timeout, `IDN_LINK_IDLE_S`).
        let silent = on_ws.then(|| ws_silence(&self.link_timings()));
        // Streams being read at once on this link: each may buffer a batch.
        let reading = Arc::new(tokio::sync::Semaphore::new(MAX_READING_STREAMS));
        let why = loop {
            let next = async {
                match silent {
                    Some(limit) => tokio::time::timeout(limit, link.accept())
                        .await
                        .unwrap_or_else(|_| {
                            Err(err(format!("nothing heard for {} s", limit.as_secs())))
                        }),
                    None => link.accept().await,
                }
            };
            let (mut s, mut r) = match next.await {
                Ok(x) => x,
                Err(e) => break e.to_string(),
            };
            let me = self.clone();
            let fp = fp.clone();
            let reading = reading.clone();
            tokio::spawn(async move {
                // Held while the stream's items are read (and a batch stored), not while a
                // request waits for its answer or a screen is relayed.
                let Ok(permit) = reading.acquire_owned().await else {
                    return;
                };
                let Ok(Ok(first)) =
                    tokio::time::timeout(Duration::from_secs(60), wire::read_item(&mut r)).await
                else {
                    return;
                };
                // A screen stream (idn-site-manager.md §SM.10.3): its first item names the session; the rest
                // of the stream is pictures, relayed to the browsers watching.
                if first.op == wire::OP_SCREEN {
                    drop(permit);
                    let session = String::from_utf8_lossy(&first.payload).into_owned();
                    me.relay_screen(&fp, session, r).await;
                    return;
                }
                // A live stream to a site service (idn-link.md §L.9.3): bytes both ways.
                if first.op == wire::OP_STREAM {
                    drop(permit);
                    me.machine_stream(&fp, first, s, r).await;
                    return;
                }
                // A fetch of a file offered to the machine (idn-link.md §L.9.2).
                if first.op == wire::OP_FETCH {
                    drop(permit);
                    me.serve_file(&fp, s, r, &first).await;
                    return;
                }
                if !storable(first.op) {
                    drop(permit);
                    let (st, p) = me.handle_item(&fp, first).await;
                    let _ = wire::write_answer(&mut s, st, &p).await;
                    return;
                }
                // A batch: the rest of the stream, stored in order, a status for each.
                let mut bytes = item_bytes(&first);
                let mut items = vec![first];
                let rest = tokio::time::timeout(Duration::from_secs(120), async {
                    loop {
                        match wire::read_item(&mut r).await {
                            Ok(it) if storable(it.op) && items.len() < MAX_BATCH_ITEMS => {
                                bytes += item_bytes(&it);
                                if bytes > MAX_BATCH_BYTES {
                                    return Err(BatchEnd::TooLarge);
                                }
                                items.push(it)
                            }
                            // (A batch holds items to store only.)
                            Ok(_) => return Err(BatchEnd::Failed),
                            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                            Err(_) => return Err(BatchEnd::Failed),
                        }
                    }
                })
                .await;
                match rest {
                    Ok(Ok(())) => {}
                    // Answered as a whole with an error: the machine sends it again later.
                    // (The Node's own batches stay far below the cap.)
                    Ok(Err(BatchEnd::TooLarge)) => {
                        drop(items);
                        let _ =
                            wire::write_answer(&mut s, wire::ST_ERROR, b"batch too large").await;
                        return;
                    }
                    _ => return,
                }
                let statuses = me.handle_batch(&fp, items).await;
                drop(permit);
                let _ = wire::write_answer(&mut s, wire::ST_OK, &statuses).await;
            });
        };
        let mine = {
            let mut on = self.0.online.lock_ok();
            let mine = on.get(&fp).is_some_and(|(_, _, id)| *id == me_id);
            if mine {
                on.remove(&fp);
            }
            mine
        };
        if !mine {
            return; // a newer link took over; it is still online
        }
        // (A link that timed out or went silent is closed here too, so its tasks end.)
        link.close("ended");
        idn_open_protocol::log::log(&format!(
            "site manager: {}'s link ended ({}, {}): {why}; offline",
            m.name, link.transport, link.remote
        ));
        let fp2 = fp.clone();
        let _ = sidecar::blocking(self, move |sm| {
            sm.update_machine(&fp2, |m| m.last_seen_ms = wire::now_ms())
        })
        .await;
        self.emit(Event::Offline(fp));
    }

    pub(super) async fn handle_item(&self, fp: &str, it: Item) -> (u8, Vec<u8>) {
        match it.op {
            wire::OP_PING => (wire::ST_OK, Vec::new()),
            // (Messages, values and files come in a batch: `handle_batch`.)
            // An update's pieces (idn-site-manager.md §SM.9): answered here, not by the application.
            wire::OP_REQUEST if it.kind == KIND_UPDATE_PIECE => {
                let me = self.clone();
                let fp = fp.to_owned();
                tokio::task::spawn_blocking(move || me.update_piece(&fp, &it))
                    .await
                    .unwrap_or((wire::ST_ERROR, Vec::new()))
            }
            wire::OP_REQUEST => self.machine_request(fp, it).await,
            wire::OP_LINK => self.link_request(fp, &it).await,
            _ => (wire::ST_UNKNOWN, Vec::new()),
        }
    }

    /// Stored items after `after`, at most `n`: (sequence, machine fingerprint, arrival
    /// ms, item).
    pub fn inbox(&self, after: u64, n: usize) -> io::Result<Vec<(u64, String, i64, Item)>> {
        let mut out = Vec::new();
        self.0.store.read(|r| {
            r.scan(INBOX, after + 1.., false, |k, b| {
                if b.len() < 72 {
                    return Ok(true);
                }
                let fp = String::from_utf8_lossy(&b[..64]).into_owned();
                let at = i64::from_le_bytes(b[64..72].try_into().unwrap());
                if let Some(it) = store::decode(&b[72..]) {
                    out.push((k, fp, at, it));
                }
                Ok(out.len() < n)
            })
        })?;
        Ok(out)
    }

    /// The machine's tags when inbox item `seq` arrived (kept with each item; `None` if
    /// they can't be read: its machine's tags now are used).
    pub fn inbox_tags(&self, seq: u64) -> Option<String> {
        self.0
            .store
            .read(|r| r.get(INBOX_TAGS, &seq))
            .ok()
            .flatten()
    }

    /// Forgets an inbox item the application's side has taken; a message or file is kept
    /// a while longer among the recent ones, so a later refusal still has it (idn-site-manager.md §SM.6.5).
    pub fn inbox_done(&self, seq: u64) -> io::Result<()> {
        self.inbox_done_all(&[seq])
    }

    /// [`inbox_done`](Self::inbox_done) for several, in one commit.
    pub fn inbox_done_all(&self, seqs: &[u64]) -> io::Result<()> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.0.store.write(|w| self.inbox_done_in(w, seqs))
    }

    /// [`inbox_done_all`](Self::inbox_done_all) in the write `w` (a refusal's dead letter
    /// kept in the same one).
    pub(super) fn inbox_done_in(&self, w: &idn_store::Write<'_>, seqs: &[u64]) -> io::Result<()> {
        for seq in seqs {
            let gone = w.remove(INBOX, seq)?;
            w.remove(INBOX_TAGS, seq)?;
            // Its retry count too, however it was taken (`POST /api/inbox/{seq}/done` left
            // it for good, and every stream ack after made a commit more).
            // (Looked at first: a removal would make the table where there is none.)
            if w.get(sidecar::STREAM_RETRIES, seq)?.is_some() {
                w.remove(sidecar::STREAM_RETRIES, seq)?;
            }
            if let Some(rec) = gone {
                inbox_by_take(w, *seq, &rec)?;
                self.keep_recent(w, &rec)?;
            }
        }
        Ok(())
    }

    /// Stores items from `fp`, in order, each unless its id was seen: its inbox sequence,
    /// or `None` for a repeat. Returns once they are on disk. Batches from machines arriving
    /// while a commit runs are stored together in the next one (group commit): one disk
    /// sync for many machines' batches, each still answered only once it is stored.
    pub(super) fn store_all(&self, fp: &str, items: Vec<Item>) -> io::Result<Vec<Option<u64>>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.0
            .store_waiting
            .lock_ok()
            .push((fp.to_owned(), items, tx));
        let _c = self.0.store_committing.lock_ok();
        if let Ok(r) = rx.try_recv() {
            return r;
        }
        // Stopping: nothing more is committed; every batch waiting is answered with an
        // error (the machine sends it again after it reconnects).
        if self.refuse_store_while_stopping() {
            return rx
                .recv()
                .unwrap_or_else(|_| Err(io::Error::other("the Site Manager is stopping")));
        }
        let batches = std::mem::take(&mut *self.0.store_waiting.lock_ok());
        let trimmed = match self.store_batches(&batches) {
            Ok((results, trimmed)) => {
                for ((_, _, tx), r) in batches.iter().zip(results) {
                    let _ = tx.send(Ok(r));
                }
                trimmed
            }
            Err(e) => {
                for (_, _, tx) in &batches {
                    let _ = tx.send(Err(io::Error::new(e.kind(), e.to_string())));
                }
                Vec::new()
            }
        };
        // The next commit needn't wait for what is told of the inbox's limit.
        drop(_c);
        for (fp, dead) in &trimmed {
            self.inbox_trimmed(fp, dead);
        }
        rx.recv()
            .unwrap_or_else(|_| Err(io::Error::other("the store's commit went away")))
    }

    /// Machines' batches stored in one transaction; a machine then over the inbox's
    /// limit has its oldest items made dead letters in the same one
    /// ([`inbox_trim_in`](Self::inbox_trim_in)): those dead letters' numbers by machine
    /// come back beside the sequences, to be told once the commit is done.
    #[allow(clippy::type_complexity)]
    fn store_batches(
        &self,
        batches: &[(
            String,
            Vec<Item>,
            std::sync::mpsc::SyncSender<io::Result<Vec<Option<u64>>>>,
        )],
    ) -> io::Result<(Vec<Vec<Option<u64>>>, Vec<(String, Vec<u64>)>)> {
        let (out, trimmed) = self.0.store.write(|w| {
            let mut out = Vec::with_capacity(batches.len());
            // The dead letters made of machines' oldest items (the inbox full for them).
            let mut trimmed: Vec<(String, Vec<u64>)> = Vec::new();
            // Never reused once the inbox has emptied: delivery keeps its place by it.
            let last = w.last(INBOX)?.map_or(0, |(k, _)| k);
            let mut seq = w.get(COUNTS, "inbox")?.unwrap_or(0).max(last);
            for (fp, items, _) in batches {
                // The machine's tags now, kept with each item (idn-site-manager.md §SM.6.2).
                let tags = self
                    .machine(fp)
                    .map(|m| tags_text(&m.tags))
                    .unwrap_or_default();
                let mut r = Vec::with_capacity(items.len());
                for it in items {
                    let mut key = fp.as_bytes().to_vec();
                    key.extend_from_slice(&it.id);
                    if w.get(SEEN, key.as_slice())?.is_some() {
                        r.push(None);
                        continue;
                    }
                    w.insert(SEEN, key.as_slice(), &wire::now_ms())?;
                    seq += 1;
                    let mut b = fp.as_bytes().to_vec();
                    b.extend_from_slice(&wire::now_ms().to_le_bytes());
                    b.extend_from_slice(&store::encode(it));
                    w.insert(INBOX, &seq, b.as_slice())?;
                    w.insert(INBOX_TAGS, &seq, tags.as_str())?;
                    inbox_by_put(w, seq, &b)?;
                    r.push(Some(seq));
                }
                let dead = self.inbox_trim_in(w, fp)?;
                if !dead.is_empty() {
                    trimmed.push((fp.clone(), dead));
                }
                out.push(r);
            }
            w.insert(COUNTS, "inbox", &seq)?;
            Ok((out, trimmed))
        })?;
        for s in out.iter().flatten().flatten() {
            let _ = self.0.events.send(Event::Stored(*s));
        }
        Ok((out, trimmed))
    }

    /// A batch of items to store (messages, values, files) from `fp`: a status for each,
    /// the valid ones stored in one transaction (idn-link.md §L.6: each answered only once stored).
    pub(super) async fn handle_batch(&self, fp: &str, items: Vec<Item>) -> Vec<u8> {
        let mut statuses = vec![wire::ST_OK; items.len()];
        // What is needed once stored, taken before the items move to the store: a values
        // item's payload (its carrier) and an audit message's. Files and messages, the
        // large ones, aren't copied.
        let mut after: Vec<Stored> = Vec::with_capacity(items.len());
        let mut keep = Vec::with_capacity(items.len());
        for (i, it) in items.into_iter().enumerate() {
            if !wire::valid_kind(&it.kind) {
                statuses[i] = wire::ST_REFUSED;
                continue;
            }
            // A large file offered (idn-link.md §L.9.2): kept and fetched; its event is
            // stored once the file is here whole.
            if it.op == wire::OP_FILE && it.kind == idn_link::files::KIND {
                statuses[i] = self.file_offered(fp, &it).await;
                continue;
            }
            let values = it.op == wire::OP_VALUES;
            let audit = it.kind.strip_prefix("audit.").map(str::to_owned);
            let payload = (values || audit.is_some()).then(|| it.payload.clone());
            after.push(Stored {
                i,
                values,
                audit,
                payload,
            });
            keep.push(it);
        }
        let me = self.clone();
        let fp2 = fp.to_owned();
        let stored = tokio::task::spawn_blocking(move || me.store_all(&fp2, keep))
            .await
            .unwrap_or_else(|e| Err(idn_common::err::other(e)));
        match stored {
            Ok(seqs) => {
                // The machine's carrier, when its values say it changed (`node/carrier`,
                // idn-site-manager.md §SM.9): the record then offers it that application's
                // releases. Its name likewise (`node/name`). (A commit when it changed,
                // and the record read: off the runtime's workers.)
                let values: Vec<Vec<u8>> = after
                    .iter()
                    .filter(|a| a.values)
                    .map(|a| a.payload.clone().unwrap_or_default())
                    .collect();
                let fp2 = fp.to_owned();
                let machine = sidecar::blocking(self, move |sm| {
                    for v in &values {
                        // (Read only when they name a Node's value: most items are a
                        // machine's own values, read for nothing twice before.)
                        if !mentions_node_value(v) {
                            continue;
                        }
                        let Ok(vals) = serde_json::from_slice::<Vec<idn_link::Value>>(v) else {
                            continue;
                        };
                        sm.note_carrier(&fp2, &vals);
                        sm.note_name(&fp2, &vals);
                    }
                    Ok(sm.machine(&fp2).map(|m| m.topic).unwrap_or_default())
                })
                .await
                .unwrap_or_default();
                for (a, seq) in after.iter().zip(seqs) {
                    if seq.is_none() {
                        statuses[a.i] = wire::ST_DUPLICATE;
                        continue;
                    }
                    // A machine's audit messages (a write, an action, a session) go to the
                    // 2-year audit as well as to the inbox (idn-site-manager.md §SM.10.6): once, when stored (a
                    // batch sent again after a lost acknowledgement isn't a second write).
                    if let Some(rest) = &a.audit {
                        let detail: serde_json::Value =
                            serde_json::from_slice(a.payload.as_deref().unwrap_or_default())
                                .unwrap_or_default();
                        let user = detail
                            .get("user")
                            .and_then(|u| u.as_str())
                            .unwrap_or("machine")
                            .to_owned();
                        self.audit(&user, &machine, rest, detail);
                    }
                }
            }
            Err(_) => {
                for a in &after {
                    statuses[a.i] = wire::ST_ERROR;
                }
            }
        }
        statuses
    }

    pub(super) fn prune_seen(&self) -> io::Result<()> {
        let cutoff = wire::now_ms() - SEEN_FOR_MS;
        self.0
            .store
            .write(|w| w.retain(SEEN, |_, t| *t >= cutoff))
            .map(drop)
    }

    /// Sends a request to a connected machine's program and waits for its answer
    /// (status, payload).
    pub async fn command(
        &self,
        fp: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let it = Item::new(wire::OP_REQUEST, kind, payload);
        self.command_item(fp, &it, timeout).await
    }

    /// Sends a command item (its id fixed, so the machine can tell it again) to a
    /// connected machine and waits for the answer.
    pub async fn command_item(
        &self,
        fp: &str,
        it: &Item,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let link = self
            .0
            .online
            .lock_ok()
            .get(fp)
            .map(|(l, _, _)| l.clone())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "the machine isn't connected")
            })?;
        tokio::time::timeout(timeout, async {
            let (mut s, mut r) = link.open().await?;
            wire::write_item(&mut s, it).await?;
            wire::read_answer(&mut r).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))?
    }
}

/// The link's side of the machines for the site's commands (`crate::machine_ops`): a
/// Site Manager that may have stopped, and the runtime its requests run on.
struct LinkCommands {
    sm: WeakSiteManager,
    rt: tokio::runtime::Handle,
}

impl crate::machine_ops::LinkSide for LinkCommands {
    fn online(&self, fp: &str) -> bool {
        self.sm
            .upgrade()
            .is_some_and(|sm| sm.0.online.lock_ok().contains_key(fp))
    }

    fn request(
        &self,
        fp: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let sm = self
            .sm
            .upgrade()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the link isn't running"))?;
        // (From a thread outside the runtime: the LAN API's, or a blocking task.)
        self.rt.block_on(sm.command(fp, kind, payload, timeout))
    }

    fn link_test(
        &self,
        fp: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, crate::site_api::ApiError> {
        let sm = self.sm.upgrade().ok_or_else(|| {
            crate::site_api::ApiError::Unavailable("the link isn't running".into())
        })?;
        sm.link_test(fp, body).map_err(Into::into)
    }

    fn link_need(
        &self,
        change: &serde_json::Value,
    ) -> Result<serde_json::Value, crate::site_api::ApiError> {
        let sm = self.sm.upgrade().ok_or_else(|| {
            crate::site_api::ApiError::Unavailable("the link isn't running".into())
        })?;
        let change: super::LinkNeedChange = serde_json::from_value(change.clone())
            .map_err(|e| crate::site_api::ApiError::BadRequest(e.to_string()))?;
        let need = sm.set_link_need(&change)?;
        Ok(serde_json::to_value(need).unwrap_or_default())
    }
}

/// Settings for a Node with no trust connection go over the link
/// (`idn_authority::Authority::set_node`): the `idn_node_set` as a request item, its
/// answer read back.
impl idn_authority::NodeLink for LinkCommands {
    fn node_set(
        &self,
        fp: &str,
        msg: &idn_open_protocol::xml::Element,
        timeout: Duration,
    ) -> io::Result<idn_open_protocol::xml::Element> {
        self.xml_request(
            fp,
            idn_open_protocol::node::command::LINK_NODE_SET,
            msg.to_xml().into_bytes(),
            timeout,
        )
    }

    fn node_report(
        &self,
        fp: &str,
        timeout: Duration,
    ) -> io::Result<idn_open_protocol::xml::Element> {
        self.xml_request(
            fp,
            idn_open_protocol::node::command::LINK_NODE_REPORT,
            Vec::new(),
            timeout,
        )
    }
}

impl LinkCommands {
    /// Request `kind` with `payload` to machine `fp` over the link, its answer read as an
    /// element. (Waited for on this thread, run on the link's runtime: a caller inside
    /// another runtime blocks rather than panics.)
    fn xml_request(
        &self,
        fp: &str,
        kind: &'static str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<idn_open_protocol::xml::Element> {
        let sm = self
            .sm
            .upgrade()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the link isn't running"))?;
        let (tx, rx) = std::sync::mpsc::channel();
        let fp = fp.to_owned();
        self.rt.spawn(async move {
            let _ = tx.send(sm.command(&fp, kind, payload, timeout).await);
        });
        let (st, body) = rx
            .recv_timeout(timeout + Duration::from_secs(1))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))??;
        let text = String::from_utf8_lossy(&body);
        if st == wire::ST_UNKNOWN {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the machine's IDN Node doesn't take this over the link (an older build)",
            ));
        }
        if st != wire::ST_OK {
            return Err(io::Error::other(if text.is_empty() {
                "the machine refused".to_owned()
            } else {
                text.into_owned()
            }));
        }
        idn_open_protocol::xml::parse(&text)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the machine's answer"))
    }
}

impl SiteManager {
    /// The link's way to the Nodes for settings (`idn_authority::NodeLink`), held weakly.
    pub(crate) fn node_link(&self) -> Arc<dyn idn_authority::NodeLink> {
        Arc::new(LinkCommands {
            sm: self.downgrade(),
            rt: self.0.rt.clone(),
        })
    }

    /// The link's side of the machines for the site's commands (`crate::machine_ops`):
    /// who it reaches now, and a request to one, waited for on a thread outside the
    /// link's runtime.
    pub(crate) fn link_side(&self) -> Arc<dyn crate::machine_ops::LinkSide> {
        Arc::new(LinkCommands {
            sm: self.downgrade(),
            rt: self.0.rt.clone(),
        })
    }

    /// The ways to the site's machines for a command (`crate::machine_ops`): the site
    /// authority's trust connections and this link.
    pub(crate) fn ways(&self) -> crate::machine_ops::Ways<'_> {
        crate::machine_ops::Ways {
            authority: &self.0.authority,
            link: Some(self.link_side()),
        }
    }
}

// ---- moving WebSocket links to QUIC (idn-link.md §L.4.4)

impl SiteManager {
    /// How machines on the WebSocket can reach QUIC now.
    pub fn reach(&self) -> Reach {
        let mut r = self.0.reach.lock_ok().clone();
        r.services = self.services_reach(&r);
        let g = self.0.gateway.lock_ok().clone();
        r.site_media = SiteMediaReach {
            on: self.site_media().on,
            running: g.running(),
            error: g.error,
        };
        r
    }

    /// The link's timings sent to machines.
    pub fn link_timings(&self) -> LinkTimings {
        self.0.cfg.link.clamped()
    }

    /// Sets the forwarded QUIC `host:port` (`None`: none), kept on the volume; machines on
    /// the WebSocket are offered it at once.
    pub fn set_quic_public(&self, public: Option<&str>) -> io::Result<()> {
        let public = quic_public_checked(public)?;
        self.update_settings(|s| s.quic_public = Some(public.clone().unwrap_or_default()))?;
        self.quic_public_now(public);
        Ok(())
    }

    /// The forwarded QUIC address taken up (already kept): machines on the WebSocket are
    /// offered it at once.
    pub(super) fn quic_public_now(&self, public: Option<String>) {
        self.0.reach.lock_ok().public = public;
        self.0.offers.send_modify(|n| *n += 1);
    }

    /// Sets the STUN servers (none: no hole punching), kept on the volume; asked at once.
    pub fn set_stun_servers(&self, servers: &[String]) -> io::Result<()> {
        let list = stun_checked(servers)?;
        self.update_settings(|s| s.stun = Some(list.clone()))?;
        self.stun_servers_now(list);
        Ok(())
    }

    /// The STUN servers taken up (already kept): asked at once.
    pub(super) fn stun_servers_now(&self, list: Vec<String>) {
        {
            let mut r = self.0.reach.lock_ok();
            r.stun = list;
            if r.stun.is_empty() {
                r.learned = None;
                r.learned_v4 = None;
                r.stun_error = None;
            }
        }
        self.0.stun_now.notify_one();
        self.0.offers.send_modify(|n| *n += 1);
    }

    /// One change to the link's settings, kept in the site's store: its copy taken,
    /// changed by `change` and written whole in one transaction, one change at a time; the
    /// copy the Site Manager reads ([`Self::saved_settings`]) replaced only once the store
    /// has it. Returns them as written. Each setter read, changed and wrote by itself: two
    /// changes at once (two administrators, or one and a background save) lost one of them.
    /// A commit: never on the runtime's worker threads.
    pub(super) fn update_settings(
        &self,
        change: impl FnOnce(&mut SavedSettings),
    ) -> io::Result<SavedSettings> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock_ok();
        let mut s = self.saved_settings();
        change(&mut s);
        crate::site_state::save(&self.0.store, SETTINGS_ROW, &s)?;
        *self.0.link_settings.lock_ok() = s.clone();
        Ok(s)
    }

    /// The link's settings as kept now (the Site Manager's copy of the store's row).
    pub(super) fn saved_settings(&self) -> SavedSettings {
        self.0.link_settings.lock_ok().clone()
    }

    /// What a machine on the WebSocket is offered now.
    pub fn quic_offer(&self) -> idn_link::punch::Offer {
        let r = self.0.reach.lock_ok().clone();
        if !r.quic {
            return idn_link::punch::Offer {
                timings: self.link_timings(),
                ..Default::default()
            };
        }
        // The administrator's address first, then the one the router mapped (idn-link.md §L.4.4).
        let mut quic: Vec<String> = r.public.into_iter().collect();
        if let Some(m) = r.mapped
            && !quic.contains(&m)
        {
            quic.push(m);
        }
        idn_link::punch::Offer {
            quic,
            // IPv4 first: most machines have it, and one without IPv6 would spend its
            // STUN timeouts on the IPv6 address before getting to the one that works.
            punch: r
                .learned_v4
                .into_iter()
                .chain(r.learned)
                .map(|a| a.to_string())
                .collect(),
            stun: r.stun,
            timings: self.link_timings(),
        }
    }

    /// The QUIC socket's public address of one family as a STUN server sees it (IPv6 or
    /// IPv4; IPv4 from an IPv6 socket goes v4-mapped): the servers in turn until one
    /// answers, each waited for `each`, their names looked up within `lookup`. Only asked,
    /// not kept.
    async fn ask_stun(
        &self,
        q: &idn_link::transport::QuicServer,
        v6: bool,
        each: Duration,
        lookup: Duration,
    ) -> io::Result<SocketAddr> {
        let servers = self.0.reach.lock_ok().stun.clone();
        if servers.is_empty() {
            return Err(err("no STUN server is set"));
        }
        let mut last = err(format!(
            "no {} STUN server could be found",
            if v6 { "IPv6" } else { "IPv4" }
        ));
        for at in idn_nat::stun::resolve_within(&servers, v6, 2, lookup).await {
            match q.public_addr(at, each).await {
                Ok(a) => return Ok(a),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Keeps a public address learned (`v4_on_v6`: an IPv6 socket's IPv4 one); says so
    /// when it is new. Machines aren't offered it from here (see `learn_public`).
    fn keep_learned(&self, v4_on_v6: bool, a: SocketAddr) {
        let changed = {
            let mut guard = self.0.reach.lock_ok();
            let r = &mut *guard;
            let now = wire::now_ms();
            let (at, ms) = if v4_on_v6 {
                (&mut r.learned_v4, &mut r.learned_v4_ms)
            } else {
                (&mut r.learned, &mut r.learned_ms)
            };
            let changed = *at != Some(a);
            *at = Some(a);
            *ms = now;
            changed
        };
        if changed {
            idn_open_protocol::log::log(&format!("site manager: QUIC seen from outside at {a}"));
        }
    }

    /// Asks STUN for the QUIC socket's public addresses and keeps them: its own family's
    /// and, on an IPv6 socket bound to `[::]`, its IPv4 one too (such a socket takes IPv4
    /// as v4-mapped unless it is v6-only, so machines with IPv4 only can punch to it; on a
    /// v6-only one, Windows' default, the request can't leave and nothing is learned).
    /// Ok if either was learned; the error (kept for the settings page) if neither.
    pub(super) async fn refresh_public(&self) -> io::Result<()> {
        /// Each STUN server's answer waited for, and the names' lookup, in the background.
        const EACH: Duration = Duration::from_secs(3);
        const LOOKUP: Duration = Duration::from_secs(10);
        let q = self.0.quic.lock_ok().clone();
        let Some(q) = q else {
            return Err(err("QUIC is off on this Site Manager"));
        };
        let local = q.local_addr()?;
        let dual = local.is_ipv6() && local.ip().is_unspecified();
        let (own, v4) = tokio::join!(self.ask_stun(&q, local.is_ipv6(), EACH, LOOKUP), async {
            if dual {
                Some(self.ask_stun(&q, false, EACH, LOOKUP).await)
            } else {
                None
            }
        });
        if let Ok(a) = &own {
            self.keep_learned(false, *a);
        }
        if let Some(Ok(a)) = &v4 {
            self.keep_learned(true, *a);
        }
        let result = match (own, v4) {
            (Ok(_), _) | (_, Some(Ok(_))) => Ok(()),
            (Err(e), _) => Err(e),
        };
        self.0.reach.lock_ok().stun_error = result.as_ref().err().map(|e| e.to_string());
        result
    }

    /// Keeps the QUIC socket's public addresses current: at the start, every
    /// `stun_every_s` and when asked. An address last learned is kept through a failed
    /// query. The offer goes out again when the addresses it carries changed since it last
    /// did, here only (a punch's own asking keeps what it learns without sending every
    /// machine a new offer each time).
    pub(super) async fn learn_public(self) {
        let mut said = None;
        let mut offered: Vec<String> = Vec::new();
        loop {
            let on = !self.0.reach.lock_ok().stun.is_empty();
            if on && let Err(e) = self.refresh_public().await {
                let e = e.to_string();
                if said.as_ref() != Some(&e) {
                    idn_open_protocol::log::log(&format!("site manager: hole punching: {e}"));
                    said = Some(e);
                }
            } else {
                said = None;
            }
            let now = self.quic_offer().punch;
            if now != offered {
                offered = now;
                self.0.offers.send_modify(|n| *n += 1);
            }
            let every = Duration::from_secs(self.link_timings().stun_every_s);
            let _ = tokio::time::timeout(every, self.0.stun_now.notified()).await;
        }
    }

    /// Sends a WebSocket link the offer, and again whenever it changes, while it lasts.
    /// One that didn't get through (a stalled stream, a slow machine) is said and sent
    /// again at the next change, or after `retry_s` if nothing changes first.
    pub(super) async fn offer_quic(self, link: Link) {
        let mut changes = self.0.offers.subscribe();
        let mut said: Option<String> = None;
        loop {
            let _ = changes.borrow_and_update();
            let offer = self.quic_offer();
            let again = Duration::from_secs(offer.timings.clamped().retry_s);
            let it = Item::new(
                wire::OP_LINK,
                idn_link::punch::OFFER,
                serde_json::to_vec(&offer).unwrap_or_default(),
            );
            let sent = tokio::time::timeout(Duration::from_secs(10), async {
                let (mut s, mut r) = link.open().await?;
                wire::write_item(&mut s, &it).await?;
                tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
                wire::read_answer(&mut r).await
            })
            .await;
            let failed = match sent {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("no answer in 10 s".to_owned()),
            };
            if let Some(why) = &failed
                && said.as_ref() != Some(why)
            {
                idn_open_protocol::log::log(&format!(
                    "site manager: the QUIC offer to {} didn't get through: {why}",
                    link.remote
                ));
            }
            said = failed.clone();
            tokio::select! {
                r = changes.changed() => {
                    if r.is_err() {
                        return;
                    }
                }
                _ = link.closed() => return,
                _ = tokio::time::sleep(again), if failed.is_some() => {}
            }
        }
    }

    /// The QUIC socket's public address to answer a punch towards `to` with, of `to`'s
    /// family: the one learned in the last `PUNCH_FRESH`, else STUN asked again briefly
    /// (`PUNCH_STUN_EACH` per server, `PUNCH_STUN_WITHIN` in all, so the answer is well
    /// inside the machine's `PUNCH_WAIT`), else the one learned before. A router may have
    /// moved the mapping since the offer, so an old one is checked first.
    async fn public_for_punch(
        &self,
        q: &idn_link::transport::QuicServer,
        local: SocketAddr,
        to: SocketAddr,
    ) -> io::Result<SocketAddr> {
        use idn_link::punch::{PUNCH_FRESH, PUNCH_STUN_EACH, PUNCH_STUN_WITHIN};
        let v4_on_v6 = local.is_ipv6() && to.ip().to_canonical().is_ipv4();
        let (had, at) = {
            let r = self.0.reach.lock_ok();
            if v4_on_v6 {
                (r.learned_v4, r.learned_v4_ms)
            } else {
                (r.learned, r.learned_ms)
            }
        };
        let fresh = i64::try_from(PUNCH_FRESH.as_millis()).unwrap_or(i64::MAX);
        if let Some(a) = had
            && wire::now_ms().saturating_sub(at) < fresh
        {
            return Ok(a);
        }
        let v6 = local.is_ipv6() && !v4_on_v6;
        let asked = tokio::time::timeout(
            PUNCH_STUN_WITHIN,
            self.ask_stun(q, v6, PUNCH_STUN_EACH, PUNCH_STUN_EACH),
        )
        .await;
        match asked {
            Ok(Ok(a)) => {
                self.keep_learned(v4_on_v6, a);
                Ok(a)
            }
            Ok(Err(e)) => had.ok_or(e),
            Err(_) => had.ok_or_else(|| err("STUN: no answer in time")),
        }
    }

    /// A machine's request about its link: punch towards it, or how its attempt went.
    async fn link_request(&self, fp: &str, it: &Item) -> (u8, Vec<u8>) {
        let body: serde_json::Value = serde_json::from_slice(&it.payload).unwrap_or_default();
        match it.kind.as_str() {
            idn_link::punch::PUNCH => {
                let asked = body.get("addr").and_then(|a| a.as_str()).unwrap_or("");
                let q = self.0.quic.lock_ok().clone();
                let Some(q) = q else {
                    return (
                        wire::ST_REFUSED,
                        b"QUIC is off on this Site Manager".to_vec(),
                    );
                };
                let Ok(local) = q.local_addr() else {
                    return (wire::ST_ERROR, b"the QUIC socket has no address".to_vec());
                };
                let Some(to) = idn_nat::punch::punch_target(asked, local) else {
                    return (
                        wire::ST_REFUSED,
                        b"not an address to punch towards".to_vec(),
                    );
                };
                // Only towards the address the machine's link comes from (its router's
                // mapping, another port of it): any other would let a machine have this
                // Site Manager send to hosts of its choosing, inside its network too.
                // A refusal names both addresses and says the link stays as it is (the
                // machine's status shows it).
                let seen = self
                    .0
                    .online
                    .lock_ok()
                    .get(fp)
                    .and_then(|(l, _, _)| peer_ip(l));
                if let Err(why) = from_link_source(seen, to.ip()) {
                    return (
                        wire::ST_REFUSED,
                        format!("{why}; the link stays on the WebSocket").into_bytes(),
                    );
                }
                {
                    let now = std::time::Instant::now();
                    let mut p = self.0.punched.lock_ok();
                    if p.get(fp)
                        .is_some_and(|t| now.duration_since(*t) < idn_link::punch::PUNCH_MIN_GAP)
                    {
                        return (wire::ST_REFUSED, b"asked too soon".to_vec());
                    }
                    p.retain(|_, t| now.duration_since(*t) < idn_link::punch::PUNCH_MIN_GAP);
                    p.insert(fp.to_owned(), now);
                }
                // The mapping as it is now (a router may have moved it since the offer).
                let public = match self.public_for_punch(&q, local, to).await {
                    Ok(a) => a,
                    Err(e) => return (wire::ST_ERROR, format!("STUN: {e}").into_bytes()),
                };
                q.punch(to, self.link_timings().punch_window());
                let a = serde_json::json!({ "addr": public.to_string() });
                (wire::ST_OK, serde_json::to_vec(&a).unwrap_or_default())
            }
            idn_link::punch::RESULT => {
                let why = body
                    .get("why")
                    .and_then(|w| w.as_str())
                    .map(|w| w.chars().take(300).collect::<String>());
                let ok = body.get("ok").and_then(|o| o.as_bool()).unwrap_or(false);
                if let Some((_, on, _)) = self.0.online.lock_ok().get_mut(fp) {
                    on.quic_error = if ok { None } else { why };
                }
                (wire::ST_OK, Vec::new())
            }
            // A direct link to a source on another machine (idn-link.md §L.4.6).
            idn_link::punch::DIRECT_ASK => self.direct_ask(fp, &body).await,
            // Its STUN servers, for a direct link's address (on QUIC no offer brings them).
            idn_link::punch::DIRECT_STUN => {
                let stun = self.0.reach.lock_ok().stun.clone();
                (
                    wire::ST_OK,
                    serde_json::to_vec(&serde_json::json!({ "stun": stun })).unwrap_or_default(),
                )
            }
            // The machine leaves the site (idn-link.md §L.4.4): as its `idn_leave` on the
            // trust connection, its certificates revoked and the machine free to join
            // again; the authority's `Left` marks its record and closes this link.
            idn_link::machine::client::LEAVE => match self.0.authority.leave(fp) {
                Ok(()) => (wire::ST_OK, Vec::new()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.machine_left(fp);
                    (wire::ST_OK, Vec::new())
                }
                Err(e) => (wire::ST_ERROR, e.to_string().into_bytes()),
            },
            _ => (wire::ST_UNKNOWN, Vec::new()),
        }
    }
}

impl SiteManager {
    /// Machine `fp` asks for a direct path to the source at `to` (`IP:port`) on another
    /// machine of the site, from its public address `addr`: the machine with that address
    /// (by its trust connection's or its link's) is offered the path and answers with its
    /// own public address, which goes back (idn-link.md §L.4.6).
    async fn direct_ask(&self, fp: &str, body: &serde_json::Value) -> (u8, Vec<u8>) {
        use idn_link::punch::{DIRECT_ASKS_PER_MINUTE, DIRECT_OFFER, DIRECT_WAIT};
        let refuse = |why: &str| (wire::ST_REFUSED, why.as_bytes().to_vec());
        let Some(to) = body["to"]
            .as_str()
            .and_then(|t| t.parse::<SocketAddr>().ok())
            .filter(|t| t.port() >= 1024)
        else {
            return refuse("to: a source's IP:port");
        };
        let Some(addr) = body["addr"]
            .as_str()
            .and_then(|a| a.parse::<SocketAddr>().ok())
        else {
            return refuse("addr: this machine's public address");
        };
        // Only towards where this machine's link comes from (as for punching): the other
        // machine sends there, and nowhere a machine chooses.
        let seen = self
            .0
            .online
            .lock_ok()
            .get(fp)
            .and_then(|(l, _, _)| peer_ip(l));
        if let Err(why) = from_link_source(seen, addr.ip()) {
            return refuse(format!("{why}; no direct link").as_str());
        }
        {
            let now = std::time::Instant::now();
            let mut asks = self.0.direct_asks.lock_ok();
            asks.retain(|_, v| {
                v.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
                !v.is_empty()
            });
            let mine = asks.entry(fp.to_owned()).or_default();
            if mine.len() >= DIRECT_ASKS_PER_MINUTE as usize {
                return refuse("too many direct links asked for this minute");
            }
            mine.push(now);
        }
        // Only towards a source the site's Discovery Server has at that address: nothing
        // else of another machine (a loopback-only service, a firewalled port) is reached.
        let Some(ds) = self.0.cfg.discovery else {
            return refuse("this Site Manager has no Discovery Server to check sources against");
        };
        let listed = tokio::task::spawn_blocking(move || {
            idn_open_protocol::discovery::ds::query_sources(ds, Duration::from_secs(1))
                .map(|v| {
                    v.iter().any(|s| {
                        s.socket_addr().is_some_and(|a| {
                            a.ip().to_canonical() == to.ip().to_canonical() && a.port() == to.port()
                        })
                    })
                })
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if !listed {
            return refuse("no source of the site at that address");
        }
        // The machine with that address: on the LAN (its trust connection's), else linked.
        let ip = to.ip().to_canonical();
        let lan = self
            .0
            .authority
            .node_reports()
            .into_iter()
            .find(|r| r.fingerprint != fp && r.address.map(|a| a.to_canonical()) == Some(ip))
            .map(|r| r.fingerprint);
        let other = lan.or_else(|| {
            self.0
                .online
                .lock_ok()
                .iter()
                .find(|(f, (l, _, _))| f.as_str() != fp && peer_ip(l) == Some(ip))
                .map(|(f, _)| f.clone())
        });
        let Some(other) = other else {
            return (
                wire::ST_ERROR,
                b"no machine of the site has that address".to_vec(),
            );
        };
        let offer = serde_json::json!({
            "from": fp,
            "addr": addr.to_string(),
            "port": to.port(),
            "stun": self.0.reach.lock_ok().stun.clone(),
        });
        match self
            .remote_command(
                &other,
                DIRECT_OFFER,
                serde_json::to_vec(&offer).unwrap_or_default(),
                DIRECT_WAIT,
            )
            .await
        {
            Ok(answer) => answer,
            Err(e) => (wire::ST_ERROR, e.to_string().into_bytes()),
        }
    }
}

/// The address link `l` comes from (canonical: an IPv4 address mapped into IPv6 as
/// IPv4), the one rule for it: a QUIC link's remote is `IP:port`,
/// a WebSocket's the client's IP alone (a trusted proxy's forwarded address taken).
fn peer_ip(l: &Link) -> Option<std::net::IpAddr> {
    l.remote
        .parse::<SocketAddr>()
        .map(|a| a.ip())
        .or_else(|_| l.remote.parse::<std::net::IpAddr>())
        .ok()
        .map(|ip| ip.to_canonical())
}

/// Whether a machine may have the Site Manager (or another machine) send towards `asked`,
/// the public address it says STUN saw: only when it is `seen`, the address its link comes
/// from ([`peer_ip`]), so nobody has packets sent to hosts of their choosing. Compared
/// canonically (an IPv4 address mapped into IPv6 is that IPv4 address). Refused: why, both
/// addresses named, for the machine's status. The usual cause is harmless: a machine on
/// the Site Manager's own network (or the same host) whose STUN server sees the site's
/// way out to the internet, where its link comes by a local address.
fn from_link_source(seen: Option<std::net::IpAddr>, asked: std::net::IpAddr) -> Result<(), String> {
    let asked = asked.to_canonical();
    let Some(seen) = seen.map(|s| s.to_canonical()) else {
        return Err(format!(
            "{asked} (this machine as STUN saw it) can't be checked: the address its link \
             comes from isn't known"
        ));
    };
    if seen == asked {
        return Ok(());
    }
    // A private address (or loopback, link-local, an overlay's 100.64.0.0/10; IPv6 unique
    // local fc00::/7 and link-local fe80::/10): the link doesn't cross the internet.
    let local = match seen {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            v6.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    };
    let hint = if local {
        " (the link comes over a local network or a VPN: hole punching is for links across \
         the internet)"
    } else {
        ""
    };
    Err(format!(
        "{asked} (this machine as STUN saw it) isn't the address its link comes from \
         ({seen}), and only that one is punched to{hint}"
    ))
}

/// A forwarded QUIC `host:port` as given (trimmed; empty: none), checked.
pub(super) fn quic_public_checked(public: Option<&str>) -> io::Result<Option<String>> {
    let public = public.map(str::trim).filter(|p| !p.is_empty());
    if let Some(p) = public
        && !idn_nat::punch::valid_public(p)
    {
        return Err(idn_common::err::invalid_input(
            "the QUIC address is a host:port, as forwarded on the router",
        ));
    }
    Ok(public.map(str::to_owned))
}

/// STUN servers as given, checked: each a `host[:port]`.
pub(super) fn stun_checked(servers: &[String]) -> io::Result<Vec<String>> {
    let list = stun_list(&servers.join(","));
    if list
        .iter()
        .any(|s| s.len() > 255 || s.contains(['/', ' ', '@']))
    {
        return Err(idn_common::err::invalid_input(
            "a STUN server is a host[:port]",
        ));
    }
    Ok(list)
}

/// The most items one batch stream holds.
const MAX_BATCH_ITEMS: usize = 1000;
/// The most bytes one batch stream holds, its items' payloads and headers together. Far
/// above the Node's own batches (a few MB, or one item of up to [`wire::MAX_PAYLOAD`]),
/// it bounds what a machine makes the Site Manager buffer per stream.
const MAX_BATCH_BYTES: usize = 64 << 20;
/// The most streams of one link read at once (each may buffer a batch).
const MAX_READING_STREAMS: usize = 4;

/// An item's size as a batch counts it: its payload, type and fixed header.
fn item_bytes(it: &Item) -> usize {
    it.payload.len() + it.kind.len() + 32
}

/// How reading a batch stopped short.
enum BatchEnd {
    /// Past [`MAX_BATCH_BYTES`]: answered, so the machine tries again later.
    TooLarge,
    /// The stream failed or held something else: dropped unanswered.
    Failed,
}

/// A stored item's part kept for after the store: its index in the batch, whether it is
/// values, its audit type, and its payload when one of those needs it.
struct Stored {
    i: usize,
    values: bool,
    audit: Option<String>,
    payload: Option<Vec<u8>>,
}

/// How long a WebSocket link may say nothing before the Site Manager counts it as lost:
/// two of the machine's pings missed, and the 15 s a ping may take. (Until its offer
/// arrives a machine pings at the default interval, so the longer of the two counts.)
fn ws_silence(t: &LinkTimings) -> Duration {
    let ping = t.clamped().ping_s.max(LinkTimings::default().ping_s);
    Duration::from_secs(2 * ping + 15)
}

// ---- port mapping on the router (idn-link.md §L.4.4)

/// The name the QUIC port's mapping goes by in the router's list.
const PORTMAP_DESCRIPTION: &str = "IDN Site Manager QUIC";
/// How long a delete on the router is waited for when port mapping is turned off.
const UNMAP_WITHIN: Duration = Duration::from_secs(2);

impl SiteManager {
    /// Turns port mapping on the router on or off, kept on the volume; the port is mapped
    /// (or the mapping deleted) at once.
    pub fn set_portmap(&self, on: bool) -> io::Result<()> {
        self.update_settings(|s| s.portmap = Some(on))?;
        self.portmap_now(on);
        Ok(())
    }

    /// Port mapping turned on or off (already kept): mapped, or the mapping deleted, at
    /// once.
    pub(super) fn portmap_now(&self, on: bool) {
        self.0.reach.lock_ok().portmap = on;
        self.0.portmap_now.notify_one();
    }

    /// Keeps the QUIC port mapped on the router while port mapping is on: at the start, at
    /// half each lease, and at once when it is turned on; the mapping deleted when it is
    /// turned off. A failure is logged once (until it changes or a mapping works) and
    /// tried again after a growing wait; machines meanwhile use the other ways.
    pub(super) async fn keep_port_mapped(self) {
        let mut said: Option<String> = None;
        let mut again =
            idn_common::backoff::Backoff::new(Duration::from_secs(60), Duration::from_secs(1800))
                .jitter(0.25);
        loop {
            if self.stopping() {
                // A mapping the stop's own delete didn't wait for (one in flight then): not
                // left on the router.
                self.release_port_mapping(UNMAP_WITHIN).await;
                return;
            }
            let on = {
                let r = self.0.reach.lock_ok();
                r.quic && r.portmap
            };
            let wait = if on {
                match self.map_port().await {
                    Ok(renew) => {
                        said = None;
                        again.reset();
                        Some(renew)
                    }
                    Err(e) => {
                        let e = e.to_string();
                        if said.as_ref() != Some(&e) {
                            idn_open_protocol::log::log(&format!(
                                "site manager: port mapping: {e} (machines use the other ways)"
                            ));
                            said = Some(e.clone());
                        }
                        self.0.reach.lock_ok().portmap_error = Some(e);
                        Some(self.mapping_failed(again.next()))
                    }
                }
            } else {
                said = None;
                again.reset();
                self.release_port_mapping(UNMAP_WITHIN).await;
                None
            };
            match wait {
                Some(d) => {
                    let _ = tokio::time::timeout(d, self.0.portmap_now.notified()).await;
                }
                None => self.0.portmap_now.notified().await,
            }
        }
    }

    /// Maps (or renews) the QUIC port and offers the address; when to renew. The router
    /// is asked holding `portmap_busy`, so a delete on a stop waits for it (and deletes
    /// what it made); one that comes once the stop began asks nothing.
    async fn map_port(&self) -> io::Result<Duration> {
        let _busy = self.0.portmap_busy.lock().await;
        if self.stopping() {
            return Err(err("the Site Manager is stopping"));
        }
        let q = self.0.quic.lock_ok().clone();
        let Some(q) = q else {
            return Err(err("QUIC is off on this Site Manager"));
        };
        let local = q.local_addr()?;
        let want = idn_nat::portmap::Want {
            local_ip: idn_nat::portmap::ipv4_to_map(local)?,
            port: local.port(),
            lease: Duration::from_secs(self.link_timings().portmap_lease_s),
            gateway: self.0.cfg.portmap_gateway,
            description: PORTMAP_DESCRIPTION.to_owned(),
        };
        let held = self.0.mapping.lock_ok().clone();
        let m = idn_nat::portmap::map(&want, held.as_ref()).await?;
        let outside = *m.external.ip();
        if !idn_nat::portmap::public_v4(outside) {
            // A forward behind another NAT (the provider's) reaches no one: not kept.
            let _ = tokio::time::timeout(Duration::from_secs(3), idn_nat::portmap::unmap(&m)).await;
            *self.0.mapping.lock_ok() = None;
            self.withdraw_mapped();
            return Err(err(format!(
                "the router's outside address {outside} isn't public (another NAT beyond it, \
                 e.g. the provider's): not offered"
            )));
        }
        let renew = m.renew_in();
        let external = m.external.to_string();
        let via = m.via;
        let until = if m.lease.is_zero() {
            0
        } else {
            wire::now_ms() + i64::try_from(m.lease.as_millis()).unwrap_or(i64::MAX / 2)
        };
        *self.0.mapping.lock_ok() = Some(m);
        let changed = {
            let mut r = self.0.reach.lock_ok();
            let changed = r.mapped.as_deref() != Some(external.as_str());
            r.mapped = Some(external.clone());
            r.mapped_via = Some(via);
            r.mapped_until_ms = until;
            r.portmap_error = None;
            changed
        };
        if changed {
            idn_open_protocol::log::log(&format!(
                "site manager: the router forwards {external} to QUIC ({})",
                via.name()
            ));
            // Only a new address goes out again: a renewal that keeps it doesn't cut short
            // the wait of machines whose last attempt failed (`Offer::key`).
            self.0.offers.send_modify(|n| *n += 1);
        }
        // A stop that came while the router was asked, its own delete not waiting this long:
        // not left mapped.
        if self.stopping() {
            self.release_held(UNMAP_WITHIN).await;
        }
        Ok(renew)
    }

    /// After a failed mapping or renewal: a mapping whose lease has run out is no longer
    /// offered; one still running is tried again before it does. The wait until the next
    /// try (`wait`, shortened to `renew_at` of the lease left: half, before it runs out).
    fn mapping_failed(&self, wait: Duration) -> Duration {
        let until = {
            let r = self.0.reach.lock_ok();
            r.mapped.as_ref().map(|_| r.mapped_until_ms)
        };
        match until {
            Some(0) | None => wait,
            Some(t) => {
                let left = t - wire::now_ms();
                if left <= 0 {
                    *self.0.mapping.lock_ok() = None;
                    self.withdraw_mapped();
                    wait
                } else {
                    let left = Duration::from_millis(u64::try_from(left).unwrap_or(0));
                    wait.min(idn_nat::portmap::renew_at(left))
                }
            }
        }
    }

    /// Deletes the mapping on the router, if one is held, and stops offering it: when
    /// port mapping is turned off, and on a clean stop (the stop gives it a shorter
    /// `within`). A mapping or renewal in flight is waited for first, and what it made
    /// deleted. At most `within` in all: a router that doesn't answer lets the lease run
    /// out instead (and a mapping still in flight then, once the stop began, deletes what
    /// it made itself).
    pub async fn release_port_mapping(&self, within: Duration) {
        let _ = tokio::time::timeout(within, async {
            let _busy = self.0.portmap_busy.lock().await;
            self.release_held(within).await;
        })
        .await;
        self.withdraw_mapped();
    }

    /// [`release_port_mapping`](Self::release_port_mapping)'s delete, `portmap_busy`
    /// held by the caller; the router waited for `within` at most.
    async fn release_held(&self, within: Duration) {
        let held = self.0.mapping.lock_ok().take();
        if let Some(m) = held {
            let gone = tokio::time::timeout(within, idn_nat::portmap::unmap(&m)).await;
            let said = match gone {
                Ok(Ok(())) => format!("{} deleted on the router", m.external),
                Ok(Err(e)) => format!("{} not deleted on the router: {e}", m.external),
                Err(_) => format!(
                    "{} not deleted: the router didn't answer in time",
                    m.external
                ),
            };
            idn_open_protocol::log::log(&format!("site manager: port mapping: {said}"));
        }
        self.withdraw_mapped();
    }

    /// The mapped address no longer offered; the offer sent again if it was.
    fn withdraw_mapped(&self) {
        let had = {
            let mut r = self.0.reach.lock_ok();
            let had = r.mapped.take().is_some();
            r.mapped_via = None;
            r.mapped_until_ms = 0;
            if !r.portmap {
                r.portmap_error = None;
            }
            had
        };
        if had {
            self.0.offers.send_modify(|n| *n += 1);
        }
    }
}

/// Whether a values item's payload names a Node's value (`"node/…`), the only ones the
/// Site Manager reads for itself (its carrier, its name).
fn mentions_node_value(payload: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"node/";
    payload.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A punch (or a direct link) goes only to the address the machine's link comes from,
    /// compared canonically; refused, both addresses are named, and a link over a local
    /// network says so (lab: a machine on the Site Manager's LAN, STUN seeing the site's
    /// way out).
    #[test]
    fn punching_goes_only_where_the_link_comes_from() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        // The same address, either way mapped into IPv6.
        assert_eq!(
            from_link_source(Some(ip("198.51.100.7")), ip("198.51.100.7")),
            Ok(())
        );
        assert_eq!(
            from_link_source(Some(ip("::ffff:198.51.100.7")), ip("198.51.100.7")),
            Ok(())
        );
        assert_eq!(
            from_link_source(Some(ip("198.51.100.7")), ip("::ffff:198.51.100.7")),
            Ok(())
        );
        assert_eq!(
            from_link_source(Some(ip("2001:db8::7")), ip("2001:db8::7")),
            Ok(())
        );
        // Another address: refused, both named.
        let e = from_link_source(Some(ip("198.51.100.7")), ip("203.0.113.9")).unwrap_err();
        assert!(
            e.contains("203.0.113.9") && e.contains("(198.51.100.7)"),
            "{e}"
        );
        assert!(!e.contains("local network"), "{e}");
        // The link over the LAN, STUN seeing the way out: said as such.
        let e = from_link_source(Some(ip("::ffff:192.168.1.20")), ip("::ffff:203.0.113.9"))
            .unwrap_err();
        assert!(
            e.contains("203.0.113.9 ") && e.contains("(192.168.1.20)"),
            "{e}"
        );
        assert!(e.contains("local network"), "{e}");
        for lan in [
            "10.1.2.3",
            "172.18.0.4",
            "127.0.0.1",
            "100.70.1.2",
            "fd00::4",
            "::1",
        ] {
            let e = from_link_source(Some(ip(lan)), ip("203.0.113.9")).unwrap_err();
            assert!(e.contains("local network"), "{lan}: {e}");
        }
        // Another family is another address (the machine's other punch may match).
        assert!(from_link_source(Some(ip("2001:db8::7")), ip("198.51.100.7")).is_err());
        // No address for the link: refused.
        let e = from_link_source(None, ip("198.51.100.7")).unwrap_err();
        assert!(e.contains("isn't known"), "{e}");
    }
}
