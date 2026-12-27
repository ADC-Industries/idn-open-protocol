//! A channel's connections: opened, identified and served, one request at a time, the
//! endpoint's accept loop, and the reaper of idle connections.

use super::*;
use std::sync::atomic::AtomicUsize;

impl Channel {
    /// The live connections to device `fp`, one per endpoint of it: its announced
    /// endpoint's first (opened if needed), then those it connected from, most recently
    /// used first. Connections to devices a CRL received since revokes are closed.
    pub(super) fn connections(&self, fp: &str) -> io::Result<Vec<Wire>> {
        let entry = self.enrollment.directory_entry(fp);
        let main_port = entry.as_ref().map(|e| e.address.port());
        let (main, others) = {
            let anchor = self.enrollment.creds().map(|c| c.anchor.clone());
            let mut conns = self.conns.lock_ok();
            let list = conns.get_mut(fp).map(std::mem::take).unwrap_or_default();
            let mut kept = Vec::new();
            for mut c in list {
                let open = c.conn.is_open();
                // Still trusted? A CRL received since may revoke the peer (§E.10.6).
                let valid = anchor.as_ref().is_some_and(|a| c.cert.still_good(a));
                if open && !valid {
                    c.conn.close(3, b"revoked");
                }
                if open && valid {
                    kept.push(c);
                }
            }
            let main = kept.iter().find(|c| Some(c.port) == main_port).map(|c| {
                *c.last_used.lock_ok() = Instant::now();
                (c.conn.clone(), c.outgoing)
            });
            let mut others: Vec<(Instant, Wire)> = kept
                .iter()
                .filter(|c| Some(c.port) != main_port)
                .map(|c| (*c.last_used.lock_ok(), c.conn.clone()))
                .collect();
            others.sort_by_key(|o| std::cmp::Reverse(o.0));
            if kept.is_empty() {
                conns.remove(fp);
            } else {
                conns.insert(fp.to_owned(), kept);
            }
            (main, others.into_iter().map(|(_, c)| c).collect::<Vec<_>>())
        };
        let main = match (main, entry) {
            (Some((c, outgoing)), entry) => {
                if let (Wire::Tcp(_), true, Some(e)) = (&c, outgoing, entry) {
                    self.try_quic(fp, e);
                }
                Ok(c)
            }
            // (Not again and again while another endpoint serves.)
            (None, Some(_))
                if !others.is_empty()
                    && self
                        .open_failed
                        .lock_ok()
                        .get(fp)
                        .is_some_and(|at| at.elapsed() < OPEN_RETRY) =>
            {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "announced endpoint not answering",
                ))
            }
            (None, Some(e)) => {
                let r = self.open(fp, e);
                let mut failed = self.open_failed.lock_ok();
                match &r {
                    Ok(_) => {
                        failed.remove(fp);
                    }
                    Err(_) => {
                        failed.retain(|_, at| at.elapsed() < OPEN_RETRY);
                        failed.insert(fp.to_owned(), Instant::now());
                    }
                }
                r
            }
            (None, None) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no such device in the directory (not enrolled, or not online)",
            )),
        };
        match main {
            Ok(c) => Ok(std::iter::once(c).chain(others).collect()),
            Err(e) if others.is_empty() => Err(e),
            Err(_) => Ok(others),
        }
    }

    /// Notes connection `conn` to device `fp` as just used (for the idle close and the
    /// most-recently-used order; only the announced endpoint's was).
    pub(super) fn touch(&self, fp: &str, conn: &Wire) {
        let id = conn.id();
        if let Some(c) = self
            .conns
            .lock_ok()
            .get(fp)
            .and_then(|l| l.iter().find(|c| c.conn.id() == id))
        {
            *c.last_used.lock_ok() = Instant::now();
        }
    }

    /// A file transfer (or a request) on connection `conn` to device `fp`, counted while
    /// the guard lives: the reaper doesn't close a connection with one under way (
    /// one longer than [`IDLE_CLOSE`] was cut). `None` for a connection no longer
    /// kept.
    pub(super) fn transfer(&self, fp: &str, conn: &Wire) -> Option<Transfer> {
        let id = conn.id();
        let conns = self.conns.lock_ok();
        let c = conns.get(fp)?.iter().find(|c| c.conn.id() == id)?;
        Some(Transfer::new(c.transfers.clone(), c.last_used.clone()))
    }

    /// The TLS its connections use: with the certificate this device holds now. (Revoked
    /// and approved again, it has a new certificate and a new view of the site; a channel
    /// that kept the ones it started with was refused by every peer, and went on taking
    /// peers revoked since.)
    pub(super) fn tls(&self) -> Tls {
        let mut tls = self.tls.lock_ok();
        if let Some(creds) = self.enrollment.creds()
            && !Arc::ptr_eq(&creds, &tls.creds)
            // (One that can't be used leaves the last; looked at again at the next turn.)
            && let Ok((new, server)) = Tls::of(creds)
        {
            self.endpoint.set_server_config(Some(server));
            *tls = new;
        }
        tls.clone()
    }

    /// A new connection to device `fp`'s announced endpoint: QUIC first; when its
    /// handshake doesn't complete within 3 s and the peer listens on TCP too, over TCP,
    /// remembered for the peer for [`ChannelConfig::tcp_retry`] (§E.12.8).
    fn open(&self, fp: &str, entry: DirEntry) -> io::Result<Wire> {
        let tls = self.tls();
        let quic = tls.quic_client;
        let tcp = (self.tcp && entry.tcp).then_some(tls.tcp_client);
        let tcp_only = self.tcp_only.load(Ordering::Relaxed);
        let remembered = tcp.is_some()
            && (tcp_only
                || self
                    .tcp_until
                    .lock_ok()
                    .get(fp)
                    .is_some_and(|until| Instant::now() < *until));
        let (ep, mine) = (self.endpoint.clone(), self.port());
        let (addr, name) = (entry.address, entry.name.clone());
        let conn = crate::quic::runtime().block_on(async move {
            match tcp {
                None if tcp_only => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("channel to {name}: no TCP endpoint"),
                )),
                None => connect_quic(&ep, quic, addr, &name, CONNECT_TIMEOUT).await,
                Some(tls) if remembered => match connect_tcp(addr, tls, mine).await {
                    Err(e) if tcp_only => Err(e),
                    Err(_) => connect_quic(&ep, quic, addr, &name, CONNECT_TIMEOUT).await,
                    ok => ok,
                },
                Some(tls) => match connect_quic(&ep, quic, addr, &name, QUIC_FIRST).await {
                    Err(q) => connect_tcp(addr, tls, mine).await.map_err(|t| {
                        io::Error::new(
                            q.kind(),
                            format!("{q}; over TCP: {t} (the channel is unavailable)"),
                        )
                    }),
                    ok => ok,
                },
            }
        })?;
        {
            let mut until = self.tcp_until.lock_ok();
            until.retain(|_, at| Instant::now() < *at);
            match conn {
                Wire::Tcp(_) if !remembered => {
                    until.insert(fp.to_owned(), later_by(self.tcp_retry));
                }
                Wire::Quic(_) => {
                    until.remove(fp);
                }
                Wire::Tcp(_) => {}
            }
        }
        // Closed when it can't be told whose it is: over TCP the mux's driver would
        // otherwise keep the socket open.
        let (peer, cert) = match self.identify(&conn) {
            Ok(x) => x,
            Err(e) => {
                conn.close(3, e.to_string().as_bytes());
                return Err(e);
            }
        };
        if peer.fingerprint != fp {
            conn.close(0, b"wrong device");
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "another device answered at that address",
            ));
        }
        let kept = self.register(conn.clone(), peer.clone(), cert, true);
        // The peer may open streams on it too (a push's fetch comes back this way); a
        // duplicate retiring still serves what the peer opened on it before it knew.
        if conn.is_open() {
            self.serve_connection(conn.clone(), peer);
        }
        Ok(kept)
    }

    /// A TCP connection to device `fp` in use: once every [`ChannelConfig::tcp_retry`]
    /// QUIC is tried beside it, in the background; when it answers it takes over, and
    /// the TCP connection closes once the streams on it are done (§E.12.8).
    fn try_quic(&self, fp: &str, entry: DirEntry) {
        if self.tcp_only.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut until = self.tcp_until.lock_ok();
            if until.get(fp).is_some_and(|at| Instant::now() < *at) {
                return;
            }
            // (Not again until this try is done and the time has passed again.)
            until.insert(fp.to_owned(), later_by(self.tcp_retry));
        }
        let (ep, weak, fp) = (self.endpoint.clone(), self.me.clone(), fp.to_owned());
        let quic = self.tls().quic_client;
        crate::quic::runtime().spawn(async move {
            let r = connect_quic(&ep, quic, entry.address, &entry.name, QUIC_FIRST).await;
            let Ok(conn) = r else { return };
            let Some(ch) = weak.upgrade() else {
                conn.close(0, b"closed");
                return;
            };
            match ch.identify(&conn) {
                // QUIC to that endpoint already (a try started from a moment-old view
                // of the connections): this one isn't needed, and kept it would close
                // that one as its duplicate, cutting what is on it.
                Ok(_) if ch.has_quic(&fp, conn.port()) => {
                    ch.tcp_until.lock_ok().remove(&fp);
                    conn.close(0, b"duplicate");
                }
                Ok((peer, cert)) if peer.fingerprint == fp => {
                    ch.register(conn.clone(), peer.clone(), cert, true);
                    // (Only now: until then another call would see TCP and nothing
                    // holding the next try back.)
                    ch.tcp_until.lock_ok().remove(&fp);
                    if conn.is_open() {
                        ch.serve_connection(conn, peer);
                    }
                }
                _ => conn.close(0, b"wrong device"),
            }
        });
    }

    /// Whether this channel has an open QUIC connection to device `fp`'s endpoint on
    /// `port`.
    fn has_quic(&self, fp: &str, port: u16) -> bool {
        self.conns.lock_ok().get(fp).is_some_and(|l| {
            l.iter()
                .any(|c| c.port == port && matches!(c.conn, Wire::Quic(_)) && c.conn.is_open())
        })
    }

    /// The peer's identity from its certificate, checked against the CA and the CRL.
    fn identify(&self, conn: &Wire) -> io::Result<(Peer, Checked)> {
        let cert = conn
            .peer_cert()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no certificate"))?;
        let creds = self
            .enrollment
            .creds()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "not enrolled"))?;
        let cert = Checked::new(&creds.anchor, cert)?;
        let info = cert.info().clone();
        let peer = Peer {
            fingerprint: info.fingerprint,
            name: info.name,
            kind: info.kind,
        };
        Ok((peer, cert))
    }

    /// Keeps a connection and serves the peer's streams on it. With two connections to
    /// the same endpoint of a device, the one opened by the lower fingerprint stays
    /// (§E.12.3); connections to its other endpoints (a program's beside its IDN Node's)
    /// stay beside it.
    fn register(&self, conn: Wire, peer: Peer, cert: Checked, outgoing: bool) -> Wire {
        // (The same endpoint over QUIC or TCP: one port number, §E.12.8.)
        let port = conn.port();
        let mut conns = self.conns.lock_ok();
        let list = conns.entry(peer.fingerprint.clone()).or_default();
        list.retain(|c| c.conn.is_open());
        if let Some(i) = list.iter().position(|c| c.port == port) {
            let old = &list[i];
            // QUIC in place of TCP, whoever opened either and whichever came first
            // (§E.12.8): the TCP connection isn't used for new streams, and closes once
            // the streams on it are done.
            if let (Wire::Quic(_), Wire::Tcp(_)) = (&old.conn, &conn) {
                let kept = old.conn.clone();
                retire(conn);
                return kept;
            }
            if let (Wire::Tcp(_), Wire::Quic(_)) = (&old.conn, &conn) {
                retire(list.remove(i).conn);
                list.push(Conn {
                    conn: conn.clone(),
                    cert,
                    outgoing,
                    port,
                    last_used: Arc::new(Mutex::new(Instant::now())),
                    transfers: Arc::default(),
                });
                return conn;
            }
            let opener = |out: bool| if out { &self.my_fp } else { &peer.fingerprint };
            if opener(old.outgoing) < opener(outgoing) {
                drop_duplicate(conn);
                return old.conn.clone();
            }
            drop_duplicate(list.remove(i).conn);
        }
        if list.len() >= MAX_ENDPOINTS
            && let Some(i) = (0..list.len()).min_by_key(|&i| *list[i].last_used.lock_ok())
        {
            list.remove(i).conn.close(0, b"too many endpoints");
        }
        list.push(Conn {
            conn: conn.clone(),
            cert,
            outgoing,
            port,
            last_used: Arc::new(Mutex::new(Instant::now())),
            transfers: Arc::default(),
        });
        conn
    }

    /// A connection the peer opened, either transport: kept and served once its
    /// certificate checks out (§E.12.3).
    pub(super) fn accepted(&self, conn: Wire) {
        // The device certificate was checked against the CA and the CRL during the
        // handshake; any enrolled device may talk to any other (§E.12.1).
        match self.identify(&conn) {
            Ok((peer, cert)) => {
                self.register(conn.clone(), peer.clone(), cert, false);
                // (A duplicate retiring still serves what the peer opened on it.)
                if conn.is_open() {
                    self.serve_connection(conn, peer);
                }
            }
            Err(e) => conn.close(3, e.to_string().as_bytes()),
        }
    }

    fn serve_connection(&self, conn: Wire, peer: Peer) {
        let weak = self.me.clone();
        let last_used = self
            .conns
            .lock_ok()
            .get(&peer.fingerprint)
            .and_then(|l| l.iter().find(|c| c.conn.id() == conn.id()))
            .map(|c| c.last_used.clone())
            .unwrap_or_else(|| Arc::new(Mutex::new(Instant::now())));
        // (Over TCP a message comes on a stream both ways, §E.12.8.)
        if let Wire::Quic(c1) = &conn {
            let (c1, p1, w1, l1) = (c1.clone(), peer.clone(), weak.clone(), last_used.clone());
            crate::quic::runtime().spawn(async move {
                while let Ok(rs) = c1.accept_uni().await {
                    *l1.lock_ok() = Instant::now();
                    let (p, w) = (p1.clone(), w1.clone());
                    tokio::spawn(async move {
                        let _ = on_uni(Rx::Quic(rs), p, w).await;
                    });
                }
            });
        }
        crate::quic::runtime().spawn(async move {
            while let Ok((send, recv)) = conn.accept_bi().await {
                *last_used.lock_ok() = Instant::now();
                let (p, w, c) = (peer.clone(), weak.clone(), conn.clone());
                tokio::spawn(async move {
                    let _ = on_bi(send, recv, p, w, c).await;
                });
            }
        });
    }

    /// The description of a file this device serves, with its SHA-256 (worked out once, and
    /// kept while the file is unchanged): as [`Channel::push`] offers it. An error is this
    /// device's own (the file gone, not readable, a link in its place), nothing asked of
    /// any other.
    pub fn file_info(&self, id: &str, path: &Path) -> io::Result<FileInfo> {
        // Not through a link swapped in since it was offered.
        let meta = open_plain(path, std::fs::OpenOptions::new().read(true), false)?.metadata()?;
        let key = (path.to_owned(), meta.len(), meta.modified().ok());
        let cached = self.hashes.lock_ok().get(&key).cloned();
        let version = match cached {
            Some(v) => v,
            None => {
                let v = sha256_file(path, false)?;
                let mut h = self.hashes.lock_ok();
                if h.len() >= 256 {
                    h.clear();
                }
                h.insert(key, v.clone());
                v
            }
        };
        Ok(FileInfo {
            id: id.to_owned(),
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size: meta.len(),
            version,
        })
    }
}

/// Data moving on a connection: at least this much received while its check waits
/// (more than keep-alives bring).
const MOVING: u64 = 16 << 10;

/// After a request got no answer in time on `conn`, in the background (the caller has
/// its answer already): whether the peer's channel still answers there (a request of a
/// type of its own it doesn't know, answered at once without its application). If not,
/// and no data is moving on it (a transfer on a busy link), `conn` is closed, so calls
/// don't wait on it until the idle timeout (30 s) notices.
pub(super) fn check_alive(conn: Wire) {
    crate::quic::runtime().spawn(async move {
        let before = conn.rx_bytes();
        let ping = header(OP_REQUEST, "idn.alive", b"");
        if request_async(&conn, &ping, ALIVE_WAIT).await.is_err()
            && conn.rx_bytes().saturating_sub(before) < MOVING
        {
            conn.close(0, b"no answer");
        }
    });
}

/// One request over `conn` (the header and payload in `req`), its answer within `timeout`.
pub(super) fn request_on(conn: Wire, req: &[u8], timeout: Duration) -> io::Result<Reply> {
    let req = req.to_vec();
    crate::quic::runtime().block_on(async move { request_async(&conn, &req, timeout).await })
}

/// [`request_on`], from within the runtime.
async fn request_async(conn: &Wire, req: &[u8], timeout: Duration) -> io::Result<Reply> {
    let r = tokio::time::timeout(timeout, async {
        // (Not opened, or not all written: the peer can't have acted on it, a request
        // being read whole before its handler runs.)
        let (mut send, mut recv) = conn.open_bi().await.map_err(not_sent)?;
        send.write_all(req).await.map_err(not_sent)?;
        send.finish().await?;
        let (status, body) = read_reply(&mut recv).await?;
        Ok::<_, io::Error>(match status {
            ST_OK => Reply::Ok(body),
            ST_UNKNOWN => Reply::Unknown,
            ST_REFUSED => Reply::Refused,
            _ => Reply::Error(String::from_utf8_lossy(&body).into_owned()),
        })
    })
    .await;
    r.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "no answer in time")))
}

/// The one of two connections to the same endpoint not kept (E.12.3). Over QUIC closed;
/// over TCP retired: no new streams from here, closed once the streams on it are done, so
/// a request already sent on it is answered.
fn drop_duplicate(w: Wire) {
    match w {
        Wire::Tcp(_) => retire(w),
        Wire::Quic(_) => w.close(0, b"duplicate"),
    }
}

/// A request that didn't go out whole (its connection closed first): safe to send again
/// over another connection. Counts as [`is_closed`].
fn not_sent(e: io::Error) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, Gone(e.to_string()))
}

/// Whether `e` is a request [`not_sent`].
pub(super) fn was_not_sent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotConnected && is_closed(e)
}

/// The connection closed (or was never usable): another endpoint may still answer.
pub(super) fn is_closed(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| {
        i.is::<quinn::ConnectionError>()
            || i.is::<quinn::WriteError>()
            || i.is::<quinn::ReadError>()
            || i.is::<quinn::ReadExactError>()
            || i.is::<Gone>()
    })
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"closed");
        self.tcp_stop.notify_one();
        for l in self.conns.lock_ok().values() {
            for c in l {
                c.conn.close(0, b"closed");
            }
        }
        // Its endpoint out of the site's directory.
        if let Some(p) = self.announced {
            self.enrollment.withdraw_endpoint(p);
        }
    }
}

pub(super) fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.max_concurrent_bidi_streams(64u32.into());
    t.max_concurrent_uni_streams(64u32.into());
    t.stream_receive_window((8u32 << 20).into());
    t.receive_window((32u32 << 20).into());
    t.keep_alive_interval(Some(KEEP_ALIVE));
    t.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().unwrap()));
    // A background transfer must never push live video aside (§E.12.5).
    t.congestion_controller_factory(Arc::new(LedbatConfig));
    Arc::new(t)
}

pub(super) async fn accept_loop(endpoint: quinn::Endpoint, ch: Weak<Channel>) {
    while let Some(incoming) = endpoint.accept().await {
        let ch = ch.clone();
        tokio::spawn(async move {
            let Ok(Ok(conn)) = tokio::time::timeout(CONNECT_TIMEOUT, incoming).await else {
                return;
            };
            if let Some(ch) = ch.upgrade() {
                ch.accepted(Wire::Quic(conn));
            }
        });
    }
}

/// A file transfer under way on a connection ([`Channel::transfer`]): counted until
/// dropped, and the connection noted as used when it ends.
pub(super) struct Transfer {
    transfers: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

impl Transfer {
    pub(super) fn new(transfers: Arc<AtomicUsize>, last_used: Arc<Mutex<Instant>>) -> Self {
        transfers.fetch_add(1, Ordering::Relaxed);
        Transfer {
            transfers,
            last_used,
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        *self.last_used.lock_ok() = Instant::now();
        self.transfers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether a connection last used at `last_used`, with `transfers` file transfers under
/// way on it, is idle: no stream opened for [`IDLE_CLOSE`] and none moving a file.
pub(super) fn is_idle(last_used: Instant, transfers: usize) -> bool {
    transfers == 0 && last_used.elapsed() >= IDLE_CLOSE
}

/// Closes connections idle for [`IDLE_CLOSE`], and those to devices a newer CRL
/// revokes (looked at every second, §E.10.6: each certificate's serial in the CRL; its
/// signature was checked as the connection came); keeps its TLS with the certificate held.
pub(super) async fn reaper(ch: Weak<Channel>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Some(ch) = ch.upgrade() else { return };
        ch.tls();
        let anchor = ch.enrollment.creds().map(|c| c.anchor.clone());
        let mut conns = ch.conns.lock_ok();
        for list in conns.values_mut() {
            list.retain_mut(|c| {
                let revoked = anchor.as_ref().is_none_or(|a| !c.cert.still_good(a));
                let idle = is_idle(*c.last_used.lock_ok(), c.transfers.load(Ordering::Relaxed));
                if revoked {
                    c.conn.close(3, b"revoked");
                } else if idle {
                    c.conn.close(0, b"idle");
                }
                !(revoked || idle || !c.conn.is_open())
            });
        }
        conns.retain(|_, l| !l.is_empty());
    }
}
