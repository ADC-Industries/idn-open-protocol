//! The link's connections (idn-link.md §L.4, §L.6): the loop that keeps one up, one
//! connection from its hello to its end, the outbox sent in batches, the Site Manager's
//! streams served, and pings.

use super::upgrade::{quic_recheck_wait, quic_retry_max};
use super::*;
use idn_common::code::{Code, Refusal};
use idn_common::sync::RwLockOk as _;

/// Items sent together on one stream, in order.
const BATCH: usize = 64;
const BATCH_BYTES: usize = 4 << 20;
/// How long the Site Manager has to answer a batch, the hello.
const BATCH_WAIT: Duration = Duration::from_secs(120);
const HELLO_WAIT: Duration = Duration::from_secs(10);

impl LinkClient {
    /// Keeps a link to the active site up until the link client stops.
    pub(super) async fn run(self) {
        // 1 s doubling to 30 s while it keeps failing; each wait up to a quarter shorter at
        // random, so the machines a restarted Site Manager dropped don't all come back in
        // the same instant.
        let mut backoff =
            Backoff::new(Duration::from_secs(1), Duration::from_secs(30)).jitter(0.25);
        // A QUIC link a WebSocket link moved to, how it was reached, and for which site
        // (its certificates too: a re-join by token gives a new one).
        let mut next: Option<(Link, &'static str, LinkSite)> = None;
        while !self.0.stop.load(std::sync::atomic::Ordering::Relaxed) {
            let site = self.0.site.now.lock_ok().clone();
            let Some(site) = site else {
                let _ = tokio::time::timeout(Duration::from_secs(5), self.0.kick.notified()).await;
                continue;
            };
            let creds = match self.creds(&site) {
                Ok(c) => c,
                Err(e) => {
                    self.set_error(format!("the site's certificates: {e}"));
                    let _ =
                        tokio::time::timeout(Duration::from_secs(30), self.0.kick.notified()).await;
                    continue;
                }
            };
            // The QUIC link a WebSocket link just moved to, or a new connection.
            let (link, via, quic_busy) = match next.take() {
                Some((l, via, was)) if was.same_link(&site) && !self.stopped() => {
                    (Ok(l), Some(via), false)
                }
                Some((l, _, _)) => {
                    l.close("the site changed");
                    continue;
                }
                None => {
                    let tls =
                        crate::tls::client_config(&creds).unwrap_or_else(|_| unreachable_cfg());
                    // (The site's name, sent over QUIC: it picks the site on a UDP port
                    // several sites share.)
                    let name = site_name(&creds);
                    // Every address in turn can take minutes (a dead one costs 2 s for
                    // QUIC, 10 s for a WebSocket): a site change or a stop cuts it short.
                    let r = tokio::select! {
                        r = connect_any_at(&site.urls, tls, &name) => r,
                        _ = self.0.kick.notified() => continue,
                    };
                    let quic_busy = r.as_ref().is_ok_and(|r| r.quic_busy);
                    let r = r.map(|r| {
                        *self.0.site.url_now.lock_ok() = Some(r.url);
                        r.link
                    });
                    (r, None, quic_busy)
                }
            };
            match link {
                Ok(link) => {
                    let began = std::time::Instant::now();
                    self.0.status.lock_ok().quic_via = via;
                    let (why, moved) = self.session(link, &site, &creds, via, quic_busy).await;
                    // The door closed it as busy before its hello was answered: QUIC
                    // tried again soon, not counted as failing (`crate::busy`).
                    let hello_busy = self
                        .0
                        .upgrade
                        .hello_busy
                        .swap(false, std::sync::atomic::Ordering::Relaxed);
                    if let Some((l, via)) = moved {
                        next = Some((l, via, site.clone()));
                        backoff.reset();
                        continue;
                    }
                    // Ended by a site change (or a stop): not a failure; the next site's
                    // link starts at once.
                    // (Its error, cleared by the change, stays so.)
                    if self.stopped() || !self.still_site(&site) {
                        let mut st = self.0.status.lock_ok();
                        st.connected = false;
                        st.transport = None;
                        st.quic_via = None;
                        drop(st);
                        backoff.reset();
                        continue;
                    }
                    let lasted = began.elapsed();
                    if via.is_some() {
                        // The QUIC link moved to ended: back on the WebSocket, QUIC is
                        // tried again later.
                        let now = std::time::Instant::now();
                        let mut retry = self.0.upgrade.retry.lock_ok();
                        if !(hello_busy && retry.busy(now)) {
                            retry.ended(lasted, now);
                            drop(retry);
                            self.0.status.lock_ok().quic_error = Some(format!(
                                "the QUIC link ended after {} s: {why}",
                                lasted.as_secs()
                            ));
                        }
                    }
                    self.0.status.lock_ok().quic_via = None;
                    // A session that ended at once (the Site Manager couldn't store what
                    // was sent, a store error here) waits before the next, growing: it
                    // was connected again at once, over and over.
                    if lasted < Duration::from_secs(10) {
                        let soon = if hello_busy && via.is_none() {
                            self.busy_wait()
                        } else {
                            None
                        };
                        self.set_error(why);
                        let wait = soon.unwrap_or_else(|| backoff.next());
                        // (Not cut short by new items: each would start it again; a site
                        // change or a stop does.)
                        let _ = tokio::time::timeout(wait, self.0.kick.notified()).await;
                    } else {
                        // One that worked a while and then closed (a tunnel closes idle
                        // WebSockets, and restarts its edges): reopened at once, quietly;
                        // if the Site Manager is gone, the next connection says so.
                        let mut st = self.0.status.lock_ok();
                        st.connected = false;
                        st.transport = None;
                        drop(st);
                        backoff.reset();
                    }
                }
                Err(e) => {
                    // A door with no room (and no WebSocket that answered): soon again.
                    let soon = match crate::busy::classify(&e) {
                        crate::busy::Attempt::Busy => self.busy_wait(),
                        crate::busy::Attempt::Failed => None,
                    };
                    self.set_error(e);
                    let wait = soon.unwrap_or_else(|| backoff.next());
                    let _ = tokio::time::timeout(wait, self.0.kick.notified()).await;
                }
            }
        }
    }

    /// One more busy answer from the site's door: the wait before QUIC is tried again;
    /// `None` once the tries in a row are used up (an ordinary wait then).
    fn busy_wait(&self) -> Option<Duration> {
        self.0.upgrade.busy.lock_ok().busy()
    }

    fn creds(&self, site: &LinkSite) -> io::Result<Arc<DeviceCreds>> {
        crate::tls::creds(
            self.0.sites.key().clone(),
            site.cert.clone(),
            site.ca.clone(),
            Some(&site.crl),
        )
    }

    /// One connection, until it ends; returns why, and the QUIC link it moved to (and
    /// how it was reached) if it did. `via`: how this one was reached, if it is a QUIC
    /// link a WebSocket link moved to. `quic_busy`: QUIC was tried first and its door had
    /// no room (on the WebSocket, QUIC is tried again soon).
    async fn session(
        &self,
        link: Link,
        site: &LinkSite,
        creds: &Arc<DeviceCreds>,
        via: Option<&'static str>,
        quic_busy: bool,
    ) -> (String, Option<(Link, &'static str)>) {
        let on_ws = link.transport == "websocket";
        // Hello: the Site Manager answers with the settings; and, for the
        // machine's status there, how QUIC went (idn-link.md §L.4.4). The machine's own
        // name, which its record takes unless it is only a default (`name_default`).
        let name = self.name_in(&site.slot);
        let hello = serde_json::json!({
            // (Its name now: a rename since the link started is the record's too.)
            "name": name.name,
            "name_default": !name.set,
            "version": self.0.cfg.version,
            // For the Site Manager's clock check (idn-link.md §L.6.3).
            "time_ms": wire::now_ms(),
            "quic_via": via,
            "quic_error": self.0.status.lock_ok().quic_error.clone().filter(|_| on_ws),
            // The application carrying IDN here: the Site Manager offers its releases only
            // (idn-site-manager.md §SM.9; a change while linked follows as `node/carrier`).
            "carrier": self.0.cfg.carrier.as_ref().and_then(|f| f()),
            // The revocation list this machine holds: a Site Manager restored from a backup
            // takes back what its own lacks (idn-site-manager.md §SM.8).
            "crl": Some(creds.anchor.crl.read_ok().der.clone())
                .filter(|der| !der.is_empty())
                .map(b64),
        });
        let it = Item::new(wire::OP_HELLO, "idn.hello", hello.to_string().into_bytes());
        let r = ask(&link, &it, HELLO_WAIT).await;
        // The active site changed while this one connected (a switch, a join, a leave):
        // its settings and its outbox aren't this site's any more.
        if !self.still_site(site) {
            link.close("the active site changed");
            return ("the active site changed".to_owned(), None);
        }
        match r {
            // (Settings that aren't taken don't end the link; the site is looked at again
            // below.)
            Ok((wire::ST_OK, cfg)) => {
                let _ = self.apply_config(&cfg, creds, site, true);
            }
            Ok((_, why)) => {
                link.close("refused");
                let no = Refusal::read(&why, Code::NotAllowed);
                // (Its certificate told the answer comes from the site itself.)
                if no.code == Code::CodeRevoked {
                    let (me, site) = (self.clone(), site.clone());
                    // (Not acted on: the next connection is refused the same way.)
                    let _ = crate::blocking::run("leaving the site that revoked us", move || {
                        me.site_revoked(&site)
                    })
                    .await;
                }
                return (format!("refused: {no}"), None);
            }
            Err(e) => {
                link.close("hello failed");
                if link.transport == "quic"
                    && crate::busy::classify(&e) == crate::busy::Attempt::Busy
                {
                    self.0
                        .upgrade
                        .hello_busy
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                return (format!("hello: {e}"), None);
            }
        }
        // On QUIC: the door had room, the busy answers in a row start over.
        if link.transport == "quic" {
            self.0.upgrade.busy.lock_ok().reset();
        }
        {
            let mut st = self.0.status.lock_ok();
            st.connected = true;
            st.transport = Some(link.transport);
            st.address = Some(link.remote.clone());
            st.last_error = None;
        }
        idn_open_protocol::log::log(&format!(
            "link: connected ({:?}, {})",
            link.transport, link.remote
        ));
        {
            // A stop meanwhile (it sets its flag before it takes the link): this one closed
            // here rather than left up until the process ends.
            let mut slot = self.0.link.lock_ok();
            if self.stopped() {
                drop(slot);
                link.close(STOP_REASON);
                return (STOP_REASON.to_owned(), None);
            }
            // (`refresh_site` closes only a stored link: one stored after it ran is
            // checked here.)
            if !self.still_site(site) {
                drop(slot);
                link.close("the active site changed");
                return ("the active site changed".to_owned(), None);
            }
            *slot = Some(link.clone());
        }
        // Files offered to this machine while it was away are fetched now, not at the
        // worker's next retry.
        self.0.files.wake();
        let quic_url = site.urls.iter().find(|u| u.starts_with("idn://")).cloned();
        // This link's offer is still to come.
        self.0.upgrade.offer.send_replace(None);
        let creds2 = creds.clone();
        let (why, moved) = tokio::select! {
            e = self.drain(&link, site) => (format!("sending: {e}"), None),
            e = self.serve(&link, creds, site) => (format!("receiving: {e}"), None),
            e = ping(&link, &self.0.upgrade.ping_s) => (format!("ping: {e}"), None),
            m = self.upgrade(&link, creds), if on_ws => ("moved to QUIC".to_owned(), Some(m)),
            _ = async {
                // On the WebSocket, QUIC again now and then: when it answers, this link
                // ends and the next one is QUIC. After a door with no room, soon.
                let Some(u) = quic_url.filter(|_| on_ws) else {
                    return std::future::pending().await;
                };
                let max = quic_retry_max();
                let name = site_name(&creds2);
                let mut n = 0u32;
                let mut soon = if quic_busy { self.busy_wait() } else { None };
                loop {
                    let wait = soon.take().unwrap_or_else(|| {
                        n += 1;
                        quic_recheck_wait(n - 1, max)
                    });
                    tokio::time::sleep(wait).await;
                    let Ok(cfg) = crate::tls::client_config(&creds2) else { continue };
                    match tokio::time::timeout(QUIC_FIRST, transport::connect_quic(&u[6..], cfg, &name)).await {
                        Ok(Ok(l)) => {
                            l.close("probe");
                            return;
                        }
                        Ok(Err(e)) if crate::busy::classify(&e) == crate::busy::Attempt::Busy => {
                            soon = self.busy_wait();
                        }
                        _ => self.0.upgrade.busy.lock_ok().reset(),
                    }
                }
            } => ("QUIC reachable again".to_owned(), None),
            _ = link.closed() => ("the link ended".to_owned(), None),
        };
        link.close(&why);
        *self.0.link.lock_ok() = None;
        (why, moved)
    }

    /// Sends the outbox in order, a batch at a time (up to [`BATCH`] items or
    /// [`BATCH_BYTES`] on one stream; the Site Manager stores them in that order and
    /// answers for each), and forgets each item once stored. `link` is `site`'s: once another
    /// is the active one, nothing more goes out on it. Returns only on a failure or then.
    pub(super) async fn drain(&self, link: &Link, site: &LinkSite) -> io::Error {
        loop {
            // Another site's items still in the outbox: tried again here, and nothing
            // sent while they are (the link starts again, at its usual pace).
            if self
                .0
                .site
                .outbox_foreign
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                let me = self.clone();
                let ours =
                    crate::blocking::run("checking the outbox's site", move || me.outbox_is_ours())
                        .await;
                let ours = match ours {
                    Ok(ours) => ours,
                    Err(e) => return e,
                };
                if !ours {
                    return err(
                        "the outbox holds another site's items that can't be deleted, or can't say whose they are",
                    );
                }
            }
            // The next batch, within the byte budget (at least one item, however large),
            // read off the runtime's threads: a slow disk held up the pings and the
            // serving, and 64 whole items of up to 16 MiB each were read to keep 4 MiB of
            // them.
            let me = self.clone();
            let peeked = crate::blocking::run("reading the outbox", move || {
                me.0.outbox.peek_within(0, BATCH, BATCH_BYTES)
            })
            .await
            .and_then(|r| r);
            let batch = match peeked {
                Ok(b) => b,
                Err(e) => return e,
            };
            if batch.is_empty() {
                self.0.wake.notified().await;
                continue;
            }
            let batch = &batch[..];
            // Held until the answer is handled: a move to QUIC waits for it.
            let _sending = self.0.upgrade.sending.lock().await;
            // The site changed: what was queued since is the next site's, and this link is
            // about to be closed. (Items queued before it closed went to the last site's
            // Site Manager and were forgotten here as delivered.)
            if !self.still_site(site) {
                return err("the active site changed");
            }
            let statuses = match send_batch(link, batch).await {
                Ok(s) => s,
                Err(e) => return e,
            };
            // The items the Site Manager has (or refused for good) forgotten in one commit,
            // off the runtime's threads; up to the first it couldn't store now.
            let mut done = Vec::with_capacity(batch.len());
            let mut failed = None;
            for ((seq, it), st) in batch.iter().zip(statuses) {
                match st {
                    wire::ST_OK => self.0.files.offer_kept(it),
                    // (A file offered that the Site Manager has whole already: the copy
                    // kept for it goes.)
                    wire::ST_DUPLICATE => self.0.files.offer_settled(it),
                    // No room for a file offered: put aside with its copy, and offered
                    // again later; what comes after it goes on.
                    wire::ST_LATER if self.0.files.offer_later(it) => {}
                    // The Site Manager couldn't store it now: the rest again later.
                    wire::ST_ERROR | wire::ST_LATER => {
                        failed = Some(err(format!("the Site Manager couldn't store {}", it.kind)));
                        break;
                    }
                    // Refused for good: logged and dropped, so one bad item can't stop
                    // the queue.
                    _ => {
                        idn_open_protocol::log::log(&format!(
                            "link: {} {} refused by the Site Manager ({st}); dropped",
                            it.kind,
                            it.id_hex()
                        ));
                        // A file offered: the copy kept for it goes too.
                        self.0.files.offer_settled(it);
                    }
                }
                done.push(*seq);
            }
            let me = self.clone();
            let removed = crate::blocking::run("removing sent items from the outbox", move || {
                me.0.outbox.remove_all(&done)
            })
            .await
            .and_then(|r| r);
            if let Err(e) = removed {
                return e;
            }
            if let Some(e) = failed {
                return e;
            }
        }
    }

    /// Streams the Site Manager opens: requests for the program, settings, pings.
    async fn serve(&self, link: &Link, creds: &Arc<DeviceCreds>, site: &LinkSite) -> io::Error {
        loop {
            let (mut s, mut r) = match link.accept().await {
                Ok(x) => x,
                Err(e) => return e,
            };
            let me = self.clone();
            let creds = creds.clone();
            let site = site.clone();
            tokio::spawn(async move {
                let Ok(Ok(it)) =
                    tokio::time::timeout(Duration::from_secs(30), wire::read_item(&mut r)).await
                else {
                    return;
                };
                // A live stream (idn-link.md §L.9.3): answered, then bytes both ways.
                if it.op == wire::OP_STREAM {
                    me.0.streams.accepted(it, s, r).await;
                    return;
                }
                // A fetch of a file this machine offered (idn-link.md §L.9.2).
                if it.op == wire::OP_FETCH {
                    me.0.files.serve(s, r, &it).await;
                    return;
                }
                // One way of a link test (idn-link.md §L.4.9): a burst on this stream.
                if it.op == wire::OP_LINK && it.kind == crate::bandwidth::TEST {
                    crate::bandwidth::answer(s, r, &it, &me.0.link_test).await;
                    return;
                }
                let (st, p) = match it.op {
                    // Answered with this side's packet counts on QUIC, for the Site
                    // Manager's loss figure up (idn-link.md §L.4.9).
                    wire::OP_PING => (wire::ST_OK, me.ping_answer()),
                    wire::OP_CONFIG => {
                        // (One not taken is said: it was answered OK, and the last site's
                        // Site Manager showed its settings as this machine's.)
                        match me.apply_config(&it.payload, &creds, &site, false) {
                            Ok(()) => (wire::ST_OK, Vec::new()),
                            Err(no) => wire::refused(wire::ST_REFUSED, no),
                        }
                    }
                    wire::OP_LINK if it.kind == punch::OFFER => me.offered(&it.payload),
                    wire::OP_REQUEST => me.command(it, &site.slot).await,
                    wire::OP_MESSAGE if it.kind == crate::files::OFFER => {
                        me.0.files.offered(&it.payload)
                    }
                    wire::OP_MESSAGE if it.kind == crate::files::TAKEN => {
                        me.0.files.taken(&it.payload)
                    }
                    wire::OP_MESSAGE => me.downlink(&it).await,
                    _ => (wire::ST_UNKNOWN, Vec::new()),
                };
                let _ = wire::write_answer(&mut s, st, &p).await;
            });
        }
    }
}

impl LinkClient {
    /// The answer to the Site Manager's ping: `{"sent_packets", "lost_packets"}` of this
    /// side of a QUIC link, nothing on the WebSocket (idn-link.md §L.4.9).
    fn ping_answer(&self) -> Vec<u8> {
        let Some(st) = self.link_now().map(|l| l.stats()) else {
            return Vec::new();
        };
        match st.sent_packets.zip(st.lost_packets) {
            Some((sent, lost)) => serde_json::json!({"sent_packets": sent, "lost_packets": lost})
                .to_string()
                .into_bytes(),
            None => Vec::new(),
        }
    }
}

/// The name the site goes by over QUIC ([`crate::tls::site_name`]), from its CA; a CA
/// that doesn't read gives the WebSocket's name (its handshake fails anyway).
fn site_name(creds: &DeviceCreds) -> String {
    crate::tls::site_name_of_anchor(&creds.anchor)
        .unwrap_or_else(|_| crate::tls::SERVER_NAME.to_owned())
}

/// A configuration that fails every handshake (certificates that don't load end in a
/// connection error, not a panic).
fn unreachable_cfg() -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(idn_open_protocol::secure::crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth()
}

/// A batch on one stream, then the end of the stream; the answer is a status per item.
async fn send_batch(link: &Link, batch: &[(u64, Item)]) -> io::Result<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let (mut s, mut r) = link.open().await?;
    for (_, it) in batch {
        wire::write_item(&mut s, it).await?;
    }
    s.shutdown().await?;
    let (st, statuses) = tokio::time::timeout(BATCH_WAIT, wire::read_answer(&mut r))
        .await
        .map_err(|_| err("no answer"))??;
    if st != wire::ST_OK || statuses.len() != batch.len() {
        return Err(err(format!(
            "the Site Manager answered a batch with {st} ({})",
            Refusal::read(&statuses, Code::MachineRefused)
        )));
    }
    Ok(statuses)
}

/// Pings every `every` seconds while connected: a WebSocket through a tunnel must not
/// look idle (Cloudflare closes one after about 100 s).
async fn ping(link: &Link, every: &std::sync::atomic::AtomicU64) -> io::Error {
    loop {
        let s = every.load(std::sync::atomic::Ordering::Relaxed).max(1);
        tokio::time::sleep(Duration::from_secs(s)).await;
        let it = Item::new(wire::OP_PING, "idn.ping", Vec::new());
        if let Err(e) = ask(link, &it, wire::PING_WAIT).await {
            return e;
        }
    }
}
