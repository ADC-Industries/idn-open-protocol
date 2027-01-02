//! The membership's state, identity and stored credentials; options and the CRL as they come.

use super::*;

/// State changes kept for [`Enrollment::recv`] until taken.
pub(super) const EVENTS_KEPT: usize = 64;

impl Enrollment {
    /// The current state.
    pub fn state(&self) -> TrustState {
        self.state.lock_ok().clone()
    }

    /// Why the server given by name can't be reached yet: its name can't be looked up. It is
    /// looked up again by itself, and this is `None` once it was. (An enrolled device's
    /// state is `Enrolled` meanwhile, not connected; another's says this as its error.)
    pub fn lookup_error(&self) -> Option<String> {
        self.lookup_error.lock_ok().clone()
    }

    /// The next state change, waiting up to `timeout` (the last 64 are kept).
    pub fn recv(&self, timeout: Duration) -> Option<TrustState> {
        let (q, cv) = &self.events;
        let mut q = q.lock_ok();
        if q.is_empty() {
            q = cv
                .wait_timeout(q, timeout)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        q.pop_front()
    }

    /// Asks the authority again now instead of at the next retry (a "Try again" button).
    /// Useful when denied or revoked and the operator has cleared this device, or when
    /// waiting for the pairing window. Devices retry by themselves anyway: every minute
    /// when denied or revoked, every few seconds while waiting for pairing; but not one
    /// started with a join code ([`start_with_code`](Self::start_with_code)), which joins
    /// without a code only once this is called.
    pub fn retry_now(&self) {
        // (Before the wait ends: what runs after it reads this.)
        self.only_with_code.store(false, Ordering::Relaxed);
        if let Some(h) = &self.node {
            h.send(Element::new("retry"));
        }
        self.end_wait();
    }

    /// The wait between two tries ends now.
    pub(super) fn end_wait(&self) {
        self.kick.store(true, Ordering::Release);
    }

    /// This device's key fingerprint, as the authority lists it.
    pub fn fingerprint(&self) -> String {
        self.key.fingerprint()
    }

    /// The `link/1` mode `open` identity made from this device's key (§E.11.4).
    pub(crate) fn open_identity(&self) -> Option<Arc<crate::link::Identity>> {
        if let Some(i) = self.open_identity.get() {
            return Some(i.clone());
        }
        let i = crate::link::Identity::from_key(self.key.clone()).ok()?;
        Some(self.open_identity.get_or_init(|| i).clone())
    }

    /// The device's name, as enrolled.
    pub fn name(&self) -> &str {
        &self.cfg.name
    }

    /// The Discovery Server hosting the authority: the IDN Node's, followed as it changes,
    /// or this membership's own.
    pub(crate) fn list_server(&self) -> io::Result<crate::discovery::ListServer> {
        use crate::discovery::ListServer;
        Ok(match self.node_list() {
            Some(node) => ListServer::Node(node),
            None => ListServer::Fixed(crate::discovery::ds::server_addr(
                &self.cfg.discovery_server,
            )?),
        })
    }

    /// Sends on the trust session; whether it went (no session: not).
    pub(super) fn trust_send(&self, xml: &str) -> bool {
        match self.trust_writer.lock_ok().as_mut() {
            Some(w) => proto::send_or_shut(w, xml).is_ok(),
            None => false,
        }
    }

    #[doc(hidden)]
    pub fn site_key(&self) -> Option<Arc<SiteKey>> {
        self.site.read_ok().clone()
    }

    /// A newer options document replaces the one held (§E.20.4).
    pub(super) fn apply_options(&self, m: &Element) {
        if let Some(o) = super::super::options::SiteOptions::from_element(m) {
            let ca = self
                .creds()
                .map(|c| c.anchor.ca_fp.clone())
                .unwrap_or_default();
            let taken = Arc::new(o);
            let new_site = {
                let mut cur = self.options.lock_ok();
                let mut from = self.options_ca.lock_ok();
                // Another site's (or of a site not known before): taken whatever its version.
                let new_site = !ca.is_empty() && *from != ca;
                if taken.version <= cur.version && !new_site {
                    return;
                }
                if new_site {
                    from.clone_from(&ca);
                }
                *cur = taken.clone();
                self.options_cv.notify_all();
                new_site
            };
            // Kept with the options let go: whoever reads them doesn't wait for the disk.
            // (One after the other: only the trust connection's thread writes them. Whole:
            // the authority sends them again at each connection anyway.)
            if self.node.is_none() {
                let _ = idn_common::fsutil::write(self.path("options.xml"), taken.to_xml());
                if new_site {
                    let _ = idn_common::fsutil::write(self.path("options.ca"), ca.as_bytes());
                }
            }
            taken.warn_unknown();
        }
    }

    /// A new CRL: our own certificate in it means revoked; sessions with peers revoked now are
    /// closed (§E.10.6). Returns false when this device itself is revoked.
    pub(super) fn apply_crl(&self, creds: &DeviceCreds, der: &[u8]) -> io::Result<bool> {
        if let Some(crl) = creds.anchor.accept_crl(der)? {
            if self.node.is_none() {
                // (With what an older one lists beside it: a start reads all of it back.)
                let _ = idn_common::fsutil::write_private(&self.path("crl.der"), &crl.der);
            }
            return Ok(self.crl_taken(creds, &crl));
        }
        Ok(true)
    }

    /// The revocations this device holds, up the trust connection, unless the site is known
    /// to have them all: a site restored from a backup takes back what its own list lacks
    /// (§E.10.6). Looked at as the site's list comes (first thing on every connection, and at
    /// each change) and as this device's own grows; the same lists go once a connection.
    pub(super) fn offer_crl(&self, creds: &DeviceCreds) {
        // (What a message has room for, in base64.)
        const MOST: usize = (proto::MAX_MESSAGE - 64) / 4 * 3;
        let messages: Vec<String> = {
            let held = creds.anchor.crl.read_ok();
            let mut offered = self.crl_offered.lock_ok();
            if held.der.is_empty() || *offered == held.der {
                return;
            }
            offered.clone_from(&held.der);
            held.in_messages(MOST)
                .into_iter()
                .map(|der| format!(r#"<idn_crl crl="{}"/>"#, b64(der)))
                .collect()
        };
        for m in messages {
            if !self.trust_send(&m) {
                return;
            }
        }
    }

    /// The site sent its revocation list `der`, looked at already: whether this device holds
    /// more, which it then offers.
    pub(super) fn site_has_crl(&self, creds: &DeviceCreds, der: &[u8]) {
        if creds.anchor.crl.read_ok().der == der {
            *self.crl_offered.lock_ok() = der.to_vec();
        }
        self.offer_crl(creds);
    }

    /// What a newer revocation list means here, however it came (the trust connection,
    /// the Node, the folder's file): this device's own certificate in it, revoked (false);
    /// sessions with peers it revokes closed (§E.10.6).
    pub(super) fn crl_taken(&self, creds: &DeviceCreds, crl: &super::super::pki::Crl) -> bool {
        if creds
            .anchor
            .verify_with(&creds.cert_der, false)
            .is_ok_and(|me| crl.revokes(&me))
        {
            self.forget_creds();
            self.set(TrustState::Revoked);
            return false;
        }
        self.sessions.lock_ok().retain(|(peer, sock)| {
            if crl.revokes(peer) {
                let _ = sock.shutdown(std::net::Shutdown::Both);
                false
            } else {
                true
            }
        });
        true
    }

    /// TLS credentials, once enrolled.
    #[doc(hidden)]
    pub fn creds(&self) -> Option<Arc<DeviceCreds>> {
        self.creds.read_ok().clone()
    }

    /// This device's name in the site, once enrolled: its certificate's, which is the
    /// name it asked with or the one the operator gave as it was approved
    /// ([`Authority::approve`](crate::trust::Authority::approve)).
    pub fn name_in_site(&self) -> Option<String> {
        let c = self.creds()?;
        c.anchor
            .verify_with(&c.cert_der, false)
            .ok()
            .map(|i| i.name)
    }

    /// The first 16 hex digits of the site CA's fingerprint, once enrolled (`x_idn_ca`).
    pub fn ca_id(&self) -> Option<String> {
        self.creds().map(|c| c.anchor.ca_id().to_owned())
    }

    pub(super) fn set(&self, st: TrustState) {
        let mut cur = self.state.lock_ok();
        if *cur != st {
            *cur = st.clone();
            let (q, cv) = &self.events;
            let mut q = q.lock_ok();
            // Most holders only read `state` and never take these: the oldest go (
            // a link that dropped and came back grew the queue for good).
            if q.len() >= EVENTS_KEPT {
                q.pop_front();
            }
            q.push_back(st);
            cv.notify_all();
        }
    }

    pub(super) fn path(&self, f: &str) -> PathBuf {
        self.cfg.state_dir.join(f)
    }

    /// The site certificate and the site's CA from its folder, if they are there; ones that
    /// can't be read are said ([`Self::no_certificate`]).
    pub(super) fn load_creds(&self) {
        // `None`: not there.
        let read = |f: &str| match std::fs::read(self.path(f)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{f}: {e}")),
        };
        let (cert, ca) = match (read("device.crt"), read("ca.crt")) {
            (Ok(Some(cert)), Ok(Some(ca))) => (cert, ca),
            (Err(why), _) | (_, Err(why)) => return self.set_creds_unread(Some(why)),
            _ => return self.set_creds_unread(None),
        };
        let anchor = match Anchor::new(ca) {
            Ok(a) => a,
            Err(e) => return self.set_creds_unread(Some(format!("ca.crt: {e}"))),
        };
        let (held, bad) = match std::fs::read(self.path("crl.der")) {
            Ok(der) => anchor.accept_kept(&der),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (None, None),
            Err(e) => (None, Some(e)),
        };
        if let Some(e) = bad {
            crate::log::log(&format!(
                "trust: {}: {e}: only what can be read of it counts until the site sends its list",
                self.path("crl.der").display()
            ));
        }
        if let Some(crl) = held
            && anchor
                .verify_with(&cert, false)
                .is_ok_and(|me| crl.revokes(&me))
        {
            // Revoked while it was off (the list came by the link, which has no other
            // way to say so): no credentials (it started as enrolled).
            self.forget_creds();
            self.set(TrustState::Revoked);
            return;
        }
        let key = match KeyFile::load_or_create(&self.path("device.key")) {
            Ok(k) => k,
            Err(e) => return self.set_creds_unread(Some(format!("device.key: {e}"))),
        };
        self.set_creds_unread(None);
        let creds = Arc::new(DeviceCreds {
            key,
            cert_der: cert,
            anchor: Arc::new(anchor),
        });
        self.load_lan_cert(&creds);
        *self.creds.write_ok() = Some(creds);
    }

    /// Why the certificate can't be read (`None`: it can, or there is none); logged as it
    /// starts, not at every look.
    fn set_creds_unread(&self, why: Option<String>) {
        let was = std::mem::replace(&mut *self.creds_unread.lock_ok(), why.clone());
        if let (Some(why), None) = (why, was) {
            crate::log::log(&format!(
                "trust: the site certificate in its folder can't be read ({why}); tried again"
            ));
        }
    }

    /// Why there is no certificate after [`Self::load_creds`]: none there, or not readable.
    pub(super) fn no_certificate(&self) -> String {
        match &*self.creds_unread.lock_ok() {
            Some(why) => format!("the site certificate in its folder can't be read: {why}"),
            None => "no site certificate in its folder".into(),
        }
    }

    pub(super) fn forget_creds(&self) {
        *self.creds.write_ok() = None;
        self.forget_lan_cert();
        if self.node.is_none() {
            let _ = std::fs::remove_file(self.path("device.crt"));
        }
    }

    /// Nobody but the background thread holds this enrollment any more, or it was told
    /// to stop: its waits end.
    pub(super) fn abandoned(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.me.get().is_some_and(|w| w.strong_count() <= 1)
    }
}
