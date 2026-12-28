//! Devices: the pairing window, approving and denying, relays, revocation, telling devices.

use super::*;

impl Authority {
    /// Opens the pairing window for `duration` ("Add device"). Requests that arrive while
    /// it is open are shown for approval; others are told to try later.
    /// At most a day: a larger value (from a UI or a remote admin) is cut to that rather
    /// than overflowing the clock.
    pub fn open_pairing(&self, duration: Duration) {
        self.open_pairing_until(duration);
    }

    /// [`open_pairing`](Self::open_pairing) for a caller that closes the window again
    /// itself, with [`close_pairing_opened`](Self::close_pairing_opened): when it ends.
    pub fn open_pairing_until(&self, duration: Duration) -> Instant {
        let until = Instant::now() + duration.min(MAX_PAIRING);
        self.0.joins.lock_ok().pairing_until = Some(until);
        until
    }

    /// Closes the pairing window; pending requests are cancelled.
    pub fn close_pairing(&self) {
        self.0.joins.lock_ok().pairing_until = None;
    }

    /// Closes the pairing window if it is still the one that ends at `until`: one opened
    /// again meanwhile (an administrator's "Add device") stays open.
    pub fn close_pairing_opened(&self, until: Instant) {
        let mut st = self.0.joins.lock_ok();
        if st.pairing_until == Some(until) {
            st.pairing_until = None;
        }
    }

    /// Whether the pairing window is open.
    pub fn pairing_open(&self) -> bool {
        self.0
            .joins
            .lock_ok()
            .pairing_until
            .is_some_and(|t| Instant::now() < t)
    }

    /// Requests waiting for a decision.
    pub fn pending(&self) -> Vec<JoinRequest> {
        self.0
            .joins
            .lock_ok()
            .pending
            .values()
            .filter(|p| p.decision.is_none())
            .map(|p| p.req.clone())
            .collect()
    }

    /// A device name as the site keeps it ([`approve`](Self::approve)): control and
    /// bidi characters made spaces, at most 128 characters, trimmed. For naming its Node
    /// the same.
    pub fn clean_name(raw: &str) -> String {
        display_name(raw)
    }

    /// Approves a pending request: the device gets its certificate at once. `name` is a
    /// name of the operator's (`None`, or empty: the one it asked with): its certificate
    /// carries that name, so the site's records, directory and the device itself
    /// ([`Enrollment::name_in_site`](idn_open_protocol::trust::Enrollment::name_in_site)) all have it.
    pub fn approve(&self, id: u64, name: Option<&str>) -> io::Result<()> {
        let name = name.map(display_name).filter(|n| !n.is_empty());
        self.decide(id, true, name)
    }

    /// Denies a pending request. The device is refused again automatically until
    /// [`clear_denied`](Authority::clear_denied).
    pub fn deny(&self, id: u64) -> io::Result<()> {
        self.decide(id, false, None)
    }

    fn decide(&self, id: u64, ok: bool, name: Option<String>) -> io::Result<()> {
        let mut st = self.0.joins.lock_ok();
        match st.pending.get_mut(&id) {
            Some(p) if p.decision.is_none() => {
                p.decision = Some(ok);
                p.name = name;
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no pending request {id}"),
            )),
        }
    }

    /// Marks machine `fingerprint` as a pairing relay, or not. Only a
    /// relay gets the site's pairing codes to show (`idn_pairing_code`), so only a client
    /// pairing through one can be PIN-verified (`KeyRequest::code_ok`); a request through
    /// any other machine waits for a person's approval. Before, any machine of the site
    /// could ask for its own code and verify its own request: a compromised display box
    /// got a lasting API key with nobody approving. A relay must be an enrolled machine,
    /// not revoked; revoking a machine ends it being one.
    pub fn set_relay(&self, fingerprint: &str, on: bool) -> io::Result<()> {
        {
            let mut st = self.0.lists.lock_ok();
            if on {
                let enrolled = st
                    .devices
                    .iter()
                    .any(|r| r.info.fingerprint == fingerprint && !r.revoked);
                if !enrolled {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "no such enrolled machine",
                    ));
                }
                st.relays.insert(fingerprint.to_owned());
            } else {
                st.unrelay(fingerprint, &mut self.0.keys.lock_ok());
            }
        }
        self.save()
    }

    /// The machines marked as pairing relays ([`set_relay`](Self::set_relay)).
    pub fn relays(&self) -> Vec<String> {
        self.0.lists.lock_ok().relays.iter().cloned().collect()
    }

    /// Whether machine `fingerprint` is a pairing relay.
    pub fn is_relay(&self, fingerprint: &str) -> bool {
        self.0.lists.lock_ok().relays.contains(fingerprint)
    }

    /// Revokes a device by fingerprint: every device refuses it from now on (live sessions
    /// are closed), and its joins are refused until cleared. When that couldn't be written
    /// (the error), it holds all the same and is written as soon as it can be; asked
    /// again, it is written now, and the answer says whether it was.
    ///
    /// The machine may know the site's passphrase, and could come back with a new key: the
    /// passphrase alone lets nobody join from now on, until it is changed
    /// ([`passphrase_joins`](Self::passphrase_joins),
    /// [`AuthorityEvent::PassphraseStopped`]).
    pub fn revoke(&self, fingerprint: &str) -> io::Result<()> {
        let (dev, stopped) = {
            let mut st = self.0.lists.lock_ok();
            // Every active certificate of the device: it may hold more than one (it joined
            // again after losing its certificate), and the CRL must list the one in use.
            let mut newest = None;
            for r in st
                .devices
                .iter_mut()
                .filter(|r| r.info.fingerprint == fingerprint && !r.revoked)
            {
                r.revoked = true;
                newest = Some(r.clone());
            }
            let Some(r) = newest else {
                let revoked = st
                    .devices
                    .iter()
                    .any(|r| r.info.fingerprint == fingerprint && !r.withdrawn);
                if revoked && st.unsaved {
                    drop(st);
                    self.save()?;
                    return self.reissue_crl();
                }
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such enrolled device",
                ));
            };
            // A relay no more (its pairing code gone with it).
            st.unrelay(fingerprint, &mut self.0.keys.lock_ok());
            // Revoked devices may not simply join again (with the passphrase) (§E.10.6).
            st.denied.insert(fingerprint.to_owned());
            st.list_machine(fingerprint, &self.0.server.key.fingerprint(), true);
            (r, self.spend_passphrase(&mut st))
        };
        // Marked revoked in memory already: the CRL and its sessions follow even when the
        // files can't be written, and the error is returned after. What this save couldn't
        // write is tried again (`save_again`).
        let saved = self.save();
        let crl = self.reissue_crl();
        self.tell_revoked(fingerprint);
        self.event(AuthorityEvent::Revoked(self.enrolled(&dev)));
        if stopped {
            self.passphrase_stopped(dev.info.name, dev.info.fingerprint);
        }
        // The site's device count, to those watching the directory.
        self.directory_changed(Vec::new(), 0);
        saved.and(crl)
    }

    /// Puts fingerprints on the denied list (their joins refused until
    /// [`clear_denied`](Self::clear_denied)), whether the site holds an active
    /// certificate of them or not: a machine that left the site (its certificates
    /// withdrawn, so [`revoke`](Self::revoke) finds none) and is then revoked may not
    /// simply join again (§E.10.6). Each is named in the site's revocation list too, so every
    /// machine of the site refuses whatever certificate it holds. A relay no more either. Saved once for the whole
    /// list, when anything changed (or an earlier save failed). Returns how many were
    /// newly denied. One the site had enrolled stops the joins by passphrase, as
    /// [`revoke`](Self::revoke) does.
    pub fn deny_fingerprints<S: AsRef<str>>(&self, fingerprints: &[S]) -> io::Result<usize> {
        let own = self.0.server.key.fingerprint();
        let (added, changed, listed, stopped) = {
            let mut st = self.0.lists.lock_ok();
            let known: BTreeMap<String, String> = match self.0.site {
                Some(_) => st
                    .devices
                    .iter()
                    .map(|r| (r.info.fingerprint.clone(), r.info.name.clone()))
                    .collect(),
                None => BTreeMap::new(),
            };
            let mut stopped = None;
            let mut added = 0;
            let mut changed = st.unsaved;
            let mut listed = false;
            for f in fingerprints {
                let f = f.as_ref();
                let new = !st.denied.contains(f);
                if st.list_machine(f, &own, new) {
                    listed = true;
                    changed = true;
                }
                if new {
                    st.denied.insert(f.to_owned());
                    added += 1;
                    changed = true;
                    if let Some(name) = known.get(f)
                        && self.spend_passphrase(&mut st)
                    {
                        stopped = Some((name.clone(), f.to_owned()));
                    }
                }
                if st.unrelay(f, &mut self.0.keys.lock_ok()) {
                    changed = true;
                }
            }
            (added, changed, listed, stopped)
        };
        if let Some((name, fingerprint)) = stopped {
            self.passphrase_stopped(name, fingerprint);
        }
        if changed {
            // As in `revoke`: the CRL follows the change made in memory either way.
            let saved = self.save();
            let crl = match listed {
                true => self.reissue_crl(),
                false => Ok(()),
            };
            saved.and(crl)?;
        }
        Ok(added)
    }

    /// The revocations a machine's own list names and the site's lacks, taken back: the site
    /// was restored from a backup made before them, and its machines forget none (§E.10.6).
    /// `der` is the list as the machine holds it; one the site's CA didn't sign is an error
    /// and changes nothing. The machines it names are denied and named in the site's list
    /// from now on, to be revoked by the caller ([`TakenBack::machines`]:
    /// [`revoke`](Self::revoke) each that has an active certificate). One let in again and
    /// enrolled after the backup may be among them: that isn't in any list, so it stays out
    /// until cleared. (What can't be written holds, and is tried again.)
    pub fn take_back(&self, der: &[u8]) -> io::Result<TakenBack> {
        let mut out = TakenBack::default();
        if der.is_empty() || self.0.lists.lock_ok().crl_der == der {
            return Ok(out);
        }
        let held = self.0.anchor.read_crl(der)?;
        let own = self.0.server.key.fingerprint();
        let mut stopped = None;
        {
            let mut guard = self.0.lists.lock_ok();
            let st = &mut *guard;
            for (fp, at) in &held.machines {
                let newly = match st.machines.get_mut(fp) {
                    Some(t) if *t >= *at => false,
                    Some(t) => {
                        *t = *at;
                        true
                    }
                    // (No room on the list: denied once, all the same.)
                    None => {
                        *fp != own && (st.name_machine(fp, &own, *at) || !st.denied.contains(fp))
                    }
                };
                if !newly {
                    continue;
                }
                st.denied.insert(fp.clone());
                st.unrelay(fp, &mut self.0.keys.lock_ok());
                let known = st.devices.iter().find(|r| r.info.fingerprint == *fp);
                if let Some(name) = known.map(|r| r.info.name.clone())
                    && self.spend_passphrase(st)
                {
                    stopped = Some((name, fp.clone()));
                }
                out.machines.push(fp.clone());
            }
            // The certificates revoked by themselves: of machines that left the site, or
            // whose join was withdrawn.
            let mut left = held.serials;
            for r in &mut st.devices {
                if !left.remove(&r.info.serial)
                    || r.revoked
                    // (Refused by its fingerprint; `revoke` marks it.)
                    || st.denied.contains(&r.info.fingerprint)
                {
                    continue;
                }
                (r.revoked, r.withdrawn) = (true, true);
                out.certificates += 1;
            }
            for serial in left {
                out.certificates += usize::from(st.serials.insert(serial));
            }
        }
        if let Some((name, fingerprint)) = stopped {
            self.passphrase_stopped(name, fingerprint);
        }
        if !out.is_empty() {
            // (`save` says when it can't, and tries again.)
            let _ = self.save();
            if let Err(e) = self.reissue_crl() {
                idn_open_protocol::log::log(&format!(
                    "trust: the revocation list with what was taken back: {e}"
                ));
            }
        }
        Ok(out)
    }

    /// Which of these fingerprints the site's revocation list doesn't name, there being no
    /// more room on it (it names 6000 at most): their joins and links are refused by the site
    /// itself, but its other machines aren't told of them.
    pub fn unlisted<'a>(&self, fingerprints: &'a [String]) -> Vec<&'a str> {
        let own = self.0.server.key.fingerprint();
        let st = self.0.lists.lock_ok();
        fingerprints
            .iter()
            .map(String::as_str)
            .filter(|fp| *fp != own && !st.machines.contains_key(*fp))
            .collect()
    }

    /// Whether a device may join by the site's passphrase alone now. Stopped by a
    /// revocation until the authority is opened with another passphrase; the machines of
    /// the site don't need it (each has its certificate).
    pub fn passphrase_joins(&self) -> PassphraseJoins {
        match &self.0.site {
            None => PassphraseJoins::None,
            Some(k) if self.0.lists.lock_ok().spent.contains(&k.key_id) => PassphraseJoins::Stopped,
            Some(_) => PassphraseJoins::On,
        }
    }

    /// The passphrase in use is no longer enough to join; true when that is new (`st` is to
    /// be saved).
    fn spend_passphrase(&self, st: &mut Lists) -> bool {
        self.0
            .site
            .as_ref()
            .is_some_and(|k| st.spent.insert(k.key_id.clone()))
    }

    /// Says that the revocation of this machine stopped the joins by passphrase.
    fn passphrase_stopped(&self, name: String, fingerprint: String) {
        idn_open_protocol::log::log(&format!(
            "trust: {name:?} ({fingerprint}) was revoked and may know the site's passphrase: \
             machines need a code or approval to join until the passphrase is changed"
        ));
        self.event(AuthorityEvent::PassphraseStopped { name, fingerprint });
    }

    /// Whether `fingerprint` holds a certificate of the site not revoked (nor withdrawn).
    pub fn has_active_certificate(&self, fingerprint: &str) -> bool {
        self.0
            .lists
            .lock_ok()
            .devices
            .iter()
            .any(|r| r.info.fingerprint == fingerprint && !r.revoked)
    }

    /// Whether the site ever enrolled `fingerprint`: any certificate of it, revoked,
    /// withdrawn (a join withdrawn, a machine that left) or active. Unlike
    /// [`devices`](Self::devices), which doesn't list withdrawn ones.
    pub fn ever_enrolled(&self, fingerprint: &str) -> bool {
        self.0
            .lists
            .lock_ok()
            .devices
            .iter()
            .any(|r| r.info.fingerprint == fingerprint)
    }

    /// The certificate `serial` just issued to `fingerprint` taken back: the device
    /// withdrew its join (§E.10.4). Revoked for the CRL; not listed, not refused.
    pub(crate) fn withdraw(&self, fingerprint: &str, serial: &[u8]) -> io::Result<()> {
        let name = {
            let mut st = self.0.lists.lock_ok();
            let Some(r) = st
                .devices
                .iter_mut()
                .find(|r| r.info.fingerprint == fingerprint && r.info.serial == serial)
            else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such certificate",
                ));
            };
            (r.revoked, r.withdrawn) = (true, true);
            let name = r.info.name.clone();
            st.unrelay(fingerprint, &mut self.0.keys.lock_ok());
            name
        };
        // As in `revoke`: the CRL follows the change made in memory even when the files
        // can't be written, the error returned after.
        let saved = self.save();
        let crl = self.reissue_crl();
        // (A session it may have under this certificate ends, as for a machine that left.)
        self.end_sessions(fingerprint, None);
        self.event(AuthorityEvent::Withdrawn {
            name,
            fingerprint: fingerprint.to_owned(),
        });
        saved.and(crl)
    }

    /// Lets a denied or revoked device ask to join again.
    pub fn clear_denied(&self, fingerprint: &str) -> io::Result<()> {
        self.0.lists.lock_ok().denied.remove(fingerprint);
        self.save()
    }

    /// Every device ever enrolled, once each, in its latest state: a device revoked and
    /// later accepted again shows as active. (Old certificates stay revoked.)
    pub fn devices(&self) -> Vec<EnrolledDevice> {
        let st = self.0.lists.lock_ok();
        let up = self.0.sessions.lock_ok();
        let mut latest: Vec<&Record> = Vec::new();
        for r in &st.devices {
            match latest
                .iter_mut()
                .find(|x| x.info.fingerprint == r.info.fingerprint)
            {
                Some(x) => *x = r, // later records are newer
                None => latest.push(r),
            }
        }
        latest
            .into_iter()
            .filter(|r| !r.withdrawn)
            .map(|r| enrolled(r, &st, &up))
            .collect()
    }

    /// Issues a certificate to a device approved by other means than the trust
    /// connection's pairing (an enrolment token, idn-site-manager.md §SM.4.4):
    /// recorded, revocable and reported as any other. Refused for a denied fingerprint.
    pub fn enrol_approved(
        &self,
        spki: &[u8],
        name: &str,
        kind: &str,
    ) -> io::Result<(Vec<u8>, EnrolledDevice)> {
        idn_open_protocol::trust::pki::public_from_spki(spki)
            .ok_or_else(|| Code::BadRequest.io_as(io::ErrorKind::Other, "not an Ed25519 key"))?;
        let fp = idn_open_protocol::trust::pki::key_fingerprint(spki);
        let name = display_name(name);
        if self.is_denied(&fp) {
            self.refused(name, fp);
            return Err(denied());
        }
        let kind = match kind {
            k @ ("output" | "input" | "app") => k,
            _ => "app",
        };
        let (cert, rec) = self.enrol(spki, &name, kind)?;
        let dev = self.enrolled(&rec);
        self.event(AuthorityEvent::Approved(dev.clone()));
        Ok((cert, dev))
    }

    /// Whether `fingerprint` is denied (its joins refused until cleared), revoked
    /// included.
    pub fn is_denied(&self, fingerprint: &str) -> bool {
        self.0.lists.lock_ok().denied.contains(fingerprint)
    }

    pub(super) fn enrolled(&self, r: &Record) -> EnrolledDevice {
        let lists = self.0.lists.lock_ok();
        enrolled(r, &lists, &self.0.sessions.lock_ok())
    }

    /// Pushes a directory change to every subscribed connection but `from` (§E.12.2),
    /// writing outside the state lock (see `reissue_crl`).
    pub(super) fn directory_changed(&self, children: Vec<Element>, from: u64) {
        let msg = {
            let mut m = Element::new("idn_directory_change").with_attr(
                "devices",
                &device_count(&self.0.lists.lock_ok()).to_string(),
            );
            m.children = children;
            m.to_xml()
        };
        let to: Vec<_> = {
            let st = self.0.sessions.lock_ok();
            st.online
                .iter()
                .filter(|(_, id, _)| *id != from && st.directory_subs.contains(id))
                .cloned()
                .collect()
        };
        send_to_all(&to, &msg);
    }

    /// The live sessions of a device revoked end, with the notice of it.
    fn tell_revoked(&self, fingerprint: &str) {
        self.end_sessions(fingerprint, Some("<idn_revoked/>"));
    }

    /// The live sessions of `fingerprint` end: off the online list, its endpoints,
    /// reports, directory watch and dedicated streams gone, `notice` sent first (none for
    /// a machine that left by itself: "revoked" is not what happened to it).
    pub(super) fn end_sessions(&self, fingerprint: &str, notice: Option<&str>) {
        // Taken off the list under the lock, told after releasing it (see reissue_crl).
        let (gone, unlisted, from): (Vec<_>, Vec<Element>, BTreeSet<IpAddr>) = {
            let mut st = self.0.sessions.lock_ok();
            let (gone, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.online)
                .into_iter()
                .partition(|(fp, _, _)| fp == fingerprint);
            st.online = keep;
            // Its endpoints, reports and directory watch go now, not when its connection
            // ends (a device that ignores the notice and stays connected stayed listed).
            let mut unlisted = Vec::new();
            let mut from = BTreeSet::new();
            for (_, id, _) in &gone {
                from.extend(st.peers.remove(id).flatten());
                st.node_reports.remove(id);
                st.directory_subs.remove(id);
                unlisted.extend(st.drop_endpoint(*id));
            }
            (gone, unlisted, from)
        };
        if notice.is_some() && !gone.is_empty() {
            idn_open_protocol::log::log(&revoked_line(fingerprint, gone.len(), &from));
        }
        if !unlisted.is_empty() {
            self.directory_changed(unlisted, 0);
        }
        // Its dedicated streams (a screen) end at once.
        self.close_streams(fingerprint);
        for (_, _, w) in gone {
            let mut w = w.lock_ok();
            if let Some(notice) = notice {
                let _ = proto::send(&mut *w, notice);
            }
            // Close only our side of the TLS pipe: the pump sends the notice and a
            // close_notify first. Closing the socket outright lost the notice.
            let _ = w.shutdown(std::net::Shutdown::Write);
        }
    }
}

/// The one line of a revoked machine's connections, `n` of them, ended.
fn revoked_line(fingerprint: &str, n: usize, from: &BTreeSet<IpAddr>) -> String {
    let from: Vec<String> = from.iter().map(IpAddr::to_string).collect();
    let from = match from.is_empty() {
        true => String::new(),
        false => format!(" (from {})", from.join(", ")),
    };
    let connections = if n == 1 { "connection" } else { "connections" };
    format!("trust: {fingerprint} revoked: its {n} {connections}{from} ended")
}

/// What [`Authority::take_back`] took from a machine's revocation list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenBack {
    /// The machines newly refused, by fingerprint.
    pub machines: Vec<String>,
    /// How many certificates are newly revoked by themselves (of machines that left).
    pub certificates: usize,
}

impl TakenBack {
    /// Whether nothing was new.
    pub fn is_empty(&self) -> bool {
        self.machines.is_empty() && self.certificates == 0
    }
}

/// The most machines the revocation list names by fingerprint: every machine of the site is
/// sent the whole list in one message, which has room for twice this many. The first ones
/// stay.
pub(super) const MACHINES_MOST: usize = 6000;

/// Whether `f` is a key's fingerprint as the lists write it (64 lower-case hex digits).
pub(super) fn is_fingerprint(f: &str) -> bool {
    f.len() == 64 && f.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Lists {
    /// Names machine `fingerprint` in the revocation list from now on: every certificate it
    /// was issued until now is refused. One named already stays as it is, or with `again`
    /// (it was let in again since) is named anew. `own`: the authority's key, never named.
    /// True when the list changed.
    pub(super) fn list_machine(&mut self, fingerprint: &str, own: &str, again: bool) -> bool {
        let now = idn_common::epoch::secs() as i64;
        if let Some(at) = self.machines.get_mut(fingerprint) {
            if again {
                // (Later than the entry it had: its certificate since is dated after that.)
                *at = now.max(*at + 1);
            }
            return again;
        }
        self.name_machine(fingerprint, own, now)
    }

    /// Machine `fingerprint`, not named in the revocation list yet, named as revoked at
    /// `at`. False when it can't be: no fingerprint, the authority's own, or no more room
    /// (logged).
    fn name_machine(&mut self, fingerprint: &str, own: &str, at: i64) -> bool {
        if fingerprint == own || !is_fingerprint(fingerprint) {
            return false;
        }
        if self.machines.len() >= MACHINES_MOST {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                idn_open_protocol::log::log(&format!(
                    "trust: the revocation list names {MACHINES_MOST} machines already: the \
                     site refuses the ones revoked beyond that itself, its machines aren't \
                     told of them"
                ));
            });
            return false;
        }
        self.machines.insert(fingerprint.to_owned(), at);
        true
    }

    /// Machine `fingerprint` is a pairing relay no more: off the relays, its pairing code
    /// (in `keys`, taken after the lists as the order has it) gone too. True when it was
    /// one (the relays file changes).
    pub(super) fn unrelay(&mut self, fingerprint: &str, keys: &mut Keys) -> bool {
        keys.pairing_codes.remove(fingerprint);
        self.relays.remove(fingerprint)
    }
}

impl Sessions {
    /// Connection `conn`'s channel endpoint goes from the directory: the `gone` to tell
    /// its watchers, unless another connection of the same device still announces one.
    pub(super) fn drop_endpoint(&mut self, conn: u64) -> Option<Element> {
        let e = self.endpoints.remove(&conn)?;
        let fp = &e.info.fingerprint;
        let still = self.endpoints.values().any(|o| &o.info.fingerprint == fp);
        (!still).then(|| Element::new("gone").with_attr("fp", fp))
    }
}

/// A denied (or revoked) device asks for a certificate.
pub(super) fn denied() -> io::Error {
    Code::CodeRevoked.io("this device was denied or revoked")
}

fn enrolled(r: &Record, st: &Lists, up: &Sessions) -> EnrolledDevice {
    EnrolledDevice {
        fingerprint: r.info.fingerprint.clone(),
        name: r.info.name.clone(),
        kind: r.info.kind.clone(),
        revoked: r.revoked,
        online: up.online.iter().any(|(fp, _, _)| *fp == r.info.fingerprint),
        relay: st.relays.contains(&r.info.fingerprint),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revoked_machines_connections_are_one_line() {
        let from = |a: &[&str]| -> BTreeSet<IpAddr> {
            a.iter().map(|a| a.parse().expect("an address")).collect()
        };
        assert_eq!(
            revoked_line("ab12", 2, &from(&["10.0.0.5"])),
            "trust: ab12 revoked: its 2 connections (from 10.0.0.5) ended"
        );
        assert_eq!(
            revoked_line("ab12", 1, &from(&[])),
            "trust: ab12 revoked: its 1 connection ended"
        );
    }
}
