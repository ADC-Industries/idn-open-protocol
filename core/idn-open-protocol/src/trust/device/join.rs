//! Starting a membership and joining: typed codes, confirmation, the join loop's thread.

use super::*;
use idn_common::backoff::Backoff;

impl Enrollment {
    /// Loads (or creates) this device's identity and starts talking to the authority in
    /// the background. Fails only if the state directory can't be used. A server name that
    /// can't be looked up is no failure: it is looked up again until it can, and the state
    /// ([`TrustState::Error`], or not connected once enrolled) and
    /// [`lookup_error`](Self::lookup_error) say so meanwhile.
    pub fn start(cfg: EnrollmentConfig) -> io::Result<Arc<Self>> {
        let site = cfg
            .passphrase
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(SiteKey::from_passphrase)
            .transpose()?;
        Self::start_with_site_key(cfg, site)
    }

    /// As [`Enrollment::start`] with the passphrase's key already derived (the IDN Node
    /// keeps the key, not the passphrase); `cfg.passphrase` is ignored.
    #[doc(hidden)]
    pub fn start_with_site_key(
        cfg: EnrollmentConfig,
        site: Option<Arc<SiteKey>>,
    ) -> io::Result<Arc<Self>> {
        Self::start_inner(cfg, site, false)
    }

    /// As [`Enrollment::start_with_site_key`], with [`Enrollment::confirm_codes`] on from
    /// the start: set after, the join's thread could take a quick approval before it was
    pub fn start_confirming(
        cfg: EnrollmentConfig,
        site: Option<Arc<SiteKey>>,
    ) -> io::Result<Arc<Self>> {
        Self::start_inner(cfg, site, true)
    }

    fn start_inner(
        cfg: EnrollmentConfig,
        site: Option<Arc<SiteKey>>,
        confirm: bool,
    ) -> io::Result<Arc<Self>> {
        std::fs::create_dir_all(&cfg.state_dir)?;
        let key = KeyFile::load_or_create(&cfg.state_dir.join("device.key"))?;
        // No server: a membership held from its files alone (a machine that joined over
        // the link, §N.44): its certificate and the site's CA, revocations as the link
        // brings them ([`Enrollment::reload_crl`]), no connection to an authority.
        let with_server = !cfg.discovery_server.trim().is_empty();
        let options_path = cfg.state_dir.join("options.xml");
        let e = Arc::new(Enrollment {
            node: None,
            node_interface: None,
            open_identity: std::sync::OnceLock::new(),
            endpoint: Mutex::new(None),
            directory: Mutex::new(None),
            site_devices: Mutex::new(None),
            site_txs: Mutex::new((Vec::new(), None)),
            trust_writer: Mutex::new(None),
            cfg,
            key,
            site: RwLock::new(site),
            creds: RwLock::new(None),
            state: Mutex::new(TrustState::Starting),
            lookup_error: Mutex::new(None),
            creds_unread: Mutex::new(None),
            events: Default::default(),
            sessions: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            me: Default::default(),
            options: Mutex::new(Arc::new(
                // (One that can't be read is set aside and said; the site sends its
                // options again once connected.)
                idn_common::fsutil::load_saved(&options_path, |b| {
                    super::super::options::SiteOptions::from_xml(std::str::from_utf8(b).ok()?)
                })
                .unwrap_or_else(|why| {
                    crate::log::log(&format!("site options: {why}"));
                    None
                })
                .unwrap_or_default(),
            )),
            options_ca: Mutex::new(
                std::fs::read_to_string(options_path.with_extension("ca"))
                    .map(|t| t.trim().to_owned())
                    .unwrap_or_default(),
            ),
            options_cv: Condvar::new(),
            key_answers: Mutex::new((1, Default::default())),
            pairing_codes: Default::default(),
            key_code_wrong: Default::default(),
            kick: AtomicBool::new(false),
            node_require: AtomicBool::new(false),
            node_sets: Default::default(),
            pairs: Default::default(),
            pair_uses: Default::default(),
            pair_sessions: Default::default(),
            confirm_codes: AtomicBool::new(confirm),
            confirmation: Default::default(),
            typed_code: Mutex::new(None),
            code_in_use: Mutex::new(None),
            code_tried: AtomicBool::new(false),
            site_mode: Mutex::new(None),
            lan: Default::default(),
        });
        let _ = e.me.set(Arc::downgrade(&e));
        e.load_creds();
        if with_server {
            let weak = Arc::downgrade(&e);
            std::thread::Builder::new()
                .name("idn-trust".into())
                .spawn(move || run(weak))?;
        } else if e.creds().is_some() {
            e.set(TrustState::Enrolled { connected: false });
        } else if e.state() != TrustState::Revoked {
            e.set(TrustState::Error(e.no_certificate()));
            let weak = Arc::downgrade(&e);
            std::thread::Builder::new()
                .name("idn-trust-files".into())
                .spawn(move || look_for_certificate(weak))?;
        }
        Ok(e)
    }

    /// What looking up the server's name gave: `why` it can't be, or `None` once it can.
    /// Said once as it starts and once as it ends.
    fn looked_up(&self, why: Option<&io::Error>) {
        let server = &self.cfg.discovery_server;
        let text = why.map(|e| format!("the site's server {server} can't be looked up: {e}"));
        let was = std::mem::replace(&mut *self.lookup_error.lock_ok(), text.clone());
        match (text, was) {
            (Some(text), was) => {
                if was.is_none() {
                    crate::log::log(&format!("trust: {text}; looked up again until it can be"));
                }
                // (A certificate put in its folder meanwhile counts all the same.)
                if self.creds().is_none() {
                    self.load_creds();
                }
                if self.creds().is_some() {
                    self.set(TrustState::Enrolled { connected: false });
                } else if self.state() != TrustState::Revoked {
                    self.set(TrustState::Error(text));
                }
            }
            (None, Some(_)) => {
                crate::log::log(&format!("trust: the site's server {server} is found now"));
                if matches!(self.state(), TrustState::Error(_)) {
                    self.set(TrustState::Starting);
                }
            }
            (None, None) => {}
        }
    }

    /// The revocation list in its folder (`crl.der`) read again: a membership held from
    /// its files gets newer ones from the link. A newer one counts as one from the trust
    /// connection does: live sessions with peers it revokes are closed, and this device's
    /// own serial in it ends the membership ([`TrustState::Revoked`]); it was only kept
    /// for later handshakes.
    pub fn reload_crl(&self) {
        let Some(c) = self.creds() else { return };
        if let Ok(der) = std::fs::read(self.path("crl.der"))
            && let Ok(Some(crl)) = c.anchor.accept_crl(&der)
        {
            self.crl_taken(&c, &crl);
        }
    }

    /// The site said over the machine's link that it revoked this device, whose certificate
    /// it holds from its files: the membership ends as one named in the revocation list does
    /// ([`TrustState::Revoked`]). Nothing without a certificate.
    pub fn told_revoked(&self) {
        if self.creds().is_some() {
            self.forget_creds();
            self.set(TrustState::Revoked);
        }
    }

    /// Joins by code wait for this device's person to confirm the code
    /// ([`TrustState::ConfirmCode`], [`confirm_code`](Self::confirm_code)) before the site is
    /// trusted: the IDN Node turns it on for its machine.
    pub fn confirm_codes(&self, on: bool) {
        self.confirm_codes.store(on, Ordering::Relaxed);
    }

    /// This device's person's answer: the authority shows the same code (`matches`), or
    /// not (the join stops).
    pub fn confirm_code(&self, matches: bool) {
        *self.confirmation.0.lock_ok() = Some(matches);
        self.confirmation.1.notify_all();
    }

    /// Joins with a code the site's Site Manager issued (§E.10.10): `"482 913"` or
    /// `"482913"`. Used for the next join, at once (a join waiting for approval gives way
    /// to it); once, whatever the answer. Refused when it isn't six digits, when this
    /// membership is the IDN Node's (type it there), or once enrolled.
    pub fn join_with_code(&self, code: &str) -> io::Result<()> {
        let code = super::super::codes::normalize(code).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a join code is six digits")
        })?;
        if self.node.is_some() {
            return Err(err(
                "this membership is the IDN Node's: type the code there",
            ));
        }
        if self.creds().is_some() {
            return Err(io::Error::other(
                idn_common::code::Code::InSite.why("already in the site"),
            ));
        }
        *self.typed_code.lock_ok() = Some(code);
        // Until the site answers: no earlier answer shown as this code's.
        self.set(TrustState::Starting);
        self.retry_now();
        Ok(())
    }

    /// The site's join mode, as its authority said when last asked (`None`: not known
    /// yet).
    pub fn site_join_mode(&self) -> Option<super::super::JoinMode> {
        *self.site_mode.lock_ok()
    }

    /// One join. The site's answer uses the typed code up (each try costs one of its
    /// five); a connection lost before one keeps it for the next try (it was
    /// taken at the start, a join cut short under load left the device waiting for
    /// approval with the code gone). Not once a code challenge was answered: the code was
    /// tried then, and an authority that ended each join there had it tried against four
    /// new guesses every few seconds, without end, a right guess joining the device to its
    /// site with nobody asked. The person types the code again.
    fn join_once(&self, server: SocketAddr) -> io::Result<JoinOutcome> {
        self.code_tried.store(false, Ordering::Relaxed);
        let r = self.join(server);
        let used = self.code_in_use.lock_ok().take();
        let tried = self.code_tried.swap(false, Ordering::Relaxed);
        if tried
            || r.as_ref()
                .is_ok_and(|o| !matches!(o, JoinOutcome::NoAuthority))
        {
            let mut t = self.typed_code.lock_ok();
            if *t == used {
                *t = None;
            }
        }
        match r {
            Err(e) if tried && !e.get_ref().is_some_and(|i| i.is::<CodeTyped>()) => {
                Err(io::Error::new(
                    e.kind(),
                    format!(
                        "the join ended while the site checked the code ({e}): type the code again"
                    ),
                ))
            }
            r => r,
        }
    }
}

/// The longest a device waits before it joins again because the authority said "too many
/// wrong codes", whatever the wait the authority names.
const CODE_LIMITED_MOST: Duration = Duration::from_secs(24 * 3600);

/// How often a denied or revoked device asks again (so that clearing it on the authority
/// takes effect without restarting it: within 15 s).
const REFUSED_RETRY: Duration = Duration::from_secs(15);

/// The longest wait before an enrolled device connects again after its connection to the
/// authority ended, and how much of it is random: one to three seconds.
const RECONNECT: Duration = Duration::from_secs(3);
const RECONNECT_JITTER: f64 = 2.0 / 3.0;

/// The waits before a server's name that couldn't be looked up is looked up again: from the
/// first to the longest. (A machine switched on with its network, before the name server
/// answers, is in its site seconds later.)
const LOOKUP_AGAIN: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(60));

fn run(weak: std::sync::Weak<Enrollment>) {
    // (Every machine of a site came back the same two seconds after its Site Manager
    // started again, all in one instant.)
    let mut reconnect = Backoff::new(RECONNECT, RECONNECT).jitter(RECONNECT_JITTER);
    // The server's address, once its name was looked up (each connection looks a name up
    // again by itself from then on).
    let mut known: Option<SocketAddr> = None;
    let mut lookups = Backoff::new(LOOKUP_AGAIN.0, LOOKUP_AGAIN.1);
    loop {
        let Some(e) = weak.upgrade() else { return };
        if e.stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(server) = known else {
            let name = e.cfg.discovery_server.clone();
            // (Not held through the lookup, which may take seconds: one let go of ends.)
            drop(e);
            let found = crate::discovery::ds::server_addr(&name);
            let Some(e) = weak.upgrade() else { return };
            e.looked_up(found.as_ref().err());
            drop(e);
            match found {
                Ok(a) => known = Some(a),
                Err(_) if !pause(&weak, lookups.next()) => return,
                Err(_) => {}
            }
            continue;
        };
        let wait = match e.creds() {
            Some(creds) => {
                let r = e.session(server, creds);
                // Not connected from now (before the refusals below: a request made in
                // between is refused at once rather than left waiting).
                if e.state() != TrustState::Revoked {
                    e.set(TrustState::Enrolled { connected: false });
                }
                // Pairings relayed on that connection get no answer now: refused, so the
                // client can ask again (the site ended them as the connection closed).
                e.fail_waiting_keys("the connection to the site was lost: pair again");
                if e.state() == TrustState::Revoked {
                    // Ask again later (refused until the operator clears this device).
                    drop(e);
                    if !pause(&weak, REFUSED_RETRY) {
                        return;
                    }
                    continue;
                }
                e.set(TrustState::Enrolled { connected: false });
                if let Err(x) = r {
                    crate::log::log(&format!("trust: authority: {x}"));
                }
                reconnect.next()
            }
            // Not enrolled yet: a certificate in this membership's folder looked for
            // first. One the Node replaced (a settings change while a join waited) may have
            // been given it after this one started, in the same folder: this one's join
            // went on without the code, the certificate unseen, until a second code was
            // typed.
            None if {
                e.load_creds();
                e.creds().is_some()
            } =>
            {
                crate::log::log("trust: this device's certificate is in its folder now: enrolled");
                Duration::ZERO
            }
            None => match e.join_once(server) {
                Ok(JoinOutcome::Enrolled) => Duration::ZERO,
                Ok(JoinOutcome::Closed) => {
                    e.set(TrustState::WaitingForPairing);
                    Duration::from_secs(3)
                }
                Ok(JoinOutcome::Denied) => {
                    // A revoked device stays "Revoked" while refused; anything else "Denied".
                    if e.state() != TrustState::Revoked {
                        e.set(TrustState::Denied);
                    }
                    REFUSED_RETRY
                }
                Ok(JoinOutcome::NoAuthority) => {
                    e.set(TrustState::NoAuthority);
                    Duration::from_secs(30)
                }
                // The join ends (idn-node.md §N.11): asked for again only by the person
                // (Try again, `retry_now`).
                Ok(JoinOutcome::Unconfirmed) => {
                    e.set(TrustState::Error(
                        "the site's code wasn't confirmed on this computer: not joined (Try again to ask anew)".into(),
                    ));
                    Duration::from_secs(365 * 24 * 3600)
                }
                // The typed code's answers (§E.10.10): shown until the person types
                // another code or asks again (Try again), never tried again by itself (each
                // try costs one of the code's five).
                Ok(JoinOutcome::WrongCode(left)) => {
                    e.set(TrustState::WrongCode { left });
                    Duration::from_secs(365 * 24 * 3600)
                }
                Ok(JoinOutcome::CodeExpired) => {
                    e.set(TrustState::CodeExpired);
                    Duration::from_secs(365 * 24 * 3600)
                }
                // The site's mode may change: asked again now and then.
                Ok(JoinOutcome::CodeNeeded) => {
                    e.set(TrustState::CodeNeeded);
                    REFUSED_RETRY
                }
                Ok(JoinOutcome::CodeLimited(secs)) => {
                    // (The authority's number, not yet trusted: one past what a clock
                    // can add stopped this thread for good.)
                    let secs = secs.clamp(1, CODE_LIMITED_MOST.as_secs());
                    e.set(TrustState::Error(format!(
                        "too many wrong join codes from this computer: wait {} minutes",
                        secs.div_ceil(60)
                    )));
                    Duration::from_secs(secs)
                }
                // Another code typed: the join with it at once.
                Err(x) if x.get_ref().is_some_and(|i| i.is::<CodeTyped>()) => Duration::ZERO,
                Err(x) => {
                    e.set(TrustState::Error(x.to_string()));
                    Duration::from_secs(5)
                }
            },
        };
        drop(e);
        if !pause(&weak, wait) {
            return;
        }
    }
}

/// How often a membership held from its files alone looks for its certificate again.
const FILES_AGAIN: Duration = Duration::from_secs(3);

/// The thread of a membership held from its files alone that has no certificate: looks in
/// its folder until it does (or was revoked). (Looked at once, files that couldn't be read
/// for a moment left the machine out of its site until a restart.)
fn look_for_certificate(weak: std::sync::Weak<Enrollment>) {
    loop {
        std::thread::sleep(FILES_AGAIN);
        let Some(e) = weak.upgrade() else { return };
        if e.abandoned() {
            return;
        }
        e.load_creds();
        if e.creds().is_some() {
            crate::log::log("trust: this device's certificate is in its folder now: enrolled");
            e.set(TrustState::Enrolled { connected: false });
            return;
        }
        if e.state() == TrustState::Revoked {
            return;
        }
        e.set(TrustState::Error(e.no_certificate()));
    }
}
