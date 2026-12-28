//! What IDN Nodes exchange with the application over their trust connections beside
//! settings (idn-node.md §N.11.2): remote support's requests (`<remote>` inside
//! `idn_node_set`), the Nodes' messages (`idn_node_message`) and their dedicated streams
//! (a second trust connection opened with `<idn_starttls stream="true"/>`), for remote
//! support to a machine on the LAN with no link (idn-site-manager.md §SM.10.7).

use super::*;
use idn_common::code::Refusal;

/// The application's side of what IDN Nodes send over their trust connections
/// ([`Authority::set_node_traffic`]). Called on the connection's own thread.
pub trait NodeTraffic: Send + Sync {
    /// A message from the Node `fingerprint` (`idn_node_message`): its `kind`
    /// (`audit.remote`, `audit.chat`) and its payload (JSON text).
    fn message(&self, fingerprint: &str, kind: &str, payload: &str);
    /// A dedicated stream the Node `fingerprint` opens, its first message `first`
    /// (`<idn_screen session="…"/>`): `Ok` takes it, else why not (told to the Node
    /// with its code).
    fn accept_stream(&self, fingerprint: &str, first: &Element) -> Result<(), Refusal>;
    /// The stream once taken, read here until it ends (the socket carries the plaintext;
    /// the connection is closed when this returns).
    fn stream(&self, fingerprint: &str, first: &Element, stream: TcpStream);
}

/// How long a dedicated stream has to send its whole first message.
const STREAM_FIRST_WAIT: Duration = Duration::from_secs(30);

/// The most `idn_node_message`s a session passes on in a second, on average.
pub const NODE_MESSAGES_PER_SEC: f64 = 50.0;
/// How many `idn_node_message`s a session may send at once above
/// [`NODE_MESSAGES_PER_SEC`] (a session's end and its audit records together).
pub const NODE_MESSAGE_BURST: f64 = 20.0;

/// The most notices a session's device may send in a second, on average: alerts, crash
/// reports, update checks and key-use notes together. Each is written to disk or queued
/// for the host, so without a limit any enrolled device could fill the disk or push the
/// join prompts out of the host's queue.
pub const NODE_NOTICES_PER_SEC: f64 = 5.0;
/// How many notices a session may send at once above [`NODE_NOTICES_PER_SEC`] (a program
/// starting up with several things to say).
pub const NODE_NOTICE_BURST: f64 = 20.0;

/// The most relayed pairings (`idn_key_request`) a device may ask for in a second, on
/// average: each is an event for the host, and its withdrawal another.
pub const KEY_REQUESTS_PER_SEC: f64 = 1.0;
/// How many relayed pairings a device may ask for at once above [`KEY_REQUESTS_PER_SEC`].
pub const KEY_REQUEST_BURST: f64 = 16.0;

/// A token bucket: `burst` at most, filling at `rate` a second.
struct Bucket {
    tokens: f64,
    at: std::time::Instant,
    rate: f64,
    burst: f64,
}

impl Bucket {
    fn new(rate: f64, burst: f64) -> Self {
        Bucket {
            tokens: burst,
            at: std::time::Instant::now(),
            rate,
            burst,
        }
    }

    /// Takes one place at `now`: false when over the rate.
    fn take(&mut self, now: std::time::Instant) -> bool {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// One enrolled device's rates over all its trust sessions: its notices
/// ([`MessageGate::notice`]) and its relayed pairing requests
/// ([`MessageGate::key_request`]).
pub(super) struct DeviceRates {
    notices: Bucket,
    keys: Bucket,
}

impl DeviceRates {
    pub(super) fn new() -> Self {
        DeviceRates {
            notices: Bucket::new(NODE_NOTICES_PER_SEC, NODE_NOTICE_BURST),
            keys: Bucket::new(KEY_REQUESTS_PER_SEC, KEY_REQUEST_BURST),
        }
    }

    /// Takes one notice's place at `now`: false over [`NODE_NOTICES_PER_SEC`].
    pub(super) fn notice(&mut self, now: std::time::Instant) -> bool {
        self.notices.take(now)
    }

    /// Whether both have had the time to fill since they were last used (nothing is lost
    /// by forgetting them).
    pub(super) fn idle(&self, now: std::time::Instant) -> bool {
        [&self.notices, &self.keys]
            .into_iter()
            .all(|b| now.saturating_duration_since(b.at).as_secs_f64() * b.rate >= b.burst)
    }
}

/// One trust session's `idn_node_message`s ([`Authority::node_message`]): whether it is a
/// Node's (it has sent an `idn_node_report`), its rate (a token bucket of
/// [`NODE_MESSAGE_BURST`] filling at [`NODE_MESSAGES_PER_SEC`]), the rate of its notices
/// ([`Self::notice`]), and the reasons for dropping already logged.
pub(super) struct MessageGate {
    /// The session has sent an `idn_node_report`.
    pub(super) node: bool,
    messages: Bucket,
    /// Its device's rates, shared with the device's other sessions.
    device: Arc<Mutex<DeviceRates>>,
    said: std::collections::HashSet<&'static str>,
}

impl MessageGate {
    pub(super) fn new(device: Arc<Mutex<DeviceRates>>) -> Self {
        MessageGate {
            node: false,
            messages: Bucket::new(NODE_MESSAGES_PER_SEC, NODE_MESSAGE_BURST),
            device,
            said: Default::default(),
        }
    }

    /// Takes one message's place at `now`: false when the session is over its rate.
    fn take(&mut self, now: std::time::Instant) -> bool {
        self.messages.take(now)
    }

    /// Whether the session may send one more notice (an alert, a crash report, an update
    /// check, a key-use note) now: false over [`NODE_NOTICES_PER_SEC`], logged once a
    /// session.
    pub(super) fn notice(&mut self, fingerprint: &str) -> bool {
        self.notice_at(fingerprint, std::time::Instant::now())
    }

    fn notice_at(&mut self, fingerprint: &str, now: std::time::Instant) -> bool {
        let ok = self.device.lock_ok().notice(now);
        if !ok && self.said.insert("notices") {
            idn_open_protocol::log::log(&format!(
                "trust: alerts and notices from {fingerprint} dropped: too many (over 5 a second)"
            ));
        }
        ok
    }

    /// Whether the session's device may ask for one more relayed pairing now: false over
    /// [`KEY_REQUESTS_PER_SEC`], logged once a session.
    pub(super) fn key_request(&mut self, fingerprint: &str) -> bool {
        self.key_request_at(fingerprint, std::time::Instant::now())
    }

    fn key_request_at(&mut self, fingerprint: &str, now: std::time::Instant) -> bool {
        let ok = self.device.lock_ok().keys.take(now);
        if !ok && self.said.insert("key requests") {
            idn_open_protocol::log::log(&format!(
                "trust: pairing requests from {fingerprint} refused: too many (over 1 a second)"
            ));
        }
        ok
    }
}

/// The answer to a dedicated stream not taken: why, and its code.
fn stream_refused(why: &Refusal) -> Element {
    Element::new("idn_stream_result")
        .with_attr("ok", "false")
        .with_attr("error", &why.text)
        .with_attr("code", why.code.as_str())
}

impl Lists {
    /// Whether device `info` may hold a dedicated stream: enrolled here, not denied, its
    /// certificate not revoked.
    fn stream_allowed(&self, info: &CertInfo) -> bool {
        !self.denied.contains(&info.fingerprint)
            && self
                .devices
                .iter()
                .any(|r| r.info.serial == info.serial && !r.revoked)
    }
}

impl Authority {
    /// The addresses besides its own at which machines reach this authority's Discovery
    /// Server, as whoever runs it says: a container's published port, a router's or a load
    /// balancer's address. A machine asks for them before it keeps an address announced for
    /// the site ([`site_answers_at`](idn_open_protocol::trust::site_answers_at)): the
    /// connection forwarded from there arrives at another. None at first.
    pub fn set_public_addresses(&self, at: Vec<std::net::SocketAddr>) {
        *self.0.public_addresses.lock_ok() = at.into_iter().map(proto::plain_address).collect();
    }

    /// Sets the application's side of the Nodes' messages and streams ([`NodeTraffic`]).
    /// Without one, messages are dropped and streams refused.
    pub fn set_node_traffic(&self, t: Arc<dyn NodeTraffic>) {
        *self.0.traffic.lock_ok() = Some(t);
    }

    /// A remote-support request (`remote.monitors`, `remote.screen.start`/`.stop`,
    /// `remote.input`, `remote.chat`; idn-site-manager.md §SM.10.7) to the IDN Node
    /// `fingerprint` over its trust connection, its JSON `payload` as the text of
    /// `<remote kind="…">` inside `idn_node_set`; waits up to `timeout`. The answer: the
    /// link's status (0 OK, 1 error, 2 unknown, 3 refused) and its payload (the JSON
    /// reply, or why not).
    pub fn remote_node(
        &self,
        fingerprint: &str,
        kind: &str,
        payload: &str,
        timeout: Duration,
    ) -> io::Result<(u8, String)> {
        // (A trust message over its cap would close the Node's connection.)
        if proto::remote_payload_size(payload) > proto::MAX_REMOTE_PAYLOAD {
            return Err(Code::TooLarge.io_as(
                io::ErrorKind::InvalidInput,
                format!(
                    "a remote-support request too large for the trust connection (at most {} KiB)",
                    proto::MAX_REMOTE_PAYLOAD >> 10
                ),
            ));
        }
        let r = self.node_set(
            fingerprint,
            Element::new("idn_node_set").with_child(
                Element::new("remote")
                    .with_attr("kind", kind)
                    .with_text(payload),
            ),
            timeout,
        )?;
        match r.child("remote") {
            Some(a) => Ok((
                a.attr("status").and_then(|s| s.parse().ok()).unwrap_or(1),
                a.text.clone(),
            )),
            None if r.attr("ok") == Some("false") => {
                Err(Code::sent(r.attr("code"), Code::MachineRefused)
                    .io_as(io::ErrorKind::Other, r.attr("error").unwrap_or("refused")))
            }
            None => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this machine's IDN Node doesn't take remote support over the LAN",
            )),
        }
    }

    /// A dedicated stream from an enrolled Node (`<idn_starttls stream="true"/>` read):
    /// TLS with its device certificate as on its trust connection, then its first
    /// message, answered `<idn_stream_result ok="true"/>` (or `ok="false" error="…"
    /// code="…"`)
    /// once the application takes it; the rest of the connection is the application's.
    /// `place`: its place among the connections not yet known, given back once it is.
    /// `reached`: the address the device made the connection to, which is all that a device
    /// asks for whose first message is [`proto::ADDRESS_ASKED`].
    pub(super) fn node_stream(
        &self,
        mut s: TcpStream,
        place: Option<idn_open_protocol::access::limits::ConnSlot>,
        reached: Option<std::net::SocketAddr>,
    ) -> io::Result<()> {
        proto::send(&mut s, "<idn_starttls_ok/>")?;
        let _ = s.set_read_timeout(None);
        idn_open_protocol::transport::keepalive(&s, Duration::from_secs(10));
        let raw = s.try_clone()?;
        let conn = rustls::ServerConnection::new(Arc::new(
            self.0.server.server_config_with(proto::TRUST_ALPN, false)?,
        ))
        .map_err(err)?;
        let (mut tls, peer_cert) =
            idn_open_protocol::secure::wrap_with_peer(s, rustls::Connection::Server(conn))?;
        let cert = peer_cert.ok_or_else(|| {
            Code::NotSignedIn.io_as(io::ErrorKind::Other, "no client certificate")
        })?;
        // A device of the site, not revoked (in the CRL, marked, or denied).
        let info = self.0.anchor.verify_with(&cert, false)?;
        let allowed = self.0.anchor.verify_with(&cert, true).is_ok()
            && self.0.lists.lock_ok().stream_allowed(&info);
        // (One not allowed keeps its place among those not known, until it is refused.)
        let _place = place.filter(|_| !allowed);
        tls.set_write_timeout(Some(idn_open_protocol::transport::WRITE_TIMEOUT))?;
        // Read a byte at a time (what follows the first message is the application's),
        // the whole message within [`STREAM_FIRST_WAIT`]: a device sending a byte at a
        // time doesn't hold the thread for as long as it likes.
        let by = std::time::Instant::now() + STREAM_FIRST_WAIT;
        let first = proto::recv_by(&mut tls, proto::MAX_PLAIN, by)?
            .ok_or_else(|| err("the stream closed before its first message"))?;
        if first.name == proto::ADDRESS_ASKED {
            let at = reached.ok_or_else(|| err("the address reached isn't known"))?;
            let mut said = Element::new(proto::ADDRESS_SAID)
                .with_attr("at", &proto::plain_address(at).to_string());
            for a in self.0.public_addresses.lock_ok().iter() {
                said.children
                    .push(Element::new("also").with_attr("at", &a.to_string()));
            }
            // (Any device of the site's is told, one a restored site doesn't list yet or one
            // revoked too: it follows the site to a new address by this, and is listed again,
            // or learns of its revocation, as it signs in there.)
            return proto::send(&mut tls, &said.to_xml());
        }
        if !allowed {
            return Err(Code::NotSignedIn.io_as(
                io::ErrorKind::Other,
                "a stream from a device not enrolled here, or revoked",
            ));
        }
        let traffic = self.0.traffic.lock_ok().clone();
        let verdict = match &traffic {
            Some(t) => t.accept_stream(&info.fingerprint, &first),
            None => Err(Code::Unsupported.why("this site takes no streams")),
        };
        if let Err(why) = verdict {
            let _ = proto::send(&mut tls, &stream_refused(&why).to_xml());
            return Err(why.code.io_as(
                io::ErrorKind::Other,
                format_args!("a stream refused: {why}"),
            ));
        }
        // (Refused just above without one.)
        let Some(traffic) = traffic else {
            return Ok(());
        };
        // Kept until it ends, so that a revocation closes it; checked again as it is kept,
        // under the same lock a revocation takes: one while the first message was read
        // (its streams closed before this one was listed) would be missed otherwise.
        let id = {
            let lists = self.0.lists.lock_ok();
            let mut st = self.0.sessions.lock_ok();
            if !lists.stream_allowed(&info) {
                drop(st);
                drop(lists);
                let revoked = Code::CodeRevoked.why("revoked");
                let _ = proto::send(&mut tls, &stream_refused(&revoked).to_xml());
                return Err(Code::NotSignedIn.io_as(
                    io::ErrorKind::Other,
                    "a stream from a device revoked as it opened",
                ));
            }
            let id = st.next_conn;
            st.next_conn += 1;
            st.streams
                .push((info.fingerprint.clone(), id, raw.try_clone()?));
            id
        };
        let ok = proto::send(&mut tls, r#"<idn_stream_result ok="true"/>"#)
            .and_then(|()| tls.set_read_timeout(None));
        if let Err(e) = ok {
            self.0
                .sessions
                .lock_ok()
                .streams
                .retain(|(_, i, _)| *i != id);
            return Err(e);
        }
        traffic.stream(&info.fingerprint, &first, tls);
        self.0
            .sessions
            .lock_ok()
            .streams
            .retain(|(_, i, _)| *i != id);
        let _ = raw.shutdown(std::net::Shutdown::Both);
        Ok(())
    }

    /// A Node's message (`idn_node_message`) to the application, if it has a side for
    /// them, through the session's `gate`: only from a session that has sent an
    /// `idn_node_report` (a Node), at most [`NODE_MESSAGES_PER_SEC`], each at most
    /// [`proto::MAX_REMOTE_PAYLOAD`] as it travels. Others are dropped (logged once a
    /// session per reason).
    pub(super) fn node_message(&self, fingerprint: &str, m: &Element, gate: &mut MessageGate) {
        let why = if !gate.node {
            Some("not from an IDN Node (no idn_node_report on its session)")
        } else if proto::remote_payload_size(&m.text) > proto::MAX_REMOTE_PAYLOAD {
            Some("too large")
        } else if !gate.take(std::time::Instant::now()) {
            Some("too many (over 50 a second)")
        } else {
            None
        };
        if let Some(why) = why {
            if gate.said.insert(why) {
                idn_open_protocol::log::log(&format!(
                    "trust: idn_node_message from {fingerprint} dropped: {why}"
                ));
            }
            return;
        }
        let traffic = self.0.traffic.lock_ok().clone();
        if let Some(t) = traffic {
            t.message(fingerprint, m.attr("kind").unwrap_or(""), &m.text);
        }
    }

    /// Closes the streams of device `fingerprint` (it was revoked).
    pub(super) fn close_streams(&self, fingerprint: &str) {
        let gone: Vec<TcpStream> = {
            let mut st = self.0.sessions.lock_ok();
            let (gone, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.streams)
                .into_iter()
                .partition(|(fp, _, _)| fp == fingerprint);
            st.streams = keep;
            gone.into_iter().map(|(_, _, s)| s).collect()
        };
        for s in gone {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeviceRates, KEY_REQUEST_BURST, MessageGate, NODE_MESSAGE_BURST, NODE_MESSAGES_PER_SEC,
        NODE_NOTICE_BURST, NODE_NOTICES_PER_SEC,
    };
    use idn_common::sync::LockOk as _;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A device's notices and pairing requests are limited over all its sessions together:
    /// a second session has no allowance of its own, another device has.
    #[test]
    fn a_devices_sessions_share_its_rates() {
        let device = Arc::new(Mutex::new(DeviceRates::new()));
        let mut a = MessageGate::new(device.clone());
        let mut b = MessageGate::new(device.clone());
        let t0 = Instant::now();
        {
            let mut d = device.lock_ok();
            (d.notices.at, d.keys.at) = (t0, t0);
        }
        let burst = (0..1000).filter(|_| a.notice_at("abc", t0)).count();
        assert_eq!(burst, NODE_NOTICE_BURST as usize);
        assert!(!b.notice_at("abc", t0));
        let keys = (0..1000).filter(|_| a.key_request_at("abc", t0)).count();
        assert_eq!(keys, KEY_REQUEST_BURST as usize);
        assert!(!b.key_request_at("abc", t0));
        assert!(!device.lock_ok().idle(t0 + Duration::from_secs(1)));
        assert!(device.lock_ok().idle(t0 + Duration::from_secs(60)));
        let mut other = MessageGate::new(Arc::new(Mutex::new(DeviceRates::new())));
        assert!(other.notice("def") && other.key_request("def"));
    }

    /// A session's messages pass at the rate, with a small burst above it.
    #[test]
    fn node_messages_are_rate_limited() {
        let mut g = MessageGate::new(Arc::new(Mutex::new(DeviceRates::new())));
        let t0 = Instant::now();
        g.messages.at = t0;
        let burst = (0..100).filter(|_| g.take(t0)).count();
        assert_eq!(burst, NODE_MESSAGE_BURST as usize);
        // A second later, a second's worth again (the bucket holds no more than a burst).
        let t1 = t0 + Duration::from_secs(1);
        let next = (0..100).filter(|_| g.take(t1)).count();
        assert_eq!(next, NODE_MESSAGE_BURST.min(NODE_MESSAGES_PER_SEC) as usize);
        // Spread out at the rate, every one passes.
        let mut t = t1 + Duration::from_secs(1);
        g.take(t);
        let step = Duration::from_secs_f64(1.0 / NODE_MESSAGES_PER_SEC);
        for _ in 0..200 {
            t += step;
            assert!(g.take(t));
        }
    }

    /// Alerts, crash reports, update checks and key-use notes share one small rate a
    /// session, apart from the messages' (a flood of them filled the disk and the host's
    /// event queue).
    #[test]
    fn notices_are_rate_limited_apart_from_messages() {
        let mut g = MessageGate::new(Arc::new(Mutex::new(DeviceRates::new())));
        let t0 = Instant::now();
        (g.messages.at, g.device.lock_ok().notices.at) = (t0, t0);
        let burst = (0..1000).filter(|_| g.notice_at("abc", t0)).count();
        assert_eq!(burst, NODE_NOTICE_BURST as usize);
        // The messages' own allowance is untouched.
        assert!(g.take(t0));
        // Ten seconds later: no more than a burst again.
        let t1 = t0 + Duration::from_secs(10);
        let next = (0..1000).filter(|_| g.notice_at("abc", t1)).count();
        assert_eq!(next, NODE_NOTICE_BURST as usize);
        // At the rate, every one passes.
        let mut t = t1 + Duration::from_secs(10);
        let step = Duration::from_secs_f64(1.0 / NODE_NOTICES_PER_SEC);
        for _ in 0..50 {
            t += step;
            assert!(g.notice_at("abc", t));
        }
    }
}
