//! Enrolled devices' trust sessions (§E.10.2, §E.10.6): CRL pushes, the revocation
//! notice and their own messages.

use super::lan_certs::LAN_EVERY;
use super::*;
use idn_common::code::code_of;

/// How often one connection's revocation lists are looked at, at most.
const CRL_EVERY: Duration = Duration::from_secs(1);

/// A device's connection with no traffic is probed after this long.
const QUIET: Duration = Duration::from_secs(10);

/// What was sent to a device may stay unacknowledged this long before its connection is given
/// up: as long as the probes of a quiet one take (three, a second apart). Linux ends a quiet
/// connection by this time too, and not by the count of probes: with [`QUIET`] alone one lost
/// probe would end it.
const UNACKNOWLEDGED: Duration = Duration::from_secs(13);

/// A machine that vanished without closing (power, cable, sleep) ends its connection `s`
/// within about 13 s, quiet or with something on its way to it: no keepalive probe is sent
/// then, and it showed as online for a quarter of an hour.
pub(super) fn notice_gone(s: &TcpStream) {
    idn_open_protocol::transport::keepalive(s, QUIET);
    idn_open_protocol::transport::user_timeout(s, UNACKNOWLEDGED);
}

/// The most messages of one device read and not served yet.
const WAITING: usize = 8;

/// Shuts a device's session down as it goes out of scope, for the thread that reads from it.
struct ShutAtEnd<'a>(&'a TcpStream);

impl Drop for ShutAtEnd<'_> {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// Reads an enrolled device's messages to `to` until it closes or nobody takes them. Its
/// question whether the site is there ([`proto::PING`]) is answered here, at once: a message
/// being served may take long (the application's own code, a busy disk), and the device would
/// count the site as gone.
fn read_messages(
    from: &mut impl Read,
    w: &Mutex<TcpStream>,
    to: &std::sync::mpsc::SyncSender<Element>,
) -> io::Result<()> {
    while let Some(m) = proto::recv(from)? {
        if m.name == proto::PING {
            let answer = Element::new(proto::PING_ANSWERED).to_xml();
            proto::send_or_shut(&mut w.lock_ok(), &answer)?;
        } else if to.send(m).is_err() {
            break;
        }
    }
    Ok(())
}

impl Authority {
    /// An enrolled device's TLS trust connection: CRL pushes, the revocation notice and
    /// its own messages (§E.10.2, §E.10.6). `peer`: where it comes from, the address a
    /// site gateway vouched for when relayed (not the relay's loopback socket). `place`: its
    /// place among the connections not yet known, given back once it is online.
    pub(super) fn enrolled_session(
        &self,
        mut s: TcpStream,
        peer: Option<IpAddr>,
        place: Option<idn_open_protocol::access::limits::ConnSlot>,
    ) -> io::Result<()> {
        proto::send(&mut s, "<idn_starttls_ok/>")?;
        let _ = s.set_read_timeout(None);
        // No read timeout (an idle device is fine): one that is gone counts as offline by this.
        notice_gone(&s);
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
        let info = self.0.anchor.verify_with(&cert, false)?;
        let revoked = self.revoked_or_learned(&cert, &info)?;
        let registered = if revoked {
            None
        } else {
            self.go_online(&tls, &info, peer)?
        };
        let Some((w, conn_id, crl)) = registered else {
            // Inside TLS, so the notice is authentic; flushed before closing.
            let _ = proto::send(&mut tls, "<idn_revoked/>");
            let _ = tls.shutdown(std::net::Shutdown::Write);
            let mut b = [0u8; 64];
            let _ = tls.set_read_timeout(Some(Duration::from_secs(2)));
            while matches!(tls.read(&mut b), Ok(n) if n > 0) {}
            return Ok(());
        };
        drop(place);
        // The hello's address: a relayed session's own socket is the relay's loopback one,
        // and the directory sent that to everyone.
        let address = peer;
        let rates = self.device_rates(&info.fingerprint);
        // (Also when serving it panics, in the application's own code: it stayed listed
        // online for good.)
        let gone = Gone(self, conn_id);
        let r = self.enrolled_messages(
            &tls,
            &crl,
            Enrolled {
                w: &w,
                conn_id,
                cert: &cert,
                info,
                address,
                last_lan: None,
                last_crl: None,
                bad_crl: false,
                gate: super::node_traffic::MessageGate::new(rates),
            },
        );
        // (Ended by the site, as a revoked machine's: said once there, for all its
        // connections. Each was said again here, as an error of its own.)
        let ended_here = !self.0.sessions.lock_ok().peers.contains_key(&conn_id);
        let r = if ended_here { Ok(()) } else { r };
        drop(gone);
        let _ = raw.shutdown(std::net::Shutdown::Both);
        r
    }

    /// Device `fingerprint`'s rates, the same for all its connections (one for each
    /// connection, a device with a hundred connections had a hundred times the limit; bug
    /// run 2026-12). Kept while a connection of its holds them or they are still in use,
    /// so connecting again starts no fresh allowance.
    fn device_rates(&self, fingerprint: &str) -> Arc<Mutex<super::node_traffic::DeviceRates>> {
        let mut st = self.0.sessions.lock_ok();
        let now = Instant::now();
        st.rates
            .retain(|_, r| Arc::strong_count(r) > 1 || !r.lock_ok().idle(now));
        st.rates
            .entry(fingerprint.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(super::node_traffic::DeviceRates::new())))
            .clone()
    }

    /// An alert (`idn_node_alert`) of the machine `fingerprint` that came another way than
    /// its trust connection: its link (idn-site-manager.md §SM.7.1), which says whose it is.
    /// Taken as one from there is: an id once, at the machine's one notice rate, given to
    /// [`set_alerts`](Self::set_alerts)' taker before this returns or after one of the
    /// machine's being taken now. False over that rate: not taken, to be sent again later.
    pub fn take_alert(&self, fingerprint: &str, m: &Element) -> bool {
        // (One sent again takes nothing of the rate.)
        if self.0.alerts.known(fingerprint, m) {
            return true;
        }
        if !self
            .device_rates(fingerprint)
            .lock_ok()
            .notice(Instant::now())
        {
            return false;
        }
        self.0.alerts.take(fingerprint, m);
        true
    }

    /// A crash report (`idn_node_crash`) of the machine `fingerprint` that came another way
    /// than its trust connection: its link (idn-node.md §N.16), which says whose it is. Kept
    /// as one from there is: once by its name, at the machine's one notice rate. `Ok(false)`
    /// over that rate: not kept, to be sent again later. An error of the kind
    /// `InvalidInput`: it is no report's name, and never will be.
    pub fn take_crash_report(&self, fingerprint: &str, m: &Element) -> io::Result<bool> {
        // (One sent again takes nothing of the rate.)
        if super::alerts::report_kept(&self.0.dir, fingerprint, m) {
            return Ok(true);
        }
        if !self
            .device_rates(fingerprint)
            .lock_ok()
            .notice(Instant::now())
        {
            return Ok(false);
        }
        keep_report(&self.0.dir, fingerprint, m).map(|()| true)
    }

    /// Whether an enrolled device's certificate is revoked: marked so, on the deny list,
    /// or in the CRL. A certificate our CA signed that is none of these but missing from
    /// devices.tsv (lost, damaged or restored from an older backup) is a device we
    /// enrolled: learn it again rather than telling it to wipe its enrolment.
    fn revoked_or_learned(&self, cert: &[u8], info: &CertInfo) -> io::Result<bool> {
        let in_crl = self.0.anchor.verify_with(cert, true).is_err();
        let mut st = self.0.lists.lock_ok();
        let known = st.devices.iter().find(|r| r.info.serial == info.serial);
        let revoked =
            in_crl || st.denied.contains(&info.fingerprint) || known.is_some_and(|r| r.revoked);
        if known.is_none() && !revoked {
            idn_open_protocol::log::log(&format!(
                "trust: {:?} ({}) was missing from devices.tsv; added again from its certificate",
                info.name, info.fingerprint
            ));
            st.devices.push(Record {
                info: CertInfo {
                    name: display_name(&info.name),
                    ..info.clone()
                },
                revoked: false,
                withdrawn: false,
            });
            drop(st);
            self.save()?;
        }
        Ok(revoked)
    }

    /// An enrolled device listed online, with the current CRL to send it: its writer and
    /// connection id. `None` when it was revoked meanwhile.
    /// Registered first, then sent the current CRL outside the state lock. A newer
    /// CRL pushed in between may arrive first; the older one brings the device nothing new.
    /// Checked again under the lock that lists it online, the one a revocation takes:
    /// one between the check before and here would find no session to close, and this
    /// one would stay open (as `node_stream` does).
    #[allow(clippy::type_complexity)]
    fn go_online(
        &self,
        tls: &TcpStream,
        info: &CertInfo,
        peer: Option<IpAddr>,
    ) -> io::Result<Option<(Arc<Mutex<TcpStream>>, u64, String)>> {
        tls.set_write_timeout(Some(idn_open_protocol::transport::WRITE_TIMEOUT))?;
        let w = Arc::new(Mutex::new(tls.try_clone()?));
        // The lists stay held while it is put online: a revocation is then either seen
        // here, or finds it online and ends its session.
        let st = self.0.lists.lock_ok();
        let revoked_now = st.denied.contains(&info.fingerprint)
            || st
                .devices
                .iter()
                .any(|r| r.info.serial == info.serial && r.revoked);
        if revoked_now {
            return Ok(None);
        }
        let mut up = self.0.sessions.lock_ok();
        let id = up.next_conn;
        up.next_conn += 1;
        up.online.push((info.fingerprint.clone(), id, w.clone()));
        up.peers.insert(id, peer);
        let crl = format!(r#"<idn_crl crl="{}"/>"#, b64(&st.crl_der));
        Ok(Some((w, id, crl)))
    }

    /// An enrolled device's session once online: the CRL and the site's options sent, then
    /// its messages served until it leaves, closes, or is revoked.
    fn enrolled_messages(&self, tls: &TcpStream, crl: &str, mut e: Enrolled) -> io::Result<()> {
        proto::send(&mut *e.w.lock_ok(), crl)?;
        // The site's options, if any (§E.20.4).
        let options = {
            let st = self.0.options.lock_ok();
            (st.options.version > 0).then(|| st.options.to_xml())
        };
        if let Some(o) = options {
            proto::send(&mut *e.w.lock_ok(), &o)?;
        }
        // Inside TLS nothing follows a message that must stay unread: buffered reads.
        let mut rd = io::BufReader::new(tls.try_clone()?);
        let w: &Mutex<TcpStream> = e.w;
        std::thread::scope(|s| {
            let (to, messages) = std::sync::mpsc::sync_channel(WAITING);
            let reader = std::thread::Builder::new()
                .name("idn-trust-in".into())
                .spawn_scoped(s, move || read_messages(&mut rd, w, &to))?;
            // (Also when serving panics: the reader is waited for.)
            let _end = ShutAtEnd(tls);
            for m in &messages {
                // Revoked meanwhile (taken off `online`, told): nothing more it says is
                // served, an administrator's request least of all; the session ends.
                if !self
                    .0
                    .sessions
                    .lock_ok()
                    .online
                    .iter()
                    .any(|(_, id, _)| *id == e.conn_id)
                {
                    return Ok(());
                }
                if !self.enrolled_message(&mut e, &m)? {
                    return Ok(());
                }
            }
            reader.join().unwrap_or(Ok(()))
        })
    }

    /// One message of an enrolled device's session. False when the session ends.
    fn enrolled_message(&self, e: &mut Enrolled, m: &Element) -> io::Result<bool> {
        match m.name.as_str() {
            // A machine asks for its newest release (idn-node.md §N.42).
            "idn_update_check" if e.gate.notice(&e.info.fingerprint) => {
                let short = |k: &str| {
                    m.attr(k)
                        .unwrap_or("")
                        .chars()
                        .take(120)
                        .collect::<String>()
                };
                self.event(AuthorityEvent::UpdateCheck {
                    fingerprint: e.info.fingerprint.clone(),
                    product: short("product"),
                    version: short("version"),
                });
            }
            // A client's pairing relayed by this machine (idn-node.md §N.42.3):
            // held for the host; refused at once when it can't be.
            "idn_key_request" => {
                // At the device's rate: each is an event for the host, as each withdrawal
                // of one is, and a device asking and withdrawing without end pushed the
                // host's other events out.
                let reply = if e.gate.key_request(&e.info.fingerprint) {
                    self.key_requested(m, e.conn_id, &e.info)
                } else {
                    Some(key_requests::key_request_limited(m))
                };
                if let Some(reply) = reply {
                    e.send(&reply.to_xml())?;
                }
            }
            // A relayed request taken back by its relay (§N.42.3).
            "idn_key_withdraw" => {
                self.key_withdrawn(m.attr("req"), e.conn_id);
            }
            // The pairing code this relay shows (idn-node.md §N.42.3):
            // made by the site, sent back.
            "idn_pairing_code" => self.on_pairing_code(e, m)?,
            // This machine leaves the site (idn-node.md §N.42).
            "idn_leave" => {
                if let Err(err) = self.left(&e.info) {
                    idn_open_protocol::log::log(&format!(
                        "site authority: a machine leaving: {err}"
                    ));
                }
                // (Its certificate revoked: the session ends here, its endpoint
                // and reports with it.)
                return Ok(false);
            }
            // A named API key used on this device (idn-node.md §N.42).
            "idn_key_used" => {
                let key = m.attr("key").unwrap_or("");
                if !key.is_empty()
                    && key.len() <= 64
                    && key.bytes().all(|b| b.is_ascii_alphanumeric())
                    && e.gate.notice(&e.info.fingerprint)
                {
                    self.event(AuthorityEvent::KeyUsed {
                        key: key.to_owned(),
                        machine: e.info.name.clone(),
                    });
                }
            }
            // The site's audio transmitters and their channel counts, from the
            // machines' reports (§E.12.12): what a desk's routing view shows of
            // the network's sources.
            "idn_site_transmitters" => {
                let reply = nodes::site_transmitters(&self.node_reports());
                e.send(&reply.to_xml())?;
            }
            // The directory of channel endpoints (§E.12.2).
            "idn_endpoint" => self.on_endpoint(e, m),
            // An IDN Node's report (idn-node.md §N.11.2): the shared report type's element
            // (`node::report`, what the Node and Android write and the Site Manager reads).
            idn_open_protocol::node::report::ELEMENT => {
                e.gate.node = true;
                self.0.sessions.lock_ok().node_reports.insert(
                    e.conn_id,
                    (
                        e.info.fingerprint.clone(),
                        Arc::new(m.clone()),
                        Instant::now(),
                        e.address,
                    ),
                );
            }
            // A Node's crash report (idn-node.md §N.16): kept once, by device.
            // (Crash reports and alerts: at the session's notice rate.)
            "idn_node_crash" if e.gate.notice(&e.info.fingerprint) => {
                if let Err(err) = keep_report(&self.0.dir, &e.info.fingerprint, m) {
                    idn_open_protocol::log::log(&format!(
                        "site: a crash report from {}: {err}",
                        e.info.fingerprint
                    ));
                }
            }
            // A program's alert, through its Node (idn-site-manager.md §SM.7.1).
            // (One sent again after a lost connection takes nothing of the notice rate.)
            "idn_node_alert"
                if !self.0.alerts.known(&e.info.fingerprint, m)
                    && e.gate.notice(&e.info.fingerprint) =>
            {
                self.0.alerts.take(&e.info.fingerprint, m);
            }
            // A Node's message for the application (remote support's audit,
            // idn-site-manager.md §SM.10.7): a Node's session only, rate-limited.
            "idn_node_message" => self.node_message(&e.info.fingerprint, m, &mut e.gate),
            "idn_node_set_result" => {
                if let Some(id) = m.attr("id").and_then(|i| i.parse::<u64>().ok()) {
                    let mut st = self.0.sessions.lock_ok();
                    // Only the machine it was sent to, for a setting still waited for:
                    // any enrolled device could otherwise answer for another, or
                    // fill this with answers nobody waits for.
                    if st.node_pending.get(&id) == Some(&e.info.fingerprint) {
                        st.node_results.insert(id, m.clone());
                    }
                    drop(st);
                    let (_, cv) = &self.0.events;
                    cv.notify_all();
                }
            }
            // The revocations it holds that the site's list lacked (§E.10.6).
            "idn_crl" => self.on_held_crl(e, m),
            // A certificate for the machine's HTTPS ports (§E.10.11): one every
            // 10 s at most a connection (signing isn't free).
            "idn_lan_cert" => self.on_lan_cert(e, m)?,
            "idn_directory" => {
                let list = {
                    let devices = super::device_count(&self.0.lists.lock_ok());
                    let mut st = self.0.sessions.lock_ok();
                    st.directory_subs.insert(e.conn_id);
                    let mut list = Element::new("idn_directory_result")
                        .with_attr("devices", &devices.to_string());
                    list.children = st.endpoints.values().map(Endpoint::element).collect();
                    list
                };
                e.send(&list.to_xml())?;
            }
            _ => {}
        }
        Ok(true)
    }

    /// `idn_pairing_code`: the pairing code this relay shows (idn-node.md §N.42.3).
    fn on_pairing_code(&self, e: &Enrolled, m: &Element) -> io::Result<()> {
        // Only to a machine marked as a pairing relay.
        let reply = if self.is_relay(&e.info.fingerprint) {
            let (code, until, left) = self.pairing_code_for(&e.info.fingerprint);
            Element::new("idn_pairing_code_result")
                .with_attr("req", m.attr("req").unwrap_or(""))
                .with_attr("code", &code)
                .with_attr("until", &until.to_string())
                .with_attr("left", &left.to_string())
        } else {
            Element::new("idn_pairing_code_result")
                .with_attr("req", m.attr("req").unwrap_or(""))
                .with_attr(
                    "error",
                    "this machine isn't a pairing relay: mark it as one in the Site Manager",
                )
                // (`code` here is the pairing code.)
                .with_attr("refusal", Code::NotAllowed.as_str())
        };
        e.send(&reply.to_xml())
    }

    /// `idn_endpoint`: the device's channel endpoint in the directory (§E.12.2), or
    /// withdrawn (port 0).
    fn on_endpoint(&self, e: &Enrolled, m: &Element) {
        let conn_id = e.conn_id;
        let port = m.attr("port").and_then(|p| p.parse::<u16>().ok());
        if let (Some(port @ 1..), Some(address)) = (port, e.address) {
            let ep = Endpoint {
                info: e.info.clone(),
                address,
                port,
                tcp: matches!(m.attr("tcp"), Some("1" | "true")),
            };
            self.0
                .sessions
                .lock_ok()
                .endpoints
                .insert(conn_id, ep.clone());
            self.directory_changed(vec![ep.element()], conn_id);
        } else if port == Some(0) {
            // Withdrawn (its channel ended).
            let gone = self.0.sessions.lock_ok().drop_endpoint(conn_id);
            if let Some(g) = gone {
                self.directory_changed(vec![g], conn_id);
            }
        }
    }

    /// `idn_crl` from a device: the revocations it holds, of which the site takes back what
    /// it lost ([`Authority::take_back`]) and revokes those machines again.
    fn on_held_crl(&self, e: &mut Enrolled, m: &Element) {
        // Signatures are checked: a device sending list after list waits, alone.
        if let Some(t) = e.last_crl {
            std::thread::sleep(CRL_EVERY.saturating_sub(t.elapsed()));
        }
        e.last_crl = Some(Instant::now());
        let held = m.attr("crl").and_then(unb64).unwrap_or_default();
        let taken = match self.take_back(&held) {
            Ok(taken) if taken.is_empty() => return,
            Ok(taken) => taken,
            Err(err) => {
                if !std::mem::replace(&mut e.bad_crl, true) {
                    idn_open_protocol::log::log(&format!(
                        "trust: the revocation list {:?} ({}) holds isn't one of this site's: {err}",
                        e.info.name, e.info.fingerprint
                    ));
                }
                return;
            }
        };
        // (Told first: the application's audit has where they came from, then each.)
        self.event(AuthorityEvent::TakenBack {
            name: e.info.name.clone(),
            fingerprint: e.info.fingerprint.clone(),
            taken: taken.clone(),
        });
        for fp in &taken.machines {
            match self.revoke(fp) {
                Ok(()) => {}
                // (No active certificate here, or the application was first: denied.)
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => idn_open_protocol::log::log(&format!("trust: revoking {fp}: {err}")),
            }
        }
    }

    /// `idn_lan_cert`: a certificate for the machine's HTTPS ports (§E.10.11), one every
    /// 10 s at most a connection.
    fn on_lan_cert(&self, e: &mut Enrolled, m: &Element) -> io::Result<()> {
        if e.last_lan.is_some_and(|t: Instant| t.elapsed() < LAN_EVERY) {
            let reply = Element::new("idn_lan_cert")
                .with_attr("error", "asked again too soon")
                .with_attr("code", Code::TooMany.as_str());
            return e.send(&reply.to_xml());
        }
        e.last_lan = Some(Instant::now());
        let reply = match self.issue_lan(e.cert, &e.info, m, e.address) {
            Ok(der) => Element::new("idn_lan_cert").with_attr("cert", &b64(&der)),
            Err(err) => {
                idn_open_protocol::log::log(&format!(
                    "trust: no HTTPS certificate for {:?}: {err}",
                    e.info.name
                ));
                Element::new("idn_lan_cert")
                    .with_attr("error", &err.to_string())
                    .with_attr("code", code_of(&err).as_str())
            }
        };
        e.send(&reply.to_xml())
    }

    /// An enrolled device's session ended: its relayed key requests dropped, and it is
    /// taken off the online list, the Node reports, the directory's subscribers and the
    /// directory.
    fn enrolled_gone(&self, conn_id: u64) {
        self.drop_key_requests(Some(conn_id));
        let gone = {
            let mut st = self.0.sessions.lock_ok();
            st.online.retain(|(_, id, _)| *id != conn_id);
            st.peers.remove(&conn_id);
            st.node_reports.remove(&conn_id);
            st.directory_subs.remove(&conn_id);
            st.drop_endpoint(conn_id)
        };
        if let Some(g) = gone {
            self.directory_changed(vec![g], conn_id);
        }
    }
}

/// An enrolled device's connection, taken off the lists as this goes.
struct Gone<'a>(&'a Authority, u64);

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        self.0.enrolled_gone(self.1);
    }
}

/// An enrolled device's trust session (§E.10.2), as its messages are served.
struct Enrolled<'a> {
    w: &'a Arc<Mutex<TcpStream>>,
    conn_id: u64,
    cert: &'a [u8],
    /// The device's certificate.
    info: CertInfo,
    address: Option<IpAddr>,
    /// When it was last given an HTTPS certificate (one every `LAN_EVERY` at most).
    last_lan: Option<Instant>,
    /// When a revocation list of its was last looked at (one every [`CRL_EVERY`] at most).
    last_crl: Option<Instant>,
    /// It offered one that isn't the site's: said once.
    bad_crl: bool,
    /// Its `idn_node_message`s: a Node's only, at a limited rate.
    gate: super::node_traffic::MessageGate,
}

impl Enrolled<'_> {
    /// A message to the device.
    fn send(&self, xml: &str) -> io::Result<()> {
        proto::send_or_shut(&mut self.w.lock_ok(), xml)
    }
}
