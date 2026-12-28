//! The authority's trust connections (§E.10.2): the hello, and devices joining (the
//! code compared, the passphrase, a typed join code, the operator's answer).

use super::*;
use idn_open_protocol::access::limits::address_key;
use idn_open_protocol::trust::codes::{ADDRESS_WINDOW, AddressFails};
use std::net::SocketAddr;

/// Wrong passphrase proofs from all addresses together in [`ADDRESS_WINDOW`], at most: a
/// guess spread over many addresses. Far above what one address may have, as reaching it
/// has every device join by code or approval meanwhile.
pub(super) const MAX_WRONG_PROOFS: usize = 1000;

/// The wrong passphrase proofs of the last [`ADDRESS_WINDOW`], by address (at most
/// [`ADDRESS_FAILS`](idn_open_protocol::trust::codes::ADDRESS_FAILS)) and in all: apart from
/// the wrong codes, so that neither uses up the other's tries.
pub(super) struct ProofFails {
    each: AddressFails,
    /// Every one of them under one address ([`EVERYWHERE`]).
    all: AddressFails,
}

/// What [`ProofFails::all`] counts under.
const EVERYWHERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);

impl Default for ProofFails {
    fn default() -> ProofFails {
        ProofFails {
            each: AddressFails::default(),
            all: AddressFails::with_limits(MAX_WRONG_PROOFS, ADDRESS_WINDOW),
        }
    }
}

impl ProofFails {
    /// Whether a proof from `addr` isn't looked at now (`now`: Unix seconds).
    pub(super) fn limited(&mut self, addr: Option<IpAddr>, now: u64) -> bool {
        self.each.limited(addr, now).is_some() || self.all.limited(Some(EVERYWHERE), now).is_some()
    }

    /// A wrong proof from `addr`.
    pub(super) fn note(&mut self, addr: Option<IpAddr>, now: u64) {
        self.each.note(addr, now);
        self.all.note(Some(EVERYWHERE), now);
    }
}

/// What a site gateway vouches for of a connection it relays (§E.10.10).
struct Vouch {
    /// Where the connection came from.
    from: IpAddr,
    /// The gateway's own address it was made to.
    to: SocketAddr,
    /// When (Unix seconds), by the gateway's clock.
    at: u64,
    /// The gateway's fingerprint, and its signature.
    by: String,
    sig: Vec<u8>,
}

/// How an approved join came to be ([`Authority::finish_join`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum How {
    /// By the site's passphrase alone.
    Passphrase,
    /// By a typed code alone.
    Code,
    /// An operator was asked: the request's id.
    Asked(u64),
}

impl Authority {
    /// Serves one trust connection whose `<idn_trust>` hello has been read (§E.10.2)
    /// (tests).
    #[cfg(test)]
    pub(crate) fn serve(&self, s: TcpStream) {
        self.serve_hello(s, r#"<idn_trust version="2"/>"#)
    }

    /// A trust connection relayed over a machine link (idn-node.md §N.14.2): `s` carries
    /// it on, its hello `first` (its text) already read. The address a remote site's link
    /// end vouches for in the hello stands in for the loopback one (§E.10.10).
    pub fn serve_relayed(&self, s: TcpStream, first: &str) {
        self.serve_hello(s, first)
    }

    /// [`serve`](Self::serve) for the hello `first` (its text): the device is told the
    /// site's join mode, and may join with a typed code (§E.10.10). A hello without
    /// version 2 or later is not served (§E.10.2).
    pub(crate) fn serve_hello(&self, mut s: TcpStream, first: &str) {
        // Blocking, whatever the listener that accepted it was (an accepted socket may
        // inherit non-blocking mode): the reads below wait on their timeouts, not spin.
        let _ = s.set_nonblocking(false);
        let hello = idn_open_protocol::xml::parse(first.trim_end_matches('\0'));
        let version = hello
            .as_ref()
            .and_then(|e| e.attr("version").and_then(|v| v.parse::<u32>().ok()));
        let peer = s.peer_addr().ok().map(|a| a.ip());
        if !version.is_some_and(|v| v >= 2) {
            idn_open_protocol::log::log(&format!(
                "trust: {peer:?} said hello without version 2: not served"
            ));
            return;
        }
        // Relayed by a site gateway: the address it vouches for stands in for its own, for
        // the per-address limit and the join request (§E.10.10).
        let peer = hello
            .as_ref()
            .and_then(|h| self.relayed_from(h, peer))
            .or(peer);
        // A place among the connections not yet known, until this one is online or ends:
        // strangers holding theirs keep no place an enrolled machine needs.
        let place = match peer {
            None => None,
            Some(ip) => match self.joining_place(ip) {
                Some(p) => Some(p),
                None => return,
            },
        };
        // A device that stops reading must not block the authority's writes (and the
        // TLS pump of an enrolled session, which writes to a clone of this socket).
        let _ = s.set_write_timeout(Some(idn_open_protocol::transport::WRITE_TIMEOUT));
        let ok = Element::new("idn_trust_ok")
            .with_attr("version", "2")
            .with_attr("ca", &b64(&self.0.ca.cert_der()))
            .with_attr("join", self.join_mode().as_str())
            .to_xml();
        if proto::send(&mut s, &ok).is_err() {
            return;
        }
        let by = std::time::Instant::now() + Duration::from_secs(30);
        let Ok(Some(m)) = proto::recv_by(&mut s, proto::MAX_PLAIN, by) else {
            return;
        };
        let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
        match m.name.as_str() {
            "idn_join" => {
                if let Err(e) = self.join(&mut s, &m, peer) {
                    idn_open_protocol::log::log(&format!("trust: join from {peer:?} failed: {e}"));
                }
            }
            // A Node's dedicated stream (idn-site-manager.md §SM.10.7): a trust
            // connection of its own for one stream.
            "idn_starttls" if m.attr("stream") == Some("true") => {
                // The address the device reached: the gateway's, or this end's own.
                let reached = hello
                    .as_ref()
                    .and_then(|h| self.relay_address(h))
                    .or_else(|| s.local_addr().ok());
                if let Err(e) = self.node_stream(s, place, reached) {
                    idn_open_protocol::log::log(&format!(
                        "trust: a stream from {peer:?} ended: {e}"
                    ));
                }
            }
            "idn_starttls" => {
                if let Err(e) = self.enrolled_session(s, peer, place) {
                    idn_open_protocol::log::log(&format!(
                        "trust: session from {peer:?} ended: {e}"
                    ));
                }
            }
            _ => {}
        }
    }

    /// A place for a trust connection from `ip` not yet known as an enrolled machine's
    /// ([`MAX_JOINING`]); `None`: full (said once a minute).
    pub(super) fn joining_place(
        &self,
        ip: IpAddr,
    ) -> Option<idn_open_protocol::access::limits::ConnSlot> {
        let each = match ip.to_canonical().is_loopback() {
            true => MAX_JOINING,
            false => MAX_JOINING_EACH,
        };
        let place = self.0.joining.take_with(ip, MAX_JOINING, each).ok();
        if place.is_none() {
            let mut said = self.0.joining_said.lock_ok();
            if said.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                *said = Some(Instant::now());
                drop(said);
                idn_open_protocol::log::log(&format!(
                    "trust: {ip}: too many connections waiting to join or sign in; closed"
                ));
            }
        }
        place
    }

    /// What the gateway's signature in `hello` vouches for (§E.10.10), when a certificate of
    /// this site's CA that the CRL doesn't revoke made it. Whose word counts for what is the
    /// caller's to check.
    fn vouch(&self, hello: &Element) -> Option<Vouch> {
        use ring::signature::{ED25519, UnparsedPublicKey};
        let (from, to) = (hello.attr("relayed_from")?, hello.attr("relayed_to")?);
        let at = hello.attr("relayed_at")?;
        let n = hello
            .attr("relayed_n")
            .and_then(unb64)
            .filter(|n| n.len() == 16)?;
        let cert = hello.attr("relayed_cert").and_then(unb64)?;
        let sig = hello.attr("relayed_sig").and_then(unb64)?;
        let info = self.0.anchor.verify(&cert).ok()?;
        let public = idn_open_protocol::secure::ed25519_public_key(&cert)?;
        UnparsedPublicKey::new(&ED25519, public)
            .verify(&proto::relayed_message(from, to, at, &n), &sig)
            .ok()?;
        Some(Vouch {
            from: from.parse().ok()?,
            to: to.parse().ok()?,
            at: at.parse().ok()?,
            by: info.fingerprint,
            sig,
        })
    }

    /// The gateway's own address the connection with `hello` was made to, as a machine of the
    /// site signed it (§E.10.2). Any machine's word counts for this, named a remote site's
    /// end or not, whatever its clock says: only one not of the site must not pass for the
    /// site's address, and it can sign nothing. (By the rules of
    /// [`relayed_from`](Self::relayed_from) a campus set on its own machine alone, or whose
    /// clock was off, was no longer found at a new address.)
    pub(super) fn relay_address(&self, hello: &Element) -> Option<SocketAddr> {
        let v = self.vouch(hello)?;
        let st = self.0.lists.lock_ok();
        let out = st.denied.contains(&v.by)
            || st
                .devices
                .iter()
                .any(|r| r.info.fingerprint == v.by && r.revoked);
        (!out).then_some(v.to)
    }

    /// The address a site gateway says the trust connection with `hello` came from
    /// (§E.10.10), believed only when it is signed by an enrolled machine of the site, not
    /// revoked, fresh and not taken before. Anything else is ignored with a log line: the
    /// connection's own address (`via`) stands.
    pub(super) fn relayed_from(&self, hello: &Element, via: Option<IpAddr>) -> Option<IpAddr> {
        use sha2::{Digest, Sha256};
        let from = hello.attr("relayed_from")?;
        let now = idn_common::epoch::secs();
        let checked = (|| {
            let v = self
                .vouch(hello)
                .filter(|v| v.at.abs_diff(now) <= PROOF_WINDOW)?;
            let (enrolled, relay) = {
                let st = self.0.lists.lock_ok();
                (
                    st.devices
                        .iter()
                        .any(|r| r.info.fingerprint == v.by && !r.revoked),
                    st.relays.contains(&v.by),
                )
            };
            // Only a remote site's link end the site's options name, or a machine marked
            // as a pairing relay, may vouch: any other member could otherwise make a
            // pending join show a LAN address, or use up a stranger's tries.
            // Without either, relayed joins count against the relayer's own address.
            let may_vouch = relay
                || self
                    .0
                    .options
                    .lock_ok()
                    .options
                    .remote_ends()
                    .contains(&v.by.as_str());
            if !enrolled || !may_vouch {
                return None;
            }
            let mut st = self.0.joins.lock_ok();
            st.relays_seen
                .retain(|_, t| t.abs_diff(now) <= 2 * PROOF_WINDOW);
            // Bounded: full, the oldest is let go rather than this one refused (refused,
            // hellos alone through the gateway filled it, and every remote join then
            // counted against the gateway's address again). Replaying a let-go
            // one needs it copied on the way, and gains only that address's count.
            while st.relays_seen.len() >= MAX_RELAYS_SEEN {
                let Some(oldest) = st
                    .relays_seen
                    .iter()
                    .min_by_key(|(_, t)| **t)
                    .map(|(k, _)| *k)
                else {
                    break;
                };
                st.relays_seen.remove(&oldest);
            }
            let key: [u8; 32] = Sha256::digest(&v.sig).into();
            st.relays_seen
                .insert(key, now)
                .is_none()
                .then_some(v.from.to_canonical())
        })();
        if checked.is_none() {
            idn_open_protocol::log::log(&format!(
                "trust: a relayed address ({from:?}) from {via:?} that no enrolled machine \
                 vouched for, or vouched for again: ignored"
            ));
        }
        checked
    }

    pub(super) fn join(
        &self,
        s: &mut TcpStream,
        m: &Element,
        peer: Option<IpAddr>,
    ) -> io::Result<()> {
        let status = |s: &mut TcpStream, state: &str| proto::send(s, &join_status(state).to_xml());
        let spki = m
            .attr("key")
            .and_then(unb64)
            .ok_or_else(|| bad("idn_join without a key"))?;
        idn_open_protocol::trust::pki::public_from_spki(&spki)
            .ok_or_else(|| bad("not an Ed25519 key"))?;
        let fp = idn_open_protocol::trust::pki::key_fingerprint(&spki);
        let name = display_name(m.attr("name").unwrap_or(""));
        let kind = match m.attr("kind") {
            Some(k @ ("output" | "input" | "app")) => k.to_owned(),
            _ => "app".into(),
        };
        if self.0.lists.lock_ok().denied.contains(&fp) {
            self.refused(name.clone(), fp.clone());
            return status(s, "denied");
        }
        let ca_spki = self.0.ca.key().spki();
        let mode = self.join_mode();
        let who = Joiner {
            spki: &spki,
            ca_spki: &ca_spki,
            name_sent: m.attr("name").unwrap_or(""),
            kind_sent: m.attr("kind").unwrap_or(""),
            name: &name,
            kind: &kind,
            fp: &fp,
            peer,
        };
        // Hybrid: a valid passphrase proof approves at once (§E.10.4): `psk_mac2`, which
        // covers the name, kind and time, taken once within its window; without one the
        // device waits for approval. Not in `code_and_approval`, where
        // every machine types a code and is approved (§E.10.10).
        if self.passphrase_join(s, m, &who, mode)? {
            return Ok(());
        }
        // A typed code (§E.10.10), where the site takes codes.
        let typed = m
            .attr("pake")
            .and_then(unb64)
            .zip(m.attr("nd").and_then(unb64).filter(|n| n.len() == 32));
        if let Some((x, nd)) = typed.filter(|_| mode.takes_codes()) {
            return self.code_join(s, &who, &x, &nd, mode);
        }
        if mode == idn_open_protocol::trust::JoinMode::CodeAndApproval {
            return status(s, "code_needed");
        }
        if !self.pairing_open() {
            return status(s, "closed");
        }
        // Short authentication string with a commitment (§E.10.4).
        let na = idn_open_protocol::random::secure_random::<32>();
        proto::send(
            s,
            &format!(r#"<idn_commit c="{}"/>"#, b64(&proto::commit(&na))),
        )?;
        let by = std::time::Instant::now() + Duration::from_secs(30);
        let nonce = proto::recv_by(s, proto::MAX_PLAIN, by)?
            .filter(|e| e.name == "idn_nonce")
            .ok_or_else(|| bad("expected idn_nonce"))?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        let nd = nonce
            .attr("n")
            .and_then(unb64)
            .filter(|n| n.len() == 32)
            .ok_or_else(|| bad("bad nonce"))?;
        // The device holds the key it joins with: nobody is asked about a join made with
        // another machine's public key (a deny would have named that machine's key; bug
        // run 2026-12). Before the reveal: no code is made for such a join.
        let proved = nonce.attr("sig").and_then(unb64).is_some_and(|sig| {
            proto::join_proved(
                &spki,
                &proto::join_proof(&spki, &ca_spki, &proto::commit(&na), &nd),
                &sig,
            )
        });
        if !proved {
            return Err(Code::CodeWrong.io_as(
                io::ErrorKind::Other,
                "the joining device did not prove it holds its key",
            ));
        }
        proto::send(s, &format!(r#"<idn_reveal n="{}"/>"#, b64(&na)))?;
        let code = proto::code(&spki, &ca_spki, &na, &nd);
        let Some(id) = self.ask_operator(&who, code, false) else {
            return status(s, "closed");
        };
        status(s, "pending")?;
        // Wait for the decision, the window closing, or the device leaving.
        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
        let decision = self.await_operator(s, id, || self.pairing_open());
        let approved = join_status("approved").to_xml();
        if let Some(rec) = self.operator_decided(s, &who, id, decision, &approved)? {
            // Joined by code: a device with a person at it confirms the code there too,
            // for up to 10 minutes, and withdraws if it doesn't match (§E.10.4): its
            // certificate is taken back. A device that confirms, or one that doesn't
            // ask its person, just closes.
            self.await_withdrawal(s, &name, &fp, &rec)?;
        }
        Ok(())
    }

    /// Hybrid: a join approved at once by a valid passphrase proof (§E.10.4), `psk_mac2`
    /// taken once within its window. True when it was (and the device is enrolled);
    /// false when the device goes on to a code or approval: with a wrong proof, with one
    /// from an address (or a time) of too many wrong ones, which isn't looked at, and while
    /// a revoked machine may know the passphrase ([`Authority::passphrase_joins`]).
    fn passphrase_join(
        &self,
        s: &mut TcpStream,
        m: &Element,
        who: &Joiner,
        mode: idn_open_protocol::trust::JoinMode,
    ) -> io::Result<bool> {
        let now_s = idn_common::epoch::secs();
        let proof = m
            .attr("psk_mac2")
            .and_then(unb64)
            .zip(m.attr("psk_at").and_then(|a| a.parse::<u64>().ok()))
            .filter(|(_, at)| at.abs_diff(now_s) <= PROOF_WINDOW);
        let site = self
            .0
            .site
            .as_ref()
            .filter(|_| mode != idn_open_protocol::trust::JoinMode::CodeAndApproval)
            .filter(|_| self.passphrase_joins() == PassphraseJoins::On);
        if let (Some(site), Some((mac, at))) = (site, proof) {
            let good = proto::same(
                &mac,
                &site.join_mac2(
                    who.spki,
                    who.ca_spki,
                    m.attr("name").unwrap_or(""),
                    m.attr("kind").unwrap_or(""),
                    at,
                ),
            );
            // The limit and the count in one step: guesses made at once can't slip past it
            // together, and a right one past it is told as any other.
            let (fresh, limit_reached) = {
                let mut st = self.0.joins.lock_ok();
                if st.proofs.limited(who.peer, now_s) {
                    return Ok(false);
                }
                if good {
                    st.proofs_seen
                        .retain(|_, t| t.abs_diff(now_s) <= 2 * PROOF_WINDOW);
                    let key: [u8; 32] = mac.as_slice().try_into().unwrap_or([0; 32]);
                    (st.proofs_seen.insert(key, now_s).is_none(), false)
                } else {
                    st.proofs.note(who.peer, now_s);
                    (false, st.proofs.limited(who.peer, now_s))
                }
            };
            if fresh {
                let theirs = b64(&site.join_mac("authority", who.spki, who.ca_spki));
                self.finish_join(
                    s,
                    who.spki,
                    who.name,
                    who.kind,
                    &join_status("approved")
                        .with_attr("psk_mac", &theirs)
                        .to_xml(),
                    How::Passphrase,
                )?;
                return Ok(true);
            }
            idn_open_protocol::log::log(&format!(
                "trust: {}: passphrase proof did not match; approval needed",
                who.name
            ));
            if limit_reached {
                idn_open_protocol::log::log(&format!(
                    "trust: too many wrong passphrase proofs (the last from {:?}): no more are \
                     looked at for up to {} minutes",
                    who.peer,
                    ADDRESS_WINDOW.as_secs() / 60
                ));
                self.event(AuthorityEvent::PassphraseWrong {
                    name: who.name.to_owned(),
                    address: who.peer,
                });
            }
        }
        Ok(false)
    }

    /// After a join approved by an operator: the device's person confirms the code there
    /// for up to 10 minutes; a withdrawal (it didn't match) takes the certificate back.
    fn await_withdrawal(
        &self,
        s: &mut TcpStream,
        name: &str,
        fp: &str,
        rec: &Record,
    ) -> io::Result<()> {
        let by = std::time::Instant::now() + Duration::from_secs(11 * 60);
        let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
        loop {
            match proto::recv_by(s, proto::MAX_PLAIN, by) {
                Ok(Some(m)) if m.name == "idn_join_withdraw" => {
                    idn_open_protocol::log::log(&format!(
                        "trust: {name:?} withdrew its join (its code wasn't confirmed there): certificate taken back"
                    ));
                    self.withdraw(fp, &rec.info.serial)?;
                    break;
                }
                Ok(Some(_)) => {}
                // (Until the 11 minutes are up: past them every read times out at
                // once, and on Windows a timeout is a poll timeout, so this went
                // round for good.)
                Err(e)
                    if idn_open_protocol::transport::is_poll_timeout(&e)
                        && std::time::Instant::now() < by => {}
                _ => break,
            }
        }
        Ok(())
    }

    /// The end of every approved join: the device enrolled (its certificate issued and
    /// recorded), told so with `approved`, and sent its certificate. One an operator was
    /// asked about ([`How::Asked`]) that then can't be enrolled is told as failed, with
    /// why; one refused meanwhile (denied or revoked) as cancelled.
    pub(super) fn finish_join(
        &self,
        s: &mut TcpStream,
        spki: &[u8],
        name: &str,
        kind: &str,
        approved: &str,
        how: How,
    ) -> io::Result<Record> {
        let (cert, rec) = match self.enrol(spki, name, kind) {
            Ok(r) => r,
            Err(e) => {
                // (Not kept: the device may ask again later, which is what "closed" says.)
                let state = match e.kind() {
                    io::ErrorKind::PermissionDenied => "denied",
                    _ => "closed",
                };
                let _ = proto::send(s, &join_status(state).to_xml());
                idn_open_protocol::log::log(&format!(
                    "trust: {name:?} was approved but couldn't be put on the site: {e}"
                ));
                // (It was told as withdrawn, as if the device had gone away: whoever approved
                // it never saw that the site couldn't keep it.)
                if let How::Asked(id) = how {
                    self.event(match e.kind() {
                        io::ErrorKind::PermissionDenied => AuthorityEvent::JoinCancelled(id),
                        _ => AuthorityEvent::JoinFailed {
                            id,
                            name: name.to_owned(),
                            fingerprint: idn_open_protocol::trust::pki::key_fingerprint(spki),
                            reason: e.to_string(),
                        },
                    });
                }
                return Err(e);
            }
        };
        // On the site from here on, also when the device has gone away and never gets its
        // certificate: told before it is sent.
        if how == How::Passphrase {
            self.event(AuthorityEvent::PassphraseUsed {
                name: rec.info.name.clone(),
                fingerprint: rec.info.fingerprint.clone(),
            });
        }
        self.event(AuthorityEvent::Approved(self.enrolled(&rec)));
        proto::send(s, approved)?;
        proto::send(s, &format!(r#"<idn_cert cert="{}"/>"#, b64(&cert)))?;
        Ok(rec)
    }

    /// A join that waits for an operator: listed as pending and announced. Gives its id;
    /// `None` when too many wait already, from its address or in all ([`MAX_WAITING`]; the
    /// older ones stay). One that typed a code always gets in: the code is used up.
    pub(super) fn ask_operator(&self, w: &Joiner, code: String, by_code: bool) -> Option<u64> {
        let (id, req) = {
            let mut st = self.0.joins.lock_ok();
            if !by_code {
                let from = |a: Option<IpAddr>| a.map(address_key);
                let waiting = || st.pending.values().filter(|p| !p.req.by_code);
                let same = waiting().filter(|p| from(p.req.address) == from(w.peer));
                if same.count() >= MAX_WAITING_EACH || waiting().count() >= MAX_WAITING {
                    return None;
                }
            }
            let id = st.next_id;
            st.next_id += 1;
            let req = JoinRequest {
                id,
                name: w.name.to_owned(),
                kind: w.kind.to_owned(),
                fingerprint: w.fp.to_owned(),
                code,
                address: w.peer,
                by_code,
                asked_at: idn_common::epoch::secs(),
            };
            st.pending.insert(
                id,
                PendingJoin {
                    req: req.clone(),
                    decision: None,
                    name: None,
                },
            );
            (id, req)
        };
        // The event after `state` is let go, as everywhere else: `node_set` holds the
        // events lock while it looks at `state` (a deadlock otherwise).
        self.event(AuthorityEvent::JoinRequested(req));
        Some(id)
    }

    /// The operator's decision on join `id` (`None`: the device left, or `open` said the
    /// wait is over), and the name the operator gave the device, if any. The join is no
    /// longer pending after.
    fn await_operator(
        &self,
        s: &mut TcpStream,
        id: u64,
        open: impl Fn() -> bool,
    ) -> (Option<bool>, Option<String>) {
        let outcome = loop {
            let d = self
                .0
                .joins
                .lock_ok()
                .pending
                .get(&id)
                .and_then(|p| p.decision);
            if let Some(d) = d {
                break Some(d);
            }
            if !open() {
                break None;
            }
            let mut b = [0u8; 1];
            match s.read(&mut b) {
                Ok(0) => break None,
                Err(e) if idn_open_protocol::transport::is_poll_timeout(&e) => {}
                _ => break None,
            }
        };
        let given = self
            .0
            .joins
            .lock_ok()
            .pending
            .remove(&id)
            .and_then(|p| p.name);
        (outcome, given)
    }

    /// The end of a join an operator was asked about: approved (enrolled by the name the
    /// operator gave, told with `approved`), denied (its key kept on the deny list), or
    /// not decided (closed). Gives the record of an approved device.
    fn operator_decided(
        &self,
        s: &mut TcpStream,
        w: &Joiner,
        id: u64,
        (outcome, given): (Option<bool>, Option<String>),
        approved: &str,
    ) -> io::Result<Option<Record>> {
        match outcome {
            Some(true) => {
                let rec = self.finish_join(
                    s,
                    w.spki,
                    given.as_deref().unwrap_or(w.name),
                    w.kind,
                    approved,
                    How::Asked(id),
                )?;
                Ok(Some(rec))
            }
            Some(false) => {
                // A machine that is enrolled stays so: denying a request takes nothing
                // from a member of the site (that is what revoking is for). Its key is
                // not put on the deny list, which would end its sessions and make it
                // forget the site.
                let (enrolled, listed) = {
                    let mut st = self.0.lists.lock_ok();
                    let enrolled = st
                        .devices
                        .iter()
                        .any(|r| r.info.fingerprint == w.fp && !r.revoked && !r.withdrawn);
                    let mut listed = false;
                    if !enrolled {
                        st.denied.insert(w.fp.to_owned());
                        listed = st.list_machine(w.fp, &self.0.server.key.fingerprint(), true);
                    }
                    (enrolled, listed)
                };
                if enrolled {
                    idn_open_protocol::log::log(&format!(
                        "trust: {} ({}): join denied; it is enrolled already and stays so",
                        w.name, w.fp
                    ));
                }
                // The denial stands from here on, written or not (`save` tries again): the
                // device and the host are told before the disk is asked.
                let told = proto::send(s, &join_status("denied").to_xml());
                self.event(AuthorityEvent::Denied {
                    name: w.name.to_owned(),
                    fingerprint: w.fp.to_owned(),
                });
                let saved = self.save();
                // (The site's machines refuse it from now on, whatever certificate it holds.)
                let crl = match listed {
                    true => self.reissue_crl(),
                    false => Ok(()),
                };
                saved.and(crl)?;
                told?;
                Ok(None)
            }
            None => {
                let _ = proto::send(s, &join_status("closed").to_xml());
                self.event(AuthorityEvent::JoinCancelled(id));
                Ok(None)
            }
        }
    }

    /// A join with a typed code (§E.10.10): one SPAKE2 run per waiting code, the
    /// authority's confirmation first, then the device's. A try of every code is taken
    /// before anything is sent; a wrong or missing confirmation keeps them taken.
    pub(super) fn code_join(
        &self,
        s: &mut TcpStream,
        w: &Joiner,
        x: &[u8],
        nd: &[u8],
        mode: idn_open_protocol::trust::JoinMode,
    ) -> io::Result<()> {
        use idn_open_protocol::trust::join_code;
        if let Some(secs) = self.code_limited(w.peer) {
            idn_open_protocol::log::log(&format!(
                "trust: {}: a join code from {:?}, refused (too many wrong codes from there)",
                w.name, w.peer
            ));
            return proto::send(
                s,
                &join_status("code_limited")
                    .with_attr("retry", &secs.to_string())
                    .to_xml(),
            );
        }
        let codes = self.take_code_tries()?;
        if codes.is_empty() {
            return proto::send(s, &join_status("code_expired").to_xml());
        }
        let ids: Vec<u64> = codes.iter().map(|(id, _)| *id).collect();
        let na = idn_open_protocol::random::secure_random::<32>();
        let runs: Option<Vec<_>> = codes
            .iter()
            .map(|(id, code)| {
                join_code::authority_run(
                    code,
                    w.spki,
                    w.ca_spki,
                    w.name_sent,
                    w.kind_sent,
                    nd,
                    &na,
                    x,
                )
                .map(|r| (*id, r))
            })
            .collect();
        let wrong = |s: &mut TcpStream| {
            let (left, burned) = self.code_failed(&ids, w.peer);
            idn_open_protocol::log::log(&format!(
                "trust: {}: wrong join code from {:?} ({left} tries left)",
                w.name, w.peer
            ));
            self.event(AuthorityEvent::CodeWrong {
                name: w.name.to_owned(),
                address: w.peer,
                left,
            });
            self.burned(burned.into_iter());
            proto::send(
                s,
                &join_status("wrong_code")
                    .with_attr("left", &left.to_string())
                    .to_xml(),
            )
        };
        // A malformed message from the device: a failed try as any other.
        let Some(runs) = runs else {
            return wrong(s);
        };
        let mut challenge = Element::new("idn_code_challenge").with_attr("na", &b64(&na));
        for (_, (y, a, _)) in &runs {
            challenge.children.push(
                Element::new("run")
                    .with_attr("y", &b64(y))
                    .with_attr("confirm", &b64(a)),
            );
        }
        if let Err(e) = proto::send(s, &challenge.to_xml()) {
            let (_, burned) = self.code_failed(&ids, w.peer);
            self.burned(burned.into_iter());
            return Err(e);
        }
        let by = Instant::now() + Duration::from_secs(30);
        // The confirmation counts only with the proof that the device holds its key
        // (§E.10.10): a join with another machine's public key is a wrong try.
        let confirm = match proto::recv_by(s, proto::MAX_PLAIN, by) {
            Ok(Some(e)) if e.name == "idn_code_confirm" => {
                e.attr("confirm").and_then(unb64).filter(|_| {
                    e.attr("sig").and_then(unb64).is_some_and(|sig| {
                        proto::join_proved(
                            w.spki,
                            &proto::join_proof(w.spki, w.ca_spki, &na, nd),
                            &sig,
                        )
                    })
                })
            }
            _ => None,
        };
        let used = confirm.and_then(|c| {
            // Every run compared, so the time doesn't tell which.
            runs.iter()
                .filter(|(_, (_, _, d))| proto::same(d, &c))
                .map(|(id, _)| *id)
                .fold(None, |f: Option<u64>, id| f.or(Some(id)))
        });
        let Some(used) = used else {
            return wrong(s);
        };
        let others: Vec<u64> = ids.iter().copied().filter(|i| *i != used).collect();
        let matched = self.code_matched(used, &others);
        if matched.is_err() {
            // (The code is good again: the device may try once more.)
            let _ = proto::send(s, &join_status("closed").to_xml());
        }
        if !matched? {
            idn_open_protocol::log::log(&format!(
                "trust: {} ({}) typed join code {used}, used meanwhile by another device",
                w.name, w.fp
            ));
            return proto::send(s, &join_status("code_expired").to_xml());
        }
        idn_open_protocol::log::log(&format!(
            "trust: {} ({}) typed join code {used}",
            w.name, w.fp
        ));
        self.event(AuthorityEvent::CodeUsed {
            id: used,
            name: w.name.to_owned(),
            fingerprint: w.fp.to_owned(),
        });
        let approved = join_status("approved").with_attr("by", "code").to_xml();
        if mode != idn_open_protocol::trust::JoinMode::CodeAndApproval {
            self.finish_join(s, w.spki, w.name, w.kind, &approved, How::Code)?;
            return Ok(());
        }
        // Code and approval: waits for an operator, for as long as a code lasts, the
        // pairing window not needed (issuing the code opened the way).
        let Some(id) = self.ask_operator(w, String::new(), true) else {
            return proto::send(s, &join_status("closed").to_xml());
        };
        proto::send(s, &join_status("pending").with_attr("by", "code").to_xml())?;
        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
        let end = Instant::now() + idn_open_protocol::trust::codes::CODE_LIFE;
        let decision = self.await_operator(s, id, || Instant::now() < end);
        self.operator_decided(s, w, id, decision, &approved)?;
        Ok(())
    }

    pub(super) fn enrol(
        &self,
        spki: &[u8],
        name: &str,
        kind: &str,
    ) -> io::Result<(Vec<u8>, Record)> {
        // (One the revocation list names, let in again: its certificate is issued later than
        // that entry, or every machine refused it.)
        let fp = idn_open_protocol::trust::pki::key_fingerprint(spki);
        let listed = self.0.lists.lock_ok().machines.get(&fp).copied();
        let (cert, info) = self.0.ca.issue_after(spki, name, kind, listed)?;
        let rec = Record {
            info,
            revoked: false,
            withdrawn: false,
        };
        {
            // Denied or revoked while its join waited (for the operator, for its code's
            // confirmation): no certificate. Under the lock a revocation takes, so it
            // either is seen here or finds this record and revokes it (the join was
            // checked only at its start, and the new certificate was in no revocation
            // list).
            let mut st = self.0.lists.lock_ok();
            if st.denied.contains(&fp) || st.machines.get(&fp).copied() != listed {
                return Err(super::devices::denied());
            }
            st.devices.push(rec.clone());
        }
        if let Err(e) = self.save() {
            // Not kept, and its certificate goes to nobody: not on the list either. (It stood
            // there as a machine of the site, and the next change saved it.)
            self.0
                .lists
                .lock_ok()
                .devices
                .retain(|r| r.info.serial != rec.info.serial);
            // (Another change may have saved it meanwhile.)
            self.save_again(&e.to_string());
            return Err(e);
        }
        // The site's device count, to those watching the directory.
        self.directory_changed(Vec::new(), 0);
        Ok((cert, rec))
    }
}

/// The fields of a join (§E.10.4; by code, §E.10.10): the keys, the name and kind as sent
/// (bound in the exchange) and as kept, and where it came from.
pub(super) struct Joiner<'a> {
    pub(super) spki: &'a [u8],
    pub(super) ca_spki: &'a [u8],
    pub(super) name_sent: &'a str,
    pub(super) kind_sent: &'a str,
    pub(super) name: &'a str,
    pub(super) kind: &'a str,
    pub(super) fp: &'a str,
    pub(super) peer: Option<IpAddr>,
}

/// The `idn_join_status` answer in `state` (a joining device's wait and its end), with the
/// refusal's `code` when the state is one.
fn join_status(state: &str) -> Element {
    let e = Element::new("idn_join_status").with_attr("state", state);
    match refused_by(state) {
        Some(c) => e.with_attr("code", c.as_str()),
        None => e,
    }
}

/// The code of the join status `state`; `None` for one that refuses nothing.
fn refused_by(state: &str) -> Option<Code> {
    Some(match state {
        "denied" => Code::CodeRevoked,
        "wrong_code" => Code::CodeWrong,
        "code_expired" => Code::CodeExpired,
        "code_limited" => Code::TooMany,
        "code_needed" => Code::BadRequest,
        // The pairing window is shut.
        "closed" => Code::Conflict,
        _ => return None,
    })
}

/// A message of a join that isn't what it should be.
fn bad(why: &str) -> io::Error {
    Code::BadRequest.io_as(io::ErrorKind::Other, why)
}

#[cfg(test)]
mod status_tests {
    use super::*;

    /// A join's refusal says its code beside its state; a wait and an approval have none.
    #[test]
    fn a_refused_join_has_a_code() {
        let code = |s| join_status(s).attr("code").map(str::to_owned);
        assert_eq!(code("denied").as_deref(), Some("code_revoked"));
        assert_eq!(code("wrong_code").as_deref(), Some("code_wrong"));
        assert_eq!(code("code_limited").as_deref(), Some("too_many"));
        assert_eq!(code("pending"), None);
        assert_eq!(code("approved"), None);
    }
}
