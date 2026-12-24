//! The machines' links, either transport: each served, and what it sends stored (unless
//! a repeat) before it is acknowledged; the inbox read back. A link on the WebSocket is
//! offered QUIC (idn-link.md §L.4.4): the addresses where it can be reached, sent only over the
//! authenticated link and again whenever they change; hole punching from the QUIC socket.

use super::*;
use idn_common::code::Code;

mod inbox;
mod port;
mod portmap;
mod punch;
mod quic;
pub(super) use port::{Port, PortSettings};
#[cfg(test)]
use punch::*;
use quic::quic_addresses_of;

pub(super) use quic::{quic_public_checked, stun_checked};

/// How long a machine whose WebSocket link ended may take to be there again on another link
/// (its move to QUIC) before it is told `offline`.
const MOVE_WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

/// How often that wait looks for the new link.
const MOVE_LOOK: std::time::Duration = std::time::Duration::from_millis(20);

/// How often a removed machine that keeps asking for a link is said in the log.
const REMOVED_SAID_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// A link refused with `why` from `remote`, where that is a removed machine asking again
/// (its certificate is revoked): the line to say, `Some(None)` when it was said within
/// [`REMOVED_SAID_EVERY`]; `None` for any other refusal. (A removed machine left on tries
/// every few seconds, and each try was logged as an unexpected error.)
fn removed_asks(remote: &str, why: &str) -> Option<Option<String>> {
    use std::{collections::BTreeMap, sync::Mutex, time::Instant};
    static SAID: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
    let of = why.split("certificate of ").nth(1)?;
    let name = of.strip_suffix(" is revoked")?;
    let address = remote.rsplit_once(':').map_or(remote, |(a, _)| a);
    let mut said = SAID.lock_ok();
    let now = Instant::now();
    said.retain(|_, at| now.duration_since(*at) < REMOVED_SAID_EVERY);
    let key = format!("{address} {name}");
    if said.contains_key(&key) {
        return Some(None);
    }
    said.insert(key, now);
    Some(Some(format!(
        "site manager: {name}, removed from this site, still asks for a link from {address}: \
         refused (said again in {} min at the earliest)",
        REMOVED_SAID_EVERY.as_secs() / 60
    )))
}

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
            self.log(&format!(
                "site manager: links from {} refused: {} open from there already (IDN_LINK_PER_ADDRESS; said once a minute)",
                refused.from, self.0.cfg.link.per_address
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
    /// the handshake's whole timeout.)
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
            Err(e) => match removed_asks(&remote, &e.to_string()) {
                Some(Some(line)) => self.log(&line),
                Some(None) => {}
                None => self.log(&format!("site manager: WebSocket link from {remote}: {e}")),
            },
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
                self.log(&format!("site manager: join from {}: {e}", link.remote));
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
        let Some((mut s, h)) = read_hello(&link).await else {
            return;
        };
        let Some(m) = self.admit_link(&mut s, &link, &fp, &h).await else {
            return;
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
        let Some(m) = self.link_record(&link, &fp, &h, m).await else {
            return;
        };
        let on_ws = link.transport == "websocket";
        let online = self.online_at_hello(&link, &h, &m.name, on_ws);
        // A machine connected twice (a reconnect racing the old link): the newer wins.
        static LINKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let me_id = LINKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(replaced) = self.go_online(&link, &fp, online, me_id) else {
            return;
        };
        // Counted until this task ends: a stop waits for its `Offline` to be journalled.
        let _running = super::LinkRunning::new(&self.0.life.links_running);
        if let Some((old, _, _)) = replaced {
            old.close("replaced by a newer link");
        }
        self.emit(Event::Online(fp.clone()));
        self.start_link_tasks(&fp, &link, on_ws, me_id);
        let why = self.read_link_streams(&link, &fp, on_ws).await;
        self.link_ended(&link, fp, me_id, &m.name, why).await;
    }

    /// The machine admitted at its link and its record read or made: `None` once it is
    /// refused (answered on `s`, the link closed).
    async fn admit_link(
        &self,
        s: &mut transport::Send,
        link: &Link,
        fp: &str,
        h: &serde_json::Value,
    ) -> Option<Machine> {
        // Admitted, and its record read or made at this first link (a commit and its
        // audit line), off the runtime's workers.
        let (fp2, h2) = (fp.to_owned(), h.clone());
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
            self.log(&format!("site manager: a link's admission: {e}"));
            Err(Some(
                Code::NotRunning.why("the Site Manager is stopping; try again"),
            ))
        });
        let m = match admitted {
            Ok(m) => m,
            Err(Some(why)) => {
                let _ = wire::write_refusal(s, wire::ST_REFUSED, why).await;
                link.close("not admitted");
                return None;
            }
            Err(None) => {
                let _ =
                    wire::write_refusal(s, wire::ST_REFUSED, Code::NotFound.why("unknown machine"))
                        .await;
                link.close("unknown");
                return None;
            }
        };
        Some(m)
    }

    /// The machine's record brought up to date from its hello (its version, carrier,
    /// name, last seen) and a change of its version's compatibility told: `None` once
    /// the link is closed (an unknown or revoked machine).
    async fn link_record(
        &self,
        link: &Link,
        fp: &str,
        h: &serde_json::Value,
        mut m: Machine,
    ) -> Option<Machine> {
        // The version it had, to tell whether its compatibility changed (sidecar §SC.3.5).
        let was_version = m.version.clone();
        let version = h
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let carrier = super::updates::carrier_of(h);
        let seen = wire::now_ms();
        // The machine's own name (its Node's set name, else the computer's) is its name
        // everywhere, as on the LAN; a token's name stays the enrolment's label
        // (`enrolled_as`). Its topic stays as made.
        let own_name = super::enrol::hello_name(h);
        // (A commit: off the runtime's workers.)
        let fp2 = fp.to_owned();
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
                return None;
            }
            Err(e) => self.log(&format!("site manager: {}'s record: {e}", m.name)),
        }
        if m.revoked {
            link.close("revoked");
            return None;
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
        Some(m)
    }

    /// How the machine is online, from its link and its hello (a clock far off from the
    /// Site Manager's logged).
    fn online_at_hello(
        &self,
        link: &Link,
        h: &serde_json::Value,
        name: &str,
        on_ws: bool,
    ) -> Online {
        let clock_offset_ms = h
            .get("time_ms")
            .and_then(|t| t.as_i64())
            .map_or(0, |t| wire::now_ms() - t);
        if clock_offset_ms.abs() > 2000 {
            self.log(&format!(
                "site manager: {}'s clock is {:.1} s {} the Site Manager's",
                name,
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
        Online {
            transport: link.transport.to_owned(),
            address: link.remote.clone(),
            since_ms: wire::now_ms(),
            clock_offset_ms,
            quic_via: said("quic_via")
                .filter(|v| !on_ws && ["direct", "punched"].contains(&v.as_str())),
            quic_error: said("quic_error").filter(|_| on_ws),
            rtt_ms: None,
            bandwidth: Default::default(),
        }
    }

    /// The link put in the online list (the newer link of a machine wins): the link it
    /// replaced, or `None` once it is closed for a machine no longer admitted.
    fn go_online(
        &self,
        link: &Link,
        fp: &str,
        online: Online,
        me_id: u64,
    ) -> Option<Option<(Link, Online, u64)>> {
        let mut on = self.0.online.lock_ok();
        // Checked again under the lock: a revoke (or the stop) between the admission
        // above and here would otherwise leave a revoked machine linked, its link
        // missed by the revoke's own closing.
        if let Err(why) = self.still_admitted(fp) {
            drop(on);
            link.close(why);
            return None;
        }
        Some(on.insert(fp.to_owned(), (link.clone(), online, me_id)))
    }

    /// The tasks that follow a link while it lasts: what waits to go down, its files,
    /// the offer of QUIC on the WebSocket, its measurements.
    fn start_link_tasks(&self, fp: &str, link: &Link, on_ws: bool, me_id: u64) {
        tokio::spawn(self.clone().deliver_down(fp.to_owned(), link.clone()));
        // Its files offered and not yet fetched, fetched while it is online (idn-link.md §L.9.2).
        tokio::spawn(self.clone().follow_files(fp.to_owned(), link.clone()));
        if on_ws {
            tokio::spawn(self.clone().offer_quic(link.clone()));
        }
        // Its round trip, traffic and loss sampled while it lasts (idn-link.md §L.4.9).
        tokio::spawn(
            self.clone()
                .measure_link(fp.to_owned(), link.clone(), me_id),
        );
    }

    /// The link's streams accepted until it ends, each served on a task of its own: why
    /// it ended.
    async fn read_link_streams(&self, link: &Link, fp: &str, on_ws: bool) -> String {
        // On the WebSocket, a link that has said nothing for longer than the machine's
        // pings allow is dead (a machine cut off: TCP would hold it for many minutes).
        // QUIC finds that itself (its idle timeout, `IDN_LINK_IDLE_S`).
        let silent = on_ws.then(|| ws_silence(&self.link_timings()));
        // Streams being read at once on this link: each may buffer a batch.
        let reading = Arc::new(tokio::sync::Semaphore::new(MAX_READING_STREAMS));
        loop {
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
            let (s, r) = match next.await {
                Ok(x) => x,
                Err(e) => break e.to_string(),
            };
            let me = self.clone();
            let fp = fp.to_owned();
            let reading = reading.clone();
            tokio::spawn(link_stream(me, fp, reading, s, r));
        }
    }

    /// A link's end: taken off the online list unless a newer link took over, closed,
    /// and the machine's last-seen time kept and its `Offline` sent.
    async fn link_ended(&self, link: &Link, fp: String, me_id: u64, name: &str, why: String) {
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
        self.log(&format!(
            "site manager: {}'s link ended ({}, {}): {why}",
            name, link.transport, link.remote
        ));
        let fp2 = fp.clone();
        let _ = sidecar::blocking(self, move |sm| {
            sm.update_machine(&fp2, |m| m.last_seen_ms = wire::now_ms())
        })
        .await;
        // A machine that moves from its WebSocket to QUIC closes the one and opens the
        // other some milliseconds later: no outage, so its next link is waited for, unless
        // the Site Manager stops (the stop's `Offline` is written before it returns).
        if link.transport == "websocket" {
            let until = tokio::time::Instant::now() + MOVE_WITHIN;
            while tokio::time::Instant::now() < until
                && !self.stopping()
                && !self.0.online.lock_ok().contains_key(&fp)
            {
                tokio::time::sleep(MOVE_LOOK).await;
            }
        }
        // (A newer link is its connection now: an `Offline` told after that link's `Online`,
        // which was no news, left the machine offline in the journal for good.)
        if self.0.online.lock_ok().contains_key(&fp) {
            return;
        }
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
            // How a machine's cloud copies do (§SM.8.2): this program's, not the application's.
            wire::OP_REQUEST if it.kind == idn_cloud::LINK_CLOUD_TOLD => {
                let told = self.0.copies_told.lock_ok().clone();
                let v = serde_json::from_slice::<serde_json::Value>(&it.payload);
                if let (Some(told), Ok(v)) = (told, v) {
                    let fp = fp.to_owned();
                    let _ = tokio::task::spawn_blocking(move || told(&fp, &v)).await;
                }
                (wire::ST_OK, Vec::new())
            }
            wire::OP_REQUEST => self.machine_request(fp, it).await,
            wire::OP_LINK => self.link_request(fp, &it).await,
            _ => (wire::ST_UNKNOWN, Vec::new()),
        }
    }
}

/// A link's hello read (within 10 s): the stream to answer it on and what it said;
/// `None` once the link is closed for want of one.
async fn read_hello(link: &Link) -> Option<(transport::Send, serde_json::Value)> {
    let hello = async {
        let (s, mut r) = link.accept().await?;
        let it = wire::read_item(&mut r).await?;
        Ok::<_, io::Error>((s, it))
    };
    let (mut s, it) = match tokio::time::timeout(Duration::from_secs(10), hello).await {
        Ok(Ok(x)) => x,
        _ => {
            link.close("no hello");
            return None;
        }
    };
    let h: serde_json::Value = serde_json::from_slice(&it.payload).unwrap_or_default();
    if it.op != wire::OP_HELLO {
        let _ =
            wire::write_refusal(&mut s, wire::ST_REFUSED, Code::BadRequest.why("no hello")).await;
        link.close("no hello");
        return None;
    }
    Some((s, h))
}

/// One stream of a machine's link served: a screen relayed, a live stream, a file's
/// fetch, a request answered, or a batch stored.
#[allow(clippy::manual_async_fn)] // the block the stream's task always ran, built here.
fn link_stream(
    me: SiteManager,
    fp: String,
    reading: Arc<tokio::sync::Semaphore>,
    mut s: transport::Send,
    mut r: transport::Recv,
) -> impl std::future::Future<Output = ()> {
    async move {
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
                let _ = wire::write_refusal(
                    &mut s,
                    wire::ST_ERROR,
                    Code::TooLarge.why("batch too large"),
                )
                .await;
                return;
            }
            _ => return,
        }
        let statuses = me.handle_batch(&fp, items).await;
        drop(permit);
        let _ = wire::write_answer(&mut s, wire::ST_OK, &statuses).await;
    }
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

/// Whether a values item's payload names a Node's value (`"node/…`), the only ones the
/// Site Manager reads for itself (its carrier, its name).
fn mentions_node_value(payload: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"node/";
    payload.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

/// Whether a values item's payload names a value the machine list shows
/// ([`LISTED_VALUES`](super::LISTED_VALUES)).
fn mentions_listed_value(payload: &[u8]) -> bool {
    super::LISTED_VALUES.iter().any(|p| {
        let needle = format!("\"{p}");
        payload
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    })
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

#[cfg(test)]
mod removed_tests {
    use super::removed_asks;

    #[test]
    fn a_removed_machine_asking_again_is_said_once_in_a_while() {
        let why = "unexpected error: certificate of Annex PC is revoked";
        let first = removed_asks("203.0.113.9:50001", why).unwrap().unwrap();
        assert!(
            first.contains("Annex PC") && first.contains("203.0.113.9"),
            "{first}"
        );
        assert!(
            !first.contains("unexpected") && !first.contains("50001"),
            "{first}"
        );
        // Its next tries, from other ports: nothing more for now.
        assert_eq!(removed_asks("203.0.113.9:50002", why), Some(None));
        // Any other refusal is said as it is.
        assert_eq!(removed_asks("203.0.113.9:50003", "TLS took too long"), None);
    }
}
