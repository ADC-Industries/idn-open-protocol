//! The device's trust connection with its site's authority (§E.10.2): the hello, a join
//! (with the passphrase, a typed code or approval), and an enrolled device's TLS session
//! (CRLs, options, the directory, its LAN certificate).

use super::*;

/// Nothing heard from the authority for this long: it is asked whether it is still there.
const ASK_AFTER: Duration = Duration::from_secs(5);

/// Whether the authority at the other end of a trust connection is still there, by what it
/// says ([`proto::PING`]). TCP alone says it late, or hardly: with a report on its way to a
/// host that vanished, each system sends it again for as long as it sees fit. An authority is
/// asked as the session starts; one that never answered may not know the question, and is left
/// to TCP.
pub(super) struct Presence {
    /// Quiet this long: asked.
    ask_after: Duration,
    /// Nothing heard for this long since it was asked: gone.
    answer_within: Duration,
    /// It has answered on this connection: its silence means something.
    answers: bool,
    heard: Instant,
    asked: Option<Instant>,
    /// How much of a message not whole yet had come.
    part: usize,
}

/// What is to be done about an authority that is quiet.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Quiet {
    Wait,
    Ask,
    Gone,
}

impl Presence {
    pub(super) fn new(ask_after: Duration, answer_within: Duration) -> Presence {
        Presence {
            ask_after,
            answer_within,
            answers: false,
            heard: Instant::now(),
            asked: None,
            part: 0,
        }
    }

    /// Something came from it, whatever it was.
    pub(super) fn heard(&mut self, now: Instant) {
        (self.heard, self.asked, self.part) = (now, None, 0);
    }

    /// It answered the question.
    pub(super) fn answered(&mut self, now: Instant) {
        self.answers = true;
        self.heard(now);
    }

    /// Nothing to read `now`, with `part` bytes there of a message not whole yet (one that is
    /// still coming, over a slow line, is a sign of life too).
    pub(super) fn quiet(&mut self, part: usize, now: Instant) -> Quiet {
        if part != self.part {
            self.heard(now);
            self.part = part;
        }
        if !self.answers {
            return Quiet::Wait;
        }
        match self.asked {
            Some(t) if now.saturating_duration_since(t) >= self.answer_within => Quiet::Gone,
            None if now.saturating_duration_since(self.heard) >= self.ask_after => {
                self.asked = Some(now);
                Quiet::Ask
            }
            _ => Quiet::Wait,
        }
    }
}

impl Enrollment {
    /// Hello and `idn_trust_ok` (§E.10.2): the CA certificate, or `None` if the server is
    /// not an authority (no answer within 2 s, §E.10.3).
    pub(super) fn hello(&self, server: SocketAddr) -> io::Result<Option<(TcpStream, Vec<u8>)>> {
        let Some((s, ca, mode)) = authority_hello(server)? else {
            return Ok(None);
        };
        *self.site_mode.lock_ok() = mode;
        Ok(Some((s, ca)))
    }

    /// The next trust message from `r` (which has a short read timeout), waiting until
    /// `deadline` if any, and giving up when the enrollment is abandoned or, with `presence`
    /// (an enrolled device's session), when the authority doesn't answer any more.
    pub(super) fn recv_while_wanted(
        &self,
        r: &mut impl std::io::Read,
        partial: &mut Vec<u8>,
        max: usize,
        deadline: Option<Instant>,
        mut presence: Option<&mut Presence>,
    ) -> io::Result<Option<crate::xml::Element>> {
        loop {
            match proto::recv_into(r, partial, max) {
                Err(e) if crate::transport::is_poll_timeout(&e) => {
                    if self.abandoned() {
                        return Err(err("enrollment no longer used"));
                    }
                    // A code typed while a join waits: that join gives way (§E.10.10).
                    if self.creds().is_none() && {
                        let typed = self.typed_code.lock_ok().clone();
                        typed.is_some() && typed != *self.code_in_use.lock_ok()
                    } {
                        return Err(io::Error::other(super::CodeTyped));
                    }
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return Err(e);
                    }
                    if let Some(p) = presence.as_deref_mut() {
                        match p.quiet(partial.len(), Instant::now()) {
                            Quiet::Wait => {}
                            Quiet::Ask => {
                                self.trust_send(&Element::new(proto::PING).to_xml());
                            }
                            Quiet::Gone => {
                                return Err(err(format!(
                                    "the Site Manager doesn't answer any more (asked {} s ago)",
                                    p.answer_within.as_secs()
                                )));
                            }
                        }
                    }
                    // The HTTPS certificate renewed, or asked for anew when the
                    // machine's names or addresses changed (§E.10.11).
                    self.lan_tick();
                }
                other => return other,
            }
        }
    }

    pub(super) fn join(&self, server: SocketAddr) -> io::Result<JoinOutcome> {
        let Some((mut s, ca_der)) = self.hello(server)? else {
            return Ok(JoinOutcome::NoAuthority);
        };
        let anchor = Anchor::new(ca_der.clone())?;
        let ca_spki = anchor.ca_der_spki()?;
        let spki = self.key.spki();
        let mut join = Element::new("idn_join")
            .with_attr("name", &self.cfg.name)
            .with_attr("kind", self.cfg.role.as_str())
            .with_attr("key", &b64(&spki));
        // A typed code (§E.10.10), where the site takes codes; used up by the answer (the
        // caller, `join_once`). A site that takes none is sent no join.
        let typed = self.typed_code.lock_ok().clone();
        *self.code_in_use.lock_ok() = typed.clone();
        let mut pake = match (typed, self.site_join_mode()) {
            (Some(code), Some(m)) if m.takes_codes() => {
                let side = crate::trust::join_code::DeviceSide::new(&code, &spki, &ca_spki);
                join = join
                    .with_attr("nd", &b64(&side.nd))
                    .with_attr("pake", &b64(&side.x));
                Some(side)
            }
            // The code is to prove the site: a join without it is the person's to ask for.
            // (It went on to approval: whoever said it takes no codes could approve the
            // device itself.)
            (Some(_), _) => return Ok(JoinOutcome::CodeNotTaken),
            _ => None,
        };
        let with_code = pake.is_some();
        // Proven by the typed code: the authority's confirmation matched.
        let mut by_code = false;
        let site_key = self.site_key();
        if let Some(site) = &site_key {
            // The passphrase proof (§E.10.4): over the name, kind and time.
            let at = idn_common::epoch::secs();
            join = join.with_attr("psk_at", &at.to_string()).with_attr(
                "psk_mac2",
                &b64(&site.join_mac2(&spki, &ca_spki, &self.cfg.name, self.cfg.role.as_str(), at)),
            );
        }
        proto::send(&mut s, &join.to_xml())?;
        // Short reads, so that a dropped enrollment is noticed; answers are due within 10 s
        // until the join is pending (the operator may take a while).
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut deadline = Some(Instant::now() + Duration::from_secs(10));
        let mut partial = Vec::new();
        let mut verified_by_psk = false;
        let mut code = None::<String>;
        loop {
            let m = self
                .recv_while_wanted(&mut s, &mut partial, proto::MAX_PLAIN, deadline, None)?
                .ok_or_else(|| err("authority closed the connection"))?;
            // 10 s for each answer, not for the whole exchange (the site saves and signs
            // between them: a busy disk took longer).
            if deadline.is_some() {
                deadline = Some(Instant::now() + Duration::from_secs(10));
            }
            match m.name.as_str() {
                // (It opens a join by approval: no answer to one with a typed code.)
                "idn_commit" if with_code => return Ok(JoinOutcome::CodeNotTaken),
                // (One per join: each commitment answered gives a new comparison code, and
                // an authority sending commitment after commitment would try codes until
                // one matched the code a real authority shows for a join of its own;
                // §E.10.4 counts on one chance in a million for each join a person sees.)
                "idn_commit" => {
                    if code.is_some() {
                        return Err(err(
                            "the authority sent a second commitment in one join: possible attack",
                        ));
                    }
                    let c = m
                        .attr("c")
                        .and_then(unb64)
                        .ok_or_else(|| err("bad commitment"))?;
                    let nd = crate::random::secure_random::<32>();
                    // Signed with this device's key: the authority asks no operator about
                    // a key its sender doesn't hold (§E.10.4).
                    let sig = self
                        .key
                        .sign(&proto::join_proof(&spki, &ca_spki, &c, &nd))?;
                    proto::send(
                        &mut s,
                        &format!(r#"<idn_nonce n="{}" sig="{}"/>"#, b64(&nd), b64(&sig)),
                    )?;
                    let r = self
                        .recv_while_wanted(&mut s, &mut partial, proto::MAX_PLAIN, deadline, None)?
                        .filter(|e| e.name == "idn_reveal")
                        .ok_or_else(|| err("expected idn_reveal"))?;
                    let na = r
                        .attr("n")
                        .and_then(unb64)
                        .ok_or_else(|| err("bad reveal"))?;
                    let na32: [u8; 32] = na
                        .as_slice()
                        .try_into()
                        .map_err(|_| err("bad reveal length"))?;
                    if !proto::same(&proto::commit(&na32), &c) {
                        return Err(err(
                            "the authority's reveal does not match its commitment: possible attack",
                        ));
                    }
                    let k = proto::code(&spki, &ca_spki, &na, &nd);
                    code = Some(k);
                }
                // The authority's runs, one per code it holds (§E.10.10).
                // (One per join: each run answered is a guess at the code, and an authority
                // sending challenge after challenge would guess on until the deadline.)
                "idn_code_challenge" => {
                    let side = pake
                        .take()
                        .ok_or_else(|| err("a code challenge unasked, or a second one"))?;
                    let side_nd = side.nd;
                    let na = m
                        .attr("na")
                        .and_then(unb64)
                        .filter(|n| n.len() == 32)
                        .ok_or_else(|| err("bad code challenge"))?;
                    let runs: Vec<(Vec<u8>, Vec<u8>)> = m
                        .children_named("run")
                        .filter_map(|r| {
                            Some((
                                r.attr("y").and_then(unb64)?,
                                r.attr("confirm").and_then(unb64)?,
                            ))
                        })
                        .collect();
                    // More runs than a site holds codes: each would be a guess at the code.
                    if runs.is_empty() || runs.len() > crate::trust::join_code::MAX_CODES {
                        return Err(err("a code challenge with too many runs: possible attack"));
                    }
                    let mine = side.check(
                        &spki,
                        &ca_spki,
                        &self.cfg.name,
                        self.cfg.role.as_str(),
                        &na,
                        &runs,
                    );
                    let mut reply = Element::new("idn_code_confirm");
                    if let Some(d) = mine {
                        // With the proof that this device holds its key (§E.10.10).
                        let sig = self
                            .key
                            .sign(&proto::join_proof(&spki, &ca_spki, &na, &side_nd))?;
                        reply = reply
                            .with_attr("confirm", &b64(&d))
                            .with_attr("sig", &b64(&sig));
                        by_code = true;
                    }
                    // The code was tried against what the authority sent, whatever
                    // becomes of the join (`join_once`).
                    self.code_tried.store(true, Ordering::Relaxed);
                    proto::send(&mut s, &reply.to_xml())?;
                }
                "idn_join_status" => match m.attr("state") {
                    Some("pending") if by_code => {
                        self.set(TrustState::CodeAccepted);
                        deadline = None; // the operator may take a while
                    }
                    Some("pending") => {
                        let code = code.clone().ok_or_else(|| err("pending without a code"))?;
                        self.set(TrustState::Pending { code });
                        deadline = None; // the operator may take a while
                    }
                    Some("wrong_code") => {
                        let left = m.attr("left").and_then(|l| l.parse().ok()).unwrap_or(0);
                        return Ok(JoinOutcome::WrongCode(left));
                    }
                    Some("code_expired") => return Ok(JoinOutcome::CodeExpired),
                    Some("code_needed") => return Ok(JoinOutcome::CodeNeeded),
                    Some("code_limited") => {
                        let secs = m.attr("retry").and_then(|l| l.parse().ok()).unwrap_or(600);
                        return Ok(JoinOutcome::CodeLimited(secs));
                    }
                    Some("approved") if by_code => {}
                    Some("approved") => {
                        if code.is_none() {
                            // Auto-approval skips the code: the authority must prove the
                            // passphrase before its CA is trusted (§E.10.4).
                            let (Some(site), Some(mac)) =
                                (&site_key, m.attr("psk_mac").and_then(unb64))
                            else {
                                return Err(err("approved without a code or passphrase proof"));
                            };
                            if !proto::same(&mac, &site.join_mac("authority", &spki, &ca_spki)) {
                                return Err(err(
                                    "the authority's passphrase proof is wrong: not trusting it",
                                ));
                            }
                            verified_by_psk = true;
                        }
                    }
                    Some("closed") => return Ok(JoinOutcome::Closed),
                    Some("denied") => return Ok(JoinOutcome::Denied),
                    other => return Err(err(format!("unexpected join state {other:?}"))),
                },
                "idn_cert" => {
                    if code.is_none() && !verified_by_psk && !by_code {
                        return Err(err("certificate before approval"));
                    }
                    let cert = m
                        .attr("cert")
                        .and_then(unb64)
                        .ok_or_else(|| err("bad certificate"))?;
                    let info = anchor.verify(&cert)?;
                    if info.fingerprint != self.key.fingerprint() {
                        return Err(err("the certificate is not for this device"));
                    }
                    // Joined by comparison code: this device's person confirms the code
                    // first (the authority's approval alone proves nothing of a rogue
                    // authority). A typed code proved the site already.
                    if !verified_by_psk && !by_code && self.confirm_codes.load(Ordering::Relaxed) {
                        let code = code.clone().unwrap_or_default();
                        *self.confirmation.0.lock_ok() = None;
                        self.set(TrustState::ConfirmCode { code });
                        let (lock, cv) = &self.confirmation;
                        let end = std::time::Instant::now() + Duration::from_secs(600);
                        let mut a = lock.lock_ok();
                        while a.is_none() && !self.stop.load(Ordering::Relaxed) {
                            let left = end.saturating_duration_since(std::time::Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            // A poisoned lock waits on.
                            a = idn_common::sync::CondvarOk::wait_timeout_ok(
                                cv,
                                a,
                                left.min(Duration::from_secs(1)),
                            )
                            .0;
                        }
                        if *a != Some(true) {
                            // The authority takes its certificate back (§E.10.4).
                            drop(a);
                            let _ = proto::send(&mut s, "<idn_join_withdraw/>");
                            return Ok(JoinOutcome::Unconfirmed);
                        }
                    }
                    // Pin the CA (verified by the code, the typed code or the passphrase
                    // proof).
                    idn_common::fsutil::write_private(&self.path("ca.crt"), &ca_der)?;
                    idn_common::fsutil::write_private(&self.path("device.crt"), &cert)?;
                    self.load_creds();
                    return Ok(JoinOutcome::Enrolled);
                }
                _ => {}
            }
        }
    }

    /// Opens an enrolled device's TLS session with its authority (§E.10.2): the hello, the
    /// site's own CA there (another site's is refused), then TLS with this device's
    /// certificate `creds`, the server's of the authority's kind. `stream`: a dedicated
    /// stream's (§SM.10.7), else the trust connection. Gives the plaintext's socket.
    pub(super) fn open_session(
        &self,
        server: SocketAddr,
        creds: &Arc<DeviceCreds>,
        stream: bool,
    ) -> io::Result<TcpStream> {
        let Some((s, ca_der)) = self.hello(server)? else {
            return Err(err("authority not answering"));
        };
        enrolled_tls(s, ca_der, creds, stream)
    }

    /// The TLS trust connection of an enrolled device: CRLs and revocation (§E.10.6).
    pub(super) fn session(&self, server: SocketAddr, creds: Arc<DeviceCreds>) -> io::Result<()> {
        let presence = Presence::new(ASK_AFTER, crate::transport::UNACKNOWLEDGED);
        self.session_while(server, creds, presence)
    }

    /// [`session`](Self::session), ended too once the authority is gone by `presence`.
    pub(super) fn session_while(
        &self,
        server: SocketAddr,
        creds: Arc<DeviceCreds>,
        mut presence: Presence,
    ) -> io::Result<()> {
        let tls = self.open_session(server, &creds, false)?;
        // (Nothing offered on this connection yet.)
        self.crl_offered.lock_ok().clear();
        // The channel directory (§E.12.2): announce and subscribe again on every
        // connection.
        *self.trust_writer.lock_ok() = tls.try_clone().ok();
        struct ClearWriter<'a>(&'a Mutex<Option<TcpStream>>);
        impl Drop for ClearWriter<'_> {
            fn drop(&mut self) {
                *self.0.lock_ok() = None;
            }
        }
        let _clear = ClearWriter(&self.trust_writer);
        // Connected once messages can go (a request made at once isn't lost).
        self.set(TrustState::Enrolled { connected: true });
        // Whether it knows the question at all: see `Presence`.
        self.trust_send(&Element::new(proto::PING).to_xml());
        if let Some(e) = self.endpoint_announcement("idn_endpoint") {
            self.trust_send(&e.to_xml());
        }
        if self.directory.lock_ok().is_some() {
            self.trust_send("<idn_directory/>");
        }
        // The certificate for the machine's HTTPS ports, if it has none or it changed.
        self.lan_session_started();
        // Inside TLS: buffered reads with a short timeout, to notice a dropped
        // enrollment.
        tls.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut rd = std::io::BufReader::new(tls.try_clone()?);
        let mut partial = Vec::new();
        presence.heard(Instant::now());
        loop {
            let next = self.recv_while_wanted(
                &mut rd,
                &mut partial,
                proto::MAX_MESSAGE,
                None,
                Some(&mut presence),
            );
            let m = match next {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(_) if self.abandoned() => break,
                Err(e) => return Err(e),
            };
            match m.name.as_str() {
                proto::PING_ANSWERED => presence.answered(Instant::now()),
                _ => presence.heard(Instant::now()),
            }
            // A membership let go (closed, or no longer held: a site switched to) acts on
            // nothing more from this connection (a revocation arriving just after a switch
            // deleted the certificate of the site switched away from, §N.43).
            if self.abandoned() {
                break;
            }
            match m.name.as_str() {
                "idn_crl" => {
                    let Some(der) = m.attr("crl").and_then(unb64) else {
                        continue;
                    };
                    // Our own serial in a signed CRL: revoked, even if the notice is lost.
                    if !self.apply_crl(&creds, &der)? {
                        return Ok(());
                    }
                    self.site_has_crl(&creds, &der);
                }
                "idn_directory_result" => self.apply_directory(&m, true),
                "idn_site_transmitters" => {
                    let l = m
                        .children_named("tx")
                        .take(1024)
                        .filter_map(|t| {
                            Some(super::SiteTx {
                                name: t.attr("name")?.to_owned(),
                                channels: t
                                    .attr("channels")
                                    .and_then(|c| c.parse().ok())
                                    .unwrap_or(2),
                                machine: t.attr("machine").unwrap_or("").to_owned(),
                                origin: crate::node::routing::AudioOrigin::from_element(t),
                            })
                        })
                        .collect();
                    self.site_txs.lock_ok().0 = l;
                }
                "idn_directory_change" => self.apply_directory(&m, false),
                "idn_lan_cert" => self.take_lan_cert(&creds, &m),
                // The site's options (§E.20.4): only a newer document replaces the one held.
                "idn_options" => self.apply_options(&m),
                // A relayed pairing's answer (idn-node.md §N.42.3).
                "idn_key_result" => self.take_key_result(&m),
                // A relayed pairing's typed code refused (it still waits).
                "idn_key_status" => self.take_key_status(&m),
                // The pairing code this relay shows (idn-node.md §N.42.3).
                "idn_pairing_code_result" => self.take_pairing_code(&m),
                "idn_node_set" => {
                    let (q, cv) = &self.node_sets;
                    let mut q = q.lock_ok();
                    if q.len() < 64 {
                        q.push_back(m.clone());
                    }
                    cv.notify_all();
                }
                "idn_revoked" => {
                    self.forget_creds();
                    self.set(TrustState::Revoked);
                    return Ok(());
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The hello to the authority at `server`: its connection, the CA certificate it says is
/// its site's (proven by nothing yet) and the site's join mode. `None`: no authority there
/// (no answer within 2 s, §E.10.3).
#[allow(clippy::type_complexity)]
fn authority_hello(
    server: SocketAddr,
) -> io::Result<Option<(TcpStream, Vec<u8>, Option<crate::trust::JoinMode>)>> {
    let mut s = trust_socket(server)?;
    // Version 2: told the site's join mode, and may join with a typed code (§E.10.10).
    proto::send(&mut s, r#"<idn_trust version="2"/>"#)?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    match proto::recv_into(&mut s, &mut Vec::new(), proto::MAX_PLAIN) {
        Ok(Some(m)) if m.name == "idn_trust_ok" => {
            let ca = m
                .attr("ca")
                .and_then(unb64)
                .ok_or_else(|| err("idn_trust_ok without a CA"))?;
            let mode = m.attr("join").and_then(crate::trust::JoinMode::parse);
            Ok(Some((s, ca, mode)))
        }
        Ok(_) => Ok(None),
        Err(e) if crate::transport::is_poll_timeout(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The TLS session of [`Enrollment::open_session`] on `s`, whose hello said `ca_der`.
/// Given back only once the handshake is over: the server then has shown a certificate of
/// the authority's kind from the CA of `creds`, and that it holds its key.
fn enrolled_tls(
    mut s: TcpStream,
    ca_der: Vec<u8>,
    creds: &Arc<DeviceCreds>,
    stream: bool,
) -> io::Result<TcpStream> {
    if Anchor::new(ca_der)?.ca_fp != creds.anchor.ca_fp {
        return Err(err(
            "this Discovery Server hosts a different site authority",
        ));
    }
    let ask = match stream {
        true => r#"<idn_starttls stream="true"/>"#,
        false => "<idn_starttls/>",
    };
    proto::send(&mut s, ask)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    match proto::recv_into(&mut s, &mut Vec::new(), proto::MAX_PLAIN)? {
        Some(m) if m.name == "idn_starttls_ok" => {}
        _ => return Err(err("authority did not accept idn_starttls")),
    }
    s.set_read_timeout(None)?;
    let conn = rustls::ClientConnection::new(
        Arc::new(creds.client_config_for(proto::TRUST_ALPN, Some("authority"))?),
        "idn-site".try_into().map_err(err)?,
    )
    .map_err(err)?;
    crate::secure::wrap(s, rustls::Connection::Client(conn))
}

/// Whether the authority of the site of `creds` answers at `server` itself: a trust
/// connection made there (as a dedicated stream's, so the site doesn't take the device for
/// online), in which the authority says the address it was reached at and those its
/// administrator named besides, one of which `server` must be, then closed. An error
/// says what answered instead, or that nothing did. For an address only heard of (a network
/// announcement anyone can send), before it is used for anything. (The handshake alone also
/// succeeded at a stranger's address that passed the bytes on to the site.)
pub fn site_answers_at(server: SocketAddr, creds: &Arc<DeviceCreds>) -> io::Result<()> {
    let Some((s, ca_der, _)) = authority_hello(server)? else {
        return Err(err("no site authority answers there"));
    };
    let mut s = enrolled_tls(s, ca_der, creds, true)?;
    proto::send(&mut s, &Element::new(proto::ADDRESS_ASKED).to_xml())?;
    let by = Instant::now() + Duration::from_secs(5);
    let said = proto::recv_by(&mut s, proto::MAX_PLAIN, by);
    let _ = s.shutdown(std::net::Shutdown::Both);
    let said = said?
        .filter(|m| m.name == proto::ADDRESS_SAID)
        .ok_or_else(|| err("the site didn't say the address it was reached at"))?;
    let at = |e: &Element| e.attr("at")?.parse::<SocketAddr>().ok();
    let is = |a: SocketAddr| proto::plain_address(a) == proto::plain_address(server);
    if !at(&said).is_some_and(is) && !said.children_named("also").filter_map(at).any(is) {
        return Err(err(format!(
            "the connection is passed on from there: the site was reached at {}; if it is \
             forwarded there, its Site Manager's IDN_DISCOVERY_PUBLIC must name the address",
            at(&said).map_or("no address".into(), |a| a.to_string())
        )));
    }
    Ok(())
}
