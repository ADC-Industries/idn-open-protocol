//! One client's connection: served (with a login, or open), its packets handled until it goes.

use super::*;
use rumqttc::v5::mqttbytes::v5::{Subscribe, Unsubscribe};
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

impl Broker {
    /// Serves one client connection (TCP, or a WebSocket's bytes) until it ends. Until it
    /// has logged in it holds one of a few places, `remote`'s and in all; with none left it is
    /// closed at once ([`refused`](Self::refused) counts them).
    pub async fn serve<T>(&self, io: T, remote: String)
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        if let Err(e) = self.client(io, false, &remote).await {
            idn_open_protocol::log::log(&format!("mqtt: client from {remote}: {e}"));
        }
    }

    /// As [`Broker::serve`], without a login needed (a Node's loopback endpoint: only
    /// this machine reaches it).
    pub async fn serve_open<T>(&self, io: T, remote: String)
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        if let Err(e) = self.client(io, true, &remote).await {
            idn_open_protocol::log::log(&format!("mqtt: client from {remote}: {e}"));
        }
    }

    pub(super) async fn client<T>(&self, io: T, open: bool, remote: &str) -> io::Result<()>
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        // (A stranger until its login: closed unread with no place left, counted and not
        // logged. Any number of them could sit out the time a CONNECT has.)
        let place = match open {
            true => None,
            false => {
                let from = idn_web::shares::from_remote(remote);
                match self.0.logging_in.take(from) {
                    Some(place) => Some(place),
                    None => return Ok(()),
                }
            }
        };
        let (mut rd, mut wr) = tokio::io::split(io);
        let mut buf = BytesMut::with_capacity(4096);
        let (first, v4) =
            tokio::time::timeout(Duration::from_secs(10), read_first(&mut rd, &mut buf))
                .await
                .map_err(|_| err("no CONNECT in time"))??;
        let Packet::Connect(c, will, login) = first else {
            return Err(err("the first packet wasn't CONNECT"));
        };
        self.log_in(&mut wr, v4, open, &login, remote).await?;
        drop(place);
        let mut client_id = c.client_id.clone();
        let assigned = client_id.is_empty();
        check_client_id(&mut wr, v4, &client_id, assigned, c.clean_start).await?;
        if assigned {
            client_id = format!("auto-{}", idn_open_protocol::random::token_hex(8));
        }
        let (asked_expiry, expiry_s, recv_max, max_packet) = limits(&c);
        let keep_alive = c.keep_alive;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn = self
            .0
            .next_conn
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let user = login.as_ref().map(|l| l.username.clone()).filter(|_| !open);
        let taken = self.take_session(
            &client_id,
            c.clean_start,
            conn,
            &tx,
            &queued,
            &user,
            expiry_s,
        );
        let Some((session_present, keep_while_on)) = taken else {
            let _ = write_packet(&mut wr, v4, &refused(ConnectReturnCode::NotAuthorized)).await;
            return Err(err(
                "refused: that client id's session is another login's (or an open client's)",
            ));
        };
        // Saved and told: an error here (the client gone at once, a full disk) still ends
        // in the clean-up below, not with its live entry and session left for good (bug
        // review 3).
        let mut saved = true;
        let setup: io::Result<()> = async {
            // A clean start forgets what was kept. A session that ends with the connection
            // and had nothing kept goes on without the store; any other is told to try
            // again later.
            if let Err(e) = self.save_session(&client_id, !session_present)
                && (session_present || expiry_s > 0)
            {
                saved = false;
                let _ = write_packet(&mut wr, v4, &refused(ConnectReturnCode::ServerBusy)).await;
                return Err(e);
            }
            write_packet(
                &mut wr,
                v4,
                &accepted(
                    session_present,
                    expiry_s,
                    asked_expiry,
                    assigned,
                    &client_id,
                ),
            )
            .await?;
            Ok(())
        }
        .await;
        let persistent = expiry_s > 0 || keep_while_on;
        let mut conn_state = Conn {
            client_id: &client_id,
            conn,
            v4,
            tx: &tx,
            queued: &queued,
            recv_max,
            max_packet,
            persistent,
            inflight: BTreeMap::new(),
            next_pkid: 1,
            sent_upto: 0,
            waiting: std::collections::VecDeque::new(),
            done_with: Vec::new(),
        };
        let c = &mut conn_state;
        let mut will = will;
        let mut last_heard = tokio::time::Instant::now();
        let limit = if keep_alive > 0 {
            Duration::from_millis(keep_alive as u64 * 1500)
        } else {
            Duration::from_secs(3600 * 24 * 365)
        };
        // Stored messages from before (a returning session) go out first.
        let _ = tx.send(Out::Queued);
        let result: io::Result<bool> = if let Err(e) = setup {
            will = None;
            Err(e)
        } else {
            loop {
                let deadline = last_heard + limit;
                // PUBACKs already here go first, so that they are taken together.
                let acks = puback_next(&buf);
                tokio::select! {
                    p = read_packet(&mut rd, &mut buf, v4) => {
                        let p = match p { Ok(p) => p, Err(e) => break Err(e) };
                        last_heard = tokio::time::Instant::now();
                        let end = self.on_packet(c, &mut wr, p, &mut will).await;
                        if let Some(end) = end {
                            break end;
                        }
                        // PUBACKs that came together leave the queue in one write (a
                        // commit syncs the disk; one was made for each).
                        if !c.done_with.is_empty() && !puback_next(&buf) {
                            self.forget_done(c);
                        }
                    }
                    out = rx.recv(), if !acks => {
                        let Some(out) = out else { break Ok(false) };
                        let end = self.on_out(c, &mut wr, out, &mut will).await;
                        if let Some(end) = end {
                            break end;
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        let _ = write_packet(&mut wr, v4, &disconnect(DisconnectReasonCode::KeepAliveTimeout)).await;
                        break Ok(false);
                    }
                }
            }
        };
        self.forget_done(c);
        let _ = wr.shutdown().await;
        // Gone: the will (an end without DISCONNECT), the session kept or forgotten.
        self.publish_will(will, &result, &client_id);
        if !saved && !session_present {
            // Refused: the new session it asked for isn't kept (its next connection finds
            // none, and forgets what the store still has of the one before).
            let mut st = self.0.state.lock_ok();
            if st.live.get(&client_id).is_some_and(|l| l.conn == conn)
                && let Some(s) = st.sessions.get_mut(&client_id)
            {
                s.expiry_s = 0;
            }
        }
        // (A kept session whose client was refused stays as it was.)
        if !self.end_session(&client_id, conn, keep_while_on && saved, expiry_s) {
            // Taken over: the new connection owns the session.
            return result.map(|_| ());
        }
        let left = self.save_session(&client_id, false);
        let result = result.map(|_| ());
        // (Not saved: logged there, once an outage.)
        if persistent {
            left?;
        }
        result
    }

    /// The client's login checked (none needed when `open`): refused when it fails.
    async fn log_in<W: AsyncWrite + Unpin>(
        &self,
        wr: &mut W,
        v4: bool,
        open: bool,
        login: &Option<rumqttc::v5::mqttbytes::v5::Login>,
        remote: &str,
    ) -> io::Result<()> {
        let checked = match login {
            _ if open => Ok(()),
            Some(l) => self.login(&l.username, &l.password, remote).await,
            None => Err(ConnectReturnCode::BadUserNamePassword),
        };
        let Err(code) = checked else {
            return Ok(());
        };
        let _ = write_packet(wr, v4, &refused(code)).await;
        Err(err(if code == ConnectReturnCode::ServerBusy {
            "refused: too many logins at once"
        } else {
            "refused: bad user name or password"
        }))
    }

    /// The client's session taken (made, or a kept one taken up again) and its live
    /// entry set (a connection with the same id kicked): whether a session was present
    /// and is kept only while it is on. `None`: another login's, refused.
    #[allow(clippy::too_many_arguments)]
    fn take_session(
        &self,
        client_id: &str,
        clean_start: bool,
        conn: u64,
        tx: &mpsc::UnboundedSender<Out>,
        queued: &Arc<AtomicUsize>,
        user: &Option<String>,
        expiry_s: u32,
    ) -> Option<(bool, bool)> {
        self.0.unstored.lock_ok().forget_will(client_id);
        let mut st = self.0.state.lock_ok();
        // Another login's session (live or kept): refused, not taken over. A session
        // made without a login (the loopback endpoint) is the open clients' alone: a
        // login taking it would become its owner and lock the local client out. Checked
        // under the same lock as the take-over, so two connects with the same client id
        // can't both find it unowned.
        let owner = st.sessions.get(client_id).map(|s| s.user.clone());
        if !may_take(owner.as_ref(), user.as_ref()) {
            return None;
        }
        if let Some(old) = st.live.insert(
            client_id.to_owned(),
            Live {
                tx: tx.clone(),
                conn,
                queued: queued.clone(),
            },
        ) {
            let _ = old.tx.send(Out::Kick);
        }
        let present = !clean_start && st.sessions.get(client_id).is_some_and(|s| !s.fresh);
        if !present {
            let new = SessionRec {
                fresh: true,
                ..Default::default()
            };
            st.sessions.insert(client_id.to_owned(), new);
        }
        let s = st.sessions.get_mut(client_id).unwrap();
        // A kept session taken up again with no expiry: what was kept for it is
        // delivered on this connection, and forgotten when it ends (it was dropped at
        // once, undelivered).
        let keep_while_on = present && s.expiry_s > 0 && expiry_s == 0;
        if !keep_while_on {
            s.expiry_s = expiry_s;
        }
        s.gone_ms = None;
        if s.user.is_none() {
            s.user = user.clone();
        }
        Some((present, keep_while_on))
    }

    /// A packet from the client handled: `Some` to end the connection with it.
    async fn on_packet<W: AsyncWrite + Unpin>(
        &self,
        c: &mut Conn<'_>,
        wr: &mut W,
        p: Packet,
        will: &mut Option<rumqttc::v5::mqttbytes::v5::LastWill>,
    ) -> End {
        let v4 = c.v4;
        match p {
            Packet::Publish(p) => self.on_publish(c, wr, p).await,
            Packet::Subscribe(s) => self.on_subscribe(c, wr, s).await,
            Packet::Unsubscribe(u) => self.on_unsubscribe(c, wr, u).await,
            Packet::PubAck(a) => self.on_puback(c, wr, a.pkid).await,
            Packet::PingReq(_) => write_packet(wr, v4, &Packet::PingResp(PingResp))
                .await
                .err()
                .map(Err),
            Packet::Disconnect(d) => {
                // A normal end: no will. Any other reason (0x04 "with will",
                // an error) publishes it (it was skipped for every DISCONNECT).
                let normal = self.on_disconnect(c, d);
                if normal {
                    *will = None;
                }
                Some(Ok(normal))
            }
            _ => {
                let _ =
                    write_packet(wr, v4, &disconnect(DisconnectReasonCode::ProtocolError)).await;
                Some(Ok(false))
            }
        }
    }

    /// What the broker has for the connection handled: `Some` to end it with it.
    async fn on_out<W: AsyncWrite + Unpin>(
        &self,
        c: &mut Conn<'_>,
        wr: &mut W,
        out: Out,
        will: &mut Option<rumqttc::v5::mqttbytes::v5::LastWill>,
    ) -> End {
        let v4 = c.v4;
        match out {
            Out::Kick => {
                let _ =
                    write_packet(wr, v4, &disconnect(DisconnectReasonCode::SessionTakenOver)).await;
                *will = None;
                Some(Ok(true))
            }
            Out::Shutdown => {
                let _ = write_packet(
                    wr,
                    v4,
                    &disconnect(DisconnectReasonCode::ServerShuttingDown),
                )
                .await;
                Some(Ok(false))
            }
            Out::Behind => {
                let _ =
                    write_packet(wr, v4, &disconnect(DisconnectReasonCode::QuotaExceeded)).await;
                Some(Ok(false))
            }
            Out::LoginGone => {
                let _ =
                    write_packet(wr, v4, &disconnect(DisconnectReasonCode::NotAuthorized)).await;
                Some(Ok(false))
            }
            Out::Deliver(m) => deliver(c, wr, m).await,
            Out::Queued => self.send_queued(c, wr).await,
        }
    }

    /// The will of a client gone without DISCONNECT (or the will kept by it) published,
    /// unless the end was without it.
    fn publish_will(
        &self,
        will: Option<rumqttc::v5::mqttbytes::v5::LastWill>,
        result: &io::Result<bool>,
        client_id: &str,
    ) {
        if let Some(w) = will.filter(|_| !matches!(result, Ok(true))) {
            let topic = String::from_utf8_lossy(&w.topic).into_owned();
            if self.client_may_publish(&topic) {
                let m = Msg::new(&topic, w.message.clone(), (w.qos as u8).min(1), w.retain);
                // On a Node's local broker the will goes up the link as any publish does
                // (it reached local subscribers only). Not on the site's:
                // a will isn't a command.
                if self.0.role == Role::Local {
                    let _ = self.hook(&m);
                }
                // (Nobody sends it again.)
                let _ = self.route(&m, Some(client_id), Take::Once);
            }
        }
    }

    /// The connection's live entry and session ended: the session kept (until it
    /// expires) or forgotten. `false`: taken over, the new connection's now.
    fn end_session(&self, client_id: &str, conn: u64, keep_while_on: bool, expiry_s: u32) -> bool {
        let mut st = self.0.state.lock_ok();
        if st.live.get(client_id).is_some_and(|l| l.conn == conn) {
            st.live.remove(client_id);
            if keep_while_on && let Some(s) = st.sessions.get_mut(client_id) {
                s.expiry_s = expiry_s;
            }
            match st.sessions.get_mut(client_id) {
                Some(s) if s.expiry_s > 0 => s.gone_ms = Some(now_ms()),
                _ => {
                    st.sessions.remove(client_id);
                }
            }
            true
        } else {
            false
        }
    }
}

/// The client id checked: refused when none is given for a session to keep, with a NUL in
/// it, or when it is too long.
async fn check_client_id<W: AsyncWrite + Unpin>(
    wr: &mut W,
    v4: bool,
    client_id: &str,
    assigned: bool,
    clean_start: bool,
) -> io::Result<()> {
    // 3.1.1: no id and a session to keep is refused (MQTT-3.1.3-8): the client is never
    // told the id made for it, and each reconnect left another session behind.
    if assigned && v4 && !clean_start {
        let _ = write_packet(
            wr,
            v4,
            &refused(ConnectReturnCode::ClientIdentifierNotValid),
        )
        .await;
        return Err(err("refused: no client id for a persistent session"));
    }
    // A NUL in the id would let its stored queue's key range ([`queue_key`]: id, 0,
    // sequence) take in another client's; MQTT strings may not hold one anyway. One too
    // long for a key had its session saved and none of its messages: each it was to get
    // was stored for nobody.
    if !client_id_ok(client_id) {
        let _ = write_packet(
            wr,
            v4,
            &refused(ConnectReturnCode::ClientIdentifierNotValid),
        )
        .await;
        return Err(err(format!(
            "refused: a NUL in the client id, or more than {CLIENT_ID_MOST} bytes"
        )));
    }
    Ok(())
}

/// What the client's CONNECT asks for, within the broker's limits: the session expiry
/// asked and given, its window and the largest packet it takes.
fn limits(c: &rumqttc::v5::mqttbytes::v5::Connect) -> (u32, u32, u16, Option<u32>) {
    let props = c.properties.clone().unwrap_or_default();
    let asked_expiry = props.session_expiry_interval.unwrap_or(0);
    let expiry_s = asked_expiry.min(MAX_SESSION_EXPIRY);
    let recv_max = props
        .receive_maximum
        .unwrap_or(u16::MAX)
        .clamp(1, IN_FLIGHT);
    // The largest packet the client takes (MQTT 5; 0 isn't a size, so taken as unset).
    let max_packet = props.max_packet_size.filter(|&n| n > 0);
    (asked_expiry, expiry_s, recv_max, max_packet)
}

/// The CONNACK refusing a connection with `code`.
fn refused(code: ConnectReturnCode) -> Packet {
    Packet::ConnAck(ConnAck {
        session_present: false,
        code,
        properties: None,
    })
}

/// The CONNACK accepting a connection: its session's expiry where less than asked
/// (`asked_expiry`), the client id made for it (`assigned`), what this broker takes.
fn accepted(
    session_present: bool,
    expiry_s: u32,
    asked_expiry: u32,
    assigned: bool,
    client_id: &str,
) -> Packet {
    Packet::ConnAck(ConnAck {
        session_present,
        code: ConnectReturnCode::Success,
        properties: Some(ConnAckProperties {
            // (Told when less than asked for, as MQTT 5 has it.)
            session_expiry_interval: (expiry_s != asked_expiry).then_some(expiry_s),
            receive_max: Some(IN_FLIGHT),
            max_qos: Some(1),
            retain_available: Some(1),
            max_packet_size: Some(MAX_PACKET),
            assigned_client_identifier: assigned.then(|| client_id.to_owned()),
            topic_alias_max: Some(0),
            reason_string: None,
            user_properties: Vec::new(),
            wildcard_subscription_available: Some(1),
            subscription_identifiers_available: Some(0),
            shared_subscription_available: Some(0),
            server_keep_alive: None,
            response_information: None,
            server_reference: None,
            authentication_method: None,
            authentication_data: None,
        }),
    })
}

/// One connection's delivery state, kept across its packets.
struct Conn<'c> {
    client_id: &'c str,
    /// Its number ([`Live::conn`]): the session is its own while the live entry is this.
    conn: u64,
    v4: bool,
    /// The connection's own channel (retained messages after a SUBSCRIBE go through it).
    tx: &'c mpsc::UnboundedSender<Out>,
    /// Bytes handed to the connection and not yet written.
    queued: &'c AtomicUsize,
    /// The client's window: QoS 1 messages in flight at once.
    recv_max: u16,
    /// The largest packet the client takes (its Maximum Packet Size), if it said.
    max_packet: Option<u32>,
    /// Whether the session outlives the connection (its messages stored).
    persistent: bool,
    /// In flight to the client: packet id → the stored message's sequence (0: not
    /// stored).
    inflight: BTreeMap<u16, u64>,
    next_pkid: u16,
    /// The last stored message sent.
    sent_upto: u64,
    /// QoS 1 messages (not stored) waiting for room in the client's window.
    waiting: VecDeque<Msg>,
    /// Stored messages acknowledged, or skipped, and still in the stored queue: taken out
    /// before anything more is waited for ([`Broker::forget_done`]).
    done_with: Vec<u64>,
}

impl Conn<'_> {
    /// Takes a message's bytes off the count of those not yet written.
    fn done(&self, m: &Msg) {
        self.queued
            .fetch_sub(m.cost().min(self.queued.load(Relaxed)), Relaxed);
    }

    /// Whether `m` as a PUBLISH is larger than the client takes: MQTT 5 has the server
    /// drop it unsent, as if it had been sent (MQTT-3.1.2-25). Sent anyway, the client
    /// disconnected, and a stored one went first again at each reconnect.
    fn too_large(&self, m: &Msg) -> bool {
        self.max_packet.is_some_and(|max| {
            let pkid = if m.qos >= 1 { 1 } else { 0 };
            Packet::Publish(m.to_publish(pkid, false)).size() > max as usize
        })
    }
}

/// A step's result: `None` to go on, `Some` to end the connection with it (`Ok(true)`:
/// ended without the will).
type End = Option<io::Result<bool>>;

/// The connection's session taken over by another before its kick was read: ended as the
/// kick ends it, without the will.
async fn taken_over(v4: bool, wr: &mut (impl AsyncWrite + Unpin)) -> End {
    let _ = write_packet(wr, v4, &disconnect(DisconnectReasonCode::SessionTakenOver)).await;
    Some(Ok(true))
}

impl Broker {
    /// A PUBLISH from the client: checked, handed on, and (QoS 1) acknowledged.
    async fn on_publish<W: AsyncWrite + Unpin>(
        &self,
        c: &mut Conn<'_>,
        wr: &mut W,
        p: Publish,
    ) -> End {
        if p.qos == QoS::ExactlyOnce {
            let _ =
                write_packet(wr, c.v4, &disconnect(DisconnectReasonCode::QoSNotSupported)).await;
            return Some(Ok(false));
        }
        let m = match Msg::from_publish(&p) {
            Ok(m) => m,
            Err(e) => return Some(Err(e)),
        };
        let allowed = self.client_may_publish(&m.topic);
        let resent = allowed
            && p.qos == QoS::AtLeastOnce
            && self
                .0
                .state
                .lock_ok()
                .seen_before(c.client_id, p.pkid, &m, p.dup);
        let reason = if !allowed {
            PubAckReason::NotAuthorized
        } else if resent {
            PubAckReason::Success
        } else {
            // Stored first, then handed to the program: a message not stored is sent again
            // by the client, and would have been acted on twice.
            let routed = self.route(&m, Some(c.client_id), Take::Whole);
            let full = routed.as_ref().is_err_and(is_retained_full);
            let too_long = routed.as_ref().is_err_and(|e| code_of(e) == Code::TooLarge);
            let routed = routed.is_ok();
            let kept = if routed { self.hook(&m) } else { None };
            // A command (or a message going down to a machine, or a local one going up)
            // acked once it is kept; not kept (or not in 10 s): an error, and a resend isn't
            // taken as a copy.
            let kept = match kept {
                Some(rx) => tokio::time::timeout(Duration::from_secs(10), rx)
                    .await
                    .is_ok_and(|r| r.unwrap_or(true)),
                None => true,
            };
            if routed && kept {
                if p.qos == QoS::AtLeastOnce {
                    self.0.state.lock_ok().taken(c.client_id, p.pkid, &m);
                }
                PubAckReason::Success
            } else if full {
                PubAckReason::QuotaExceeded
            } else if too_long {
                PubAckReason::TopicNameInvalid
            } else {
                PubAckReason::UnspecifiedError
            }
        };
        // 3.1.1 has no failure PUBACK: its plain one told the client a message not kept
        // was delivered, and the client dropped it. The connection is closed instead,
        // unacknowledged, so the client sends it again. No will: the
        // client hasn't gone. A topic the client may not publish to is still acknowledged
        // (MQTT-3.3.5-2 allows either): it is refused every time, so closing would have
        // the client reconnect and resend it for ever. One past the retained messages'
        // limit, or with a topic too long to retain, the same way (the log says it).
        if p.qos == QoS::AtLeastOnce && c.v4 && reason == PubAckReason::UnspecifiedError {
            return Some(Ok(true));
        }
        if p.qos == QoS::AtLeastOnce
            && let Err(e) = write_packet(
                wr,
                c.v4,
                &Packet::PubAck(PubAck {
                    pkid: p.pkid,
                    reason,
                    properties: None,
                }),
            )
            .await
        {
            return Some(Err(e));
        }
        None
    }

    /// A SUBSCRIBE: the session's filters set, acknowledged, and the retained messages
    /// its filters ask for queued. For a session to keep, refused when it can't be saved:
    /// the subscription would be gone with the broker's next start.
    async fn on_subscribe<W: AsyncWrite + Unpin>(
        &self,
        c: &mut Conn<'_>,
        wr: &mut W,
        s: Subscribe,
    ) -> End {
        let mut codes = Vec::new();
        let mut send_retained = Vec::new();
        let before;
        let mut gone = false;
        'mine: {
            let mut st = self.0.state.lock_ok();
            // Taken over, its kick not read yet: the session is the new connection's (or
            // gone with it), not changed nor made again from here.
            if !st.live.get(c.client_id).is_some_and(|l| l.conn == c.conn) {
                gone = true;
                before = Vec::new();
                break 'mine;
            }
            let sess = st.sessions.entry(c.client_id.to_owned()).or_default();
            before = sess.subs.clone();
            for f in &s.filters {
                if !mb::valid_filter(&f.path) {
                    codes.push(SubscribeReasonCode::TopicFilterInvalid);
                    continue;
                }
                if f.path.starts_with("$share/") {
                    codes.push(SubscribeReasonCode::SharedSubscriptionsNotSupported);
                    continue;
                }
                let qos = (f.qos as u8).min(1);
                let new = !sess.subs.iter().any(|x| x.filter == f.path);
                if new && sess.subs.len() >= MAX_SUBS {
                    codes.push(SubscribeReasonCode::QuotaExceeded);
                    continue;
                }
                sess.subs.retain(|x| x.filter != f.path);
                sess.subs.push(Sub {
                    filter: f.path.clone(),
                    qos,
                    nolocal: f.nolocal,
                    rap: f.preserve_retain,
                });
                codes.push(SubscribeReasonCode::Success(if qos == 1 {
                    QoS::AtLeastOnce
                } else {
                    QoS::AtMostOnce
                }));
                let rule_sends = match f.retain_forward_rule {
                    RetainForwardRule::OnEverySubscribe => true,
                    RetainForwardRule::OnNewSubscribe => new,
                    RetainForwardRule::Never => false,
                };
                if rule_sends {
                    send_retained.push((f.path.clone(), qos));
                }
            }
        }
        if gone {
            return taken_over(c.v4, wr).await;
        }
        // Each filter's retained messages once a packet, read before it is acknowledged (one
        // told that it has them all would wait for the rest for good), counted as any
        // delivery is: past MAX_BEHIND the client is too far behind (one SUBSCRIBE naming
        // `#` a thousand times copied the whole retained store a thousand times).
        let unsaved = self.save_session(c.client_id, false).is_err() && c.persistent;
        let read = match unsaved {
            true => Ok((Vec::new(), false)),
            false => self.retained_for(send_retained),
        };
        let unread = read.is_err();
        let refused = unsaved || unread;
        if refused {
            // As it was before, so that what the client is told is so.
            if !self.put_subs_back(c, before) {
                return taken_over(c.v4, wr).await;
            }
            if unread {
                let _ = self.save_session(c.client_id, false);
                // (A 3.1.1 client may take a refused filter as final: it connects and asks
                // again instead. No will: it hasn't gone.)
                if c.v4 {
                    return Some(Ok(true));
                }
            }
            for code in &mut codes {
                if matches!(code, SubscribeReasonCode::Success(_)) {
                    *code = SubscribeReasonCode::Unspecified;
                }
            }
        }
        if let Err(e) = write_packet(
            wr,
            c.v4,
            &Packet::SubAck(SubAck {
                pkid: s.pkid,
                return_codes: codes,
                properties: None,
            }),
        )
        .await
        {
            return Some(Err(e));
        }
        if refused {
            return None;
        }
        let (retained, mut behind) = read.unwrap_or_default();
        for m in retained {
            let n = m.cost();
            if c.queued.fetch_add(n, Relaxed) + n > MAX_BEHIND {
                behind = true;
                break;
            }
            let _ = c.tx.send(Out::Deliver(m));
        }
        if behind {
            let _ = write_packet(wr, c.v4, &disconnect(DisconnectReasonCode::QuotaExceeded)).await;
            return Some(Ok(false));
        }
        let _ = self.0.hooks.send(Hook::Subscribed);
        None
    }

    /// The retained messages of `filters` (each with its subscription's QoS), and whether
    /// there are more than a client may be behind (read no further then).
    fn retained_for(&self, filters: Vec<(String, u8)>) -> io::Result<(Vec<Msg>, bool)> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut cost = 0usize;
        for (filter, qos) in filters {
            if !seen.insert(filter.clone()) {
                continue;
            }
            for mut m in self.retained(&filter, MAX_BEHIND.saturating_sub(cost))? {
                m.qos = m.qos.min(qos);
                m.retain = true;
                cost += m.cost();
                out.push(m);
            }
            if cost > MAX_BEHIND {
                return Ok((out, true));
            }
        }
        Ok((out, false))
    }

    /// The connection's session given `subs` again. `false`: taken over meanwhile, left
    /// alone.
    fn put_subs_back(&self, c: &Conn<'_>, subs: Vec<Sub>) -> bool {
        let mut st = self.0.state.lock_ok();
        if !st.live.get(c.client_id).is_some_and(|l| l.conn == c.conn) {
            return false;
        }
        if let Some(s) = st.sessions.get_mut(c.client_id) {
            s.subs = subs;
        }
        true
    }

    /// An UNSUBSCRIBE: the filters taken off the session, and acknowledged.
    async fn on_unsubscribe<W: AsyncWrite + Unpin>(
        &self,
        c: &mut Conn<'_>,
        wr: &mut W,
        u: Unsubscribe,
    ) -> End {
        let mut reasons = Vec::new();
        let mut gone = false;
        'mine: {
            let mut st = self.0.state.lock_ok();
            // (Taken over: as for a SUBSCRIBE.)
            if !st.live.get(c.client_id).is_some_and(|l| l.conn == c.conn) {
                gone = true;
                break 'mine;
            }
            let sess = st.sessions.entry(c.client_id.to_owned()).or_default();
            for f in &u.filters {
                let had = sess.subs.iter().any(|x| &x.filter == f);
                sess.subs.retain(|x| &x.filter != f);
                reasons.push(if had {
                    UnsubAckReason::Success
                } else {
                    UnsubAckReason::NoSubscriptionExisted
                });
            }
        }
        if gone {
            return taken_over(c.v4, wr).await;
        }
        // (Not saved: logged there. The filters are off all the same, and the session's next
        // save, at the latest as this connection ends, says so.)
        let _ = self.save_session(c.client_id, false);
        if let Err(e) = write_packet(
            wr,
            c.v4,
            &Packet::UnsubAck(UnsubAck {
                pkid: u.pkid,
                reasons,
                properties: None,
            }),
        )
        .await
        {
            return Some(Err(e));
        }
        None
    }

    /// Takes the stored messages the connection is done with out of the queue. One that
    /// can't be is sent again to the client's next connection.
    fn forget_done(&self, c: &mut Conn<'_>) {
        let _ = self.unqueue(c.client_id, c.conn, &c.done_with);
        c.done_with.clear();
    }

    /// A PUBACK from the client: its message done (when stored, to be unqueued), then the
    /// held ones sent as the window allows, and the stored queue asked for more.
    async fn on_puback<W: AsyncWrite + Unpin>(
        &self,
        c: &mut Conn<'_>,
        wr: &mut W,
        pkid: u16,
    ) -> End {
        if let Some(seq) = c.inflight.remove(&pkid)
            && seq > 0
        {
            c.done_with.push(seq);
        }
        // The held ones first, in order, as the window allows (sent here: through the
        // channel, newer messages already in it would go before them).
        while c.inflight.len() < c.recv_max as usize {
            let Some(m) = c.waiting.pop_front() else {
                break;
            };
            c.done(&m);
            if m.expired() || c.too_large(&m) {
                continue;
            }
            let id = take_pkid(&mut c.next_pkid, &c.inflight);
            c.inflight.insert(id, 0);
            if let Err(e) = write_packet(wr, c.v4, &Packet::Publish(m.to_publish(id, false))).await
            {
                return Some(Err(e));
            }
        }
        let _ = c.tx.send(Out::Queued);
        None
    }

    /// A DISCONNECT: a new session expiry taken (for a lasting session). Returns whether
    /// it was a normal end (no will).
    fn on_disconnect(&self, c: &Conn<'_>, d: Disconnect) -> bool {
        let normal = d.reason_code == DisconnectReasonCode::NormalDisconnection;
        // (Not for a session that began with expiry 0: MQTT 5 makes that a protocol error,
        // and a clean session made lasting here kept up to 10 000 messages for a week, each
        // time.)
        if let Some(e) = d.properties.and_then(|p| p.session_expiry_interval)
            && c.persistent
        {
            let mut st = self.0.state.lock_ok();
            // (Taken over, its kick not read yet: the session is the new connection's. A
            // client back before its old connection's DISCONNECT was read had its session
            // end with the new one, and lost what waited in it.)
            if st.live.get(c.client_id).is_some_and(|l| l.conn == c.conn)
                && let Some(s) = st.sessions.get_mut(c.client_id)
            {
                s.expiry_s = e.min(MAX_SESSION_EXPIRY);
            }
        }
        normal
    }

    /// The next stored messages, as many as the client's window has room for. Read until
    /// the window is full or the queue is at its end: a batch that had all expired put
    /// nothing in flight, so no PUBACK asked for the rest.
    async fn send_queued<W: AsyncWrite + Unpin>(&self, c: &mut Conn<'_>, wr: &mut W) -> End {
        if !c.persistent {
            return None;
        }
        loop {
            let room = (c.recv_max as usize).saturating_sub(c.inflight.len());
            if room == 0 {
                return None;
            }
            let batch = match self.queued(c.client_id, c.sent_upto, room) {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            let at_end = batch.len() < room;
            for (seq, m) in batch {
                c.sent_upto = seq;
                if m.expired() || c.too_large(&m) {
                    c.done_with.push(seq);
                    continue;
                }
                self.forget_done(c);
                let id = take_pkid(&mut c.next_pkid, &c.inflight);
                c.inflight.insert(id, seq);
                let p = Packet::Publish(m.to_publish(id, false));
                if let Err(e) = write_packet(wr, c.v4, &p).await {
                    return Some(Err(e));
                }
            }
            self.forget_done(c);
            if at_end {
                return None;
            }
        }
    }
}

/// A message for the client (not stored): sent now, or (QoS 1, the window full or others
/// already held) held until a PUBACK makes room.
async fn deliver<W: AsyncWrite + Unpin>(c: &mut Conn<'_>, wr: &mut W, m: Msg) -> End {
    // (Its bytes stay counted while it waits for room in the client's window: a client
    // that never acknowledged held up to 10 000 messages of any size past MAX_BEHIND; bug
    // review 3.)
    if m.expired() || c.too_large(&m) {
        c.done(&m);
        return None;
    }
    let pkid = if m.qos >= 1 {
        // Behind any already held: one topic's messages stay in order.
        if c.inflight.len() >= c.recv_max as usize || !c.waiting.is_empty() {
            // Over the client's window: later (a bounded wait; a client this far behind
            // loses the oldest).
            if c.waiting.len() >= 10_000
                && let Some(old) = c.waiting.pop_front()
            {
                c.done(&old);
            }
            c.waiting.push_back(m);
            return None;
        }
        let id = take_pkid(&mut c.next_pkid, &c.inflight);
        c.inflight.insert(id, 0);
        id
    } else {
        0
    };
    c.done(&m);
    if let Err(e) = write_packet(wr, c.v4, &Packet::Publish(m.to_publish(pkid, false))).await {
        return Some(Err(e));
    }
    None
}

/// Whether a client id may be used: no NUL in it (it ends the id in a queue key), and no
/// longer than a queue key takes.
pub(super) fn client_id_ok(id: &str) -> bool {
    !id.contains('\0') && id.len() <= CLIENT_ID_MOST
}

/// Whether a client logged in as `user` (`None`: an open client) may take a session
/// whose owner is `owner` (`None`: no session yet; `Some(None)`: one made by an open
/// client). Only its own kind and login may.
pub(super) fn may_take(owner: Option<&Option<String>>, user: Option<&String>) -> bool {
    match owner {
        None => true,
        Some(o) => o.as_ref() == user,
    }
}
