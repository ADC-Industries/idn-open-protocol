//! The inbox (items and batches stored, read back) and commands to a machine.

use super::*;
use idn_common::code::{Code, said_as};

impl SiteManager {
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
    pub(in crate::link::server) fn inbox_done_in(
        &self,
        w: &idn_store::Write<'_>,
        seqs: &[u64],
    ) -> io::Result<()> {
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
    pub(in crate::link::server) fn store_all(
        &self,
        fp: &str,
        items: Vec<Item>,
    ) -> io::Result<Vec<Option<u64>>> {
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
            return rx.recv().unwrap_or_else(|_| Err(stopping()));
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
                    let _ = tx.send(Err(said_as(&e, &e)));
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
    pub(super) fn store_batches(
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
    pub(in crate::link::server) async fn handle_batch(
        &self,
        fp: &str,
        items: Vec<Item>,
    ) -> Vec<u8> {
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
                    // An application's endpoint hands the inbox to the application, not
                    // to the broker: the values the machine list shows are kept here.
                    let own = sm.0.cfg.endpoint.is_some();
                    for v in &values {
                        // (Read only when they name a Node's value, or one the list
                        // shows: most items are a machine's own values, read for nothing
                        // twice before.)
                        let node = mentions_node_value(v);
                        if !node && !(own && mentions_listed_value(v)) {
                            continue;
                        }
                        let Ok(vals) = serde_json::from_slice::<Vec<idn_link::Value>>(v) else {
                            continue;
                        };
                        if node {
                            sm.note_carrier(&fp2, &vals);
                            sm.note_name(&fp2, &vals);
                        }
                        if own {
                            sm.keep_listed_values(&fp2, &vals);
                        }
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

    pub(in crate::link::server) fn prune_seen(&self) -> io::Result<()> {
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

/// Nothing more is stored: the Site Manager is ending.
fn stopping() -> io::Error {
    Code::NotRunning.io("the Site Manager is stopping")
}

/// The link's side of the machines for the site's commands (`crate::machine_ops`): a
/// Site Manager that may have stopped, and the runtime its requests run on.
pub(super) struct LinkCommands {
    pub(super) sm: WeakSiteManager,
    pub(super) rt: tokio::runtime::Handle,
}

impl crate::machine_ops::LinkSide for LinkCommands {
    fn online(&self, fp: &str) -> bool {
        self.sm
            .upgrade()
            .is_some_and(|sm| sm.0.online.lock_ok().contains_key(fp))
    }

    fn knows(&self, fp: &str) -> bool {
        // (A record that can't be read now is one all the same.)
        self.sm
            .upgrade()
            .is_some_and(|sm| !matches!(sm.find_machine(fp), Ok(None)))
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
            .ok_or_else(|| crate::machine_ops::no_link().into_io())?;
        // (From a thread outside the runtime: the LAN API's, or a blocking task.)
        self.rt.block_on(sm.command(fp, kind, payload, timeout))
    }

    fn served_library(&self) -> Option<Arc<idn_library::server::LibraryServer>> {
        self.sm.upgrade()?.0.life.served_library.lock_ok().upgrade()
    }

    fn link_test(
        &self,
        fp: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, crate::site_api::ApiError> {
        let sm = self.sm.upgrade().ok_or_else(crate::machine_ops::no_link)?;
        sm.link_test(fp, body).map_err(Into::into)
    }

    fn link_need(
        &self,
        change: &serde_json::Value,
    ) -> Result<serde_json::Value, crate::site_api::ApiError> {
        let sm = self.sm.upgrade().ok_or_else(crate::machine_ops::no_link)?;
        let change: super::LinkNeedChange = serde_json::from_value(change.clone())
            .map_err(|e| crate::site_api::ApiError::BadRequest(e.to_string().into()))?;
        let need = sm.set_link_need(&change)?;
        Ok(serde_json::to_value(need).unwrap_or_default())
    }

    fn waiting(&self) -> io::Result<Vec<super::TokenRecord>> {
        self.sm
            .upgrade()
            .map_or_else(|| Ok(Vec::new()), |sm| sm.waiting())
    }

    fn decide_waiting(&self, id: &str, admit: bool) -> io::Result<bool> {
        let sm = self
            .sm
            .upgrade()
            .ok_or_else(|| crate::machine_ops::no_link().into_io())?;
        if admit {
            sm.admit_waiting(id)
        } else {
            sm.refuse_waiting(id)
        }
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
    pub(super) fn xml_request(
        &self,
        fp: &str,
        kind: &'static str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<idn_open_protocol::xml::Element> {
        let sm = self
            .sm
            .upgrade()
            .ok_or_else(|| crate::machine_ops::no_link().into_io())?;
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
            return Err(io::Error::other(crate::machine_ops::machine_refusal(&body)));
        }
        idn_open_protocol::xml::parse(&text).ok_or_else(|| {
            Code::MachineRefused.io_as(io::ErrorKind::InvalidData, "the machine's answer")
        })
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
