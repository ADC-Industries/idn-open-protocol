//! Following the active site (idn-link.md §L.4, idn-node.md §N.43): the link moved with
//! it, the outbox kept to the site its items were queued for; joining a site by token and
//! leaving it.

use super::*;
use idn_common::code::{Code, Refusal};

/// The outbox's note of the site its items were queued for.
const OUTBOX_SITE: &str = "outbox.site";

/// How long a join by token waits for the Site Manager's answer.
const JOIN_WAIT: Duration = Duration::from_secs(30);
/// How often a join that waits to be admitted asks again.
const WAITING_ASK_EVERY: Duration = Duration::from_secs(10);

/// What the Site Manager answered a join.
pub(super) enum JoinAnswer {
    /// Enrolled: the certificate and what came with it.
    Joined(Joined),
    /// The token is of the kind that waits: the request is kept there (the site's name,
    /// when given) and nothing was issued.
    Waiting(Option<String>),
}

/// A site asked to join, for the log: by its name (empty: none given).
fn site_named(site: &str) -> String {
    if site.is_empty() {
        "the site".to_owned()
    } else {
        format!("site {site}")
    }
}

impl LinkClient {
    /// The active site looked at again: when it changed (another site, other addresses or
    /// certificates, or none), the link ends and starts again on it, the outbox follows
    /// ([`Self::follow_outbox`]) and whoever wants to know is told. A newer revocation list
    /// alone is just kept.
    pub fn refresh_site(&self) {
        // One at a time, from the read of the active site on: the 2 s refresh and a
        // join's or leave's, interleaved, put back the site read before the other's
        // change (and deleted the new site's outbox).
        let _one = self.0.site.refreshing.lock_ok();
        let now = linked(self.0.sites.active());
        let changed = {
            let mut cur = self.0.site.now.lock_ok();
            let changed = match (cur.as_ref(), now.as_ref()) {
                (Some(a), Some(b)) => !a.same_link(b),
                (None, None) => false,
                _ => true,
            };
            // A newer revocation list or new addresses: kept for the next connections,
            // the link as it is. (Another site: made the active one below.)
            if !changed
                && cur.as_ref().map(|s| (&s.crl, &s.urls))
                    != now.as_ref().map(|s| (&s.crl, &s.urls))
            {
                *cur = now.clone();
            }
            changed
        };
        if !changed {
            return;
        }
        // The new site's settings arrive at its hello, whatever the last site's were:
        // cleared in the same take of the site's lock that makes it the active one, so its
        // hello, which may come at once, is never cleared after (cleared
        // after the outbox was followed, the new site's settings could be wiped). Under
        // `config.one`, taken first and held until `on_site` is told: a hand-over of the
        // last site's settings running now ends first; one waiting, or the new site's,
        // comes after.
        {
            let _one = self.0.config.one.lock_ok();
            {
                let mut cur = self.0.site.now.lock_ok();
                *self.0.config.now.lock_ok() = serde_json::Value::Null;
                *self.0.config.keys.lock_ok() = None;
                *cur = now.clone();
            }
            {
                let mut st = self.0.status.lock_ok();
                st.enrolled = now.is_some();
                st.site = now.as_ref().and_then(site_id);
                st.connected = false;
                st.transport = None;
                st.quic_via = None;
                st.quic_error = None;
                st.last_error = None;
            }
            idn_open_protocol::log::log(&match &now {
                Some(s) => format!(
                    "link: the active site is {} ({})",
                    s.slot,
                    s.urls.join(", ")
                ),
                None => "link: no active site with link addresses: the link is off".to_owned(),
            });
            self.follow_outbox(now.as_ref());
            let f = self.0.config.on_site.lock_ok().clone();
            if let Some(f) = f {
                f();
            }
        }
        self.drop_link("the active site changed");
        self.0.kick.notify_one();
    }

    /// Whether `site` is still the active site's link (a session started for it).
    pub(super) fn still_site(&self, site: &LinkSite) -> bool {
        self.0
            .site
            .now
            .lock_ok()
            .as_ref()
            .is_some_and(|s| s.same_link(site))
    }

    /// The outbox is the active site's: when the site its items were queued under (noted
    /// in `outbox.site`) is no longer the active one, they are deleted. Items queued while
    /// no site was active go to the next one. When they can't be deleted (the outbox's
    /// store fails), the note keeps the old site and nothing is sent from the outbox
    /// (`outbox_foreign`) until a later try empties it: noted as the new site's all the
    /// same, the old site's items went to the new site's Site Manager.
    pub(super) fn follow_outbox(&self, site: Option<&LinkSite>) {
        use std::sync::atomic::Ordering::Relaxed;
        let id = site
            .and_then(|s| crate::machine::sites::ca_id(&s.ca))
            .unwrap_or_default();
        let path = self.0.cfg.state_dir.join(OUTBOX_SITE);
        let was = std::fs::read_to_string(&path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if was == id {
            self.0.site.outbox_foreign.store(false, Relaxed);
            return;
        }
        let mut emptied = true;
        if !was.is_empty() {
            let mut gone = 0usize;
            loop {
                // (A thousand at a time, 16 MiB at most: items may be large.)
                match self.0.outbox.peek_within(0, 1000, 16 << 20) {
                    Ok(b) if !b.is_empty() => {
                        let seqs: Vec<u64> = b.iter().map(|(s, _)| *s).collect();
                        if let Err(e) = self.0.outbox.remove_all(&seqs) {
                            idn_open_protocol::log::log(&format!("link: emptying the outbox: {e}"));
                            emptied = false;
                            break;
                        }
                        // A file offer deleted: the copy kept for it in `files/out/` too.
                        for (_, it) in &b {
                            self.0.files.offer_settled(it);
                        }
                        gone += seqs.len();
                    }
                    Ok(_) => break,
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("link: emptying the outbox: {e}"));
                        emptied = false;
                        break;
                    }
                }
            }
            if gone > 0 {
                idn_open_protocol::log::log(&format!(
                    "link: {gone} item(s) in the outbox were for site {was}, no longer the active site: deleted"
                ));
            }
        }
        self.0.site.outbox_foreign.store(!emptied, Relaxed);
        if !emptied {
            idn_open_protocol::log::log(&format!(
                "link: the outbox still holds items for site {was}: nothing is sent from it until they are deleted"
            ));
            return;
        }
        if let Err(e) = idn_common::fsutil::write_atomic(&path, id.as_bytes()) {
            idn_open_protocol::log::log(&format!("link: {}: {e}", path.display()));
        }
    }

    /// Whether the outbox may be sent from now: not while it still holds another site's
    /// items ([`Self::follow_outbox`] couldn't delete them), which are tried again here.
    /// Blocking (the outbox's disk).
    pub(super) fn outbox_is_ours(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.0.site.outbox_foreign.load(Relaxed) {
            return true;
        }
        let _one = self.0.site.refreshing.lock_ok();
        let site = self.0.site.now.lock_ok().clone();
        self.follow_outbox(site.as_ref());
        !self.0.site.outbox_foreign.load(Relaxed)
    }

    /// Joins the site a token names (idn-site-manager.md §SM.4.4): kept as a remembered site of the Node and made
    /// the active one (§N.43; the site active before stays remembered).
    pub fn enrol(&self, token_text: &str) -> io::Result<Status> {
        let token = crate::token::Token::decode(token_text)?;
        // Refused here, before the token is used (it is single use): a join the Node
        // would refuse after (a machine its site locked, one running its Site Manager, one
        // with no room for another site).
        self.0.sites.may_join(&token.ca_fingerprint)?;
        let me = self.clone();
        let t = token.clone();
        // One waiting join at a time: a new join takes the place of the one before (its
        // asking ends at its next turn), and what that one said is forgotten.
        let turn = |site: Option<String>| {
            let turn = self
                .0
                .waiting_join
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let mut st = self.0.status.lock_ok();
            st.waiting = site;
            st.waiting_error = None;
            turn
        };
        match runtime().block_on(async move { me.join(&t, JOIN_WAIT).await })? {
            JoinAnswer::Joined(joined) => {
                turn(None);
                self.joined(&joined)?;
            }
            JoinAnswer::Waiting(site) => {
                let site = site.unwrap_or_default();
                let turn = turn(Some(site.clone()));
                // (Said once here, and once as it ends: not at each ask.)
                idn_open_protocol::log::log(&format!(
                    "link: asked to join {}: waiting for an administrator to admit this machine",
                    site_named(&site)
                ));
                let me = self.clone();
                runtime().spawn(async move { me.ask_until_admitted(token, site, turn).await });
            }
        }
        Ok(self.status())
    }

    /// A join's certificate kept as a remembered site and made the active one.
    fn joined(&self, joined: &Joined) -> io::Result<()> {
        self.0.sites.join(joined)?;
        self.refresh_site();
        Ok(())
    }

    /// A waiting join to `site` (its name, empty when it gave none) asked again every
    /// [`WAITING_ASK_EVERY`] until the site admits this machine (joined then, as
    /// [`enrol`](Self::enrol) does), refuses it, or forgets the request; ended by a newer
    /// join and when the link stops. A Site Manager that can't be reached is asked again.
    async fn ask_until_admitted(&self, token: crate::token::Token, site: String, turn: u64) {
        use std::sync::atomic::Ordering::SeqCst;
        loop {
            tokio::time::sleep(WAITING_ASK_EVERY).await;
            if self.stopped() || self.0.waiting_join.load(SeqCst) != turn {
                return;
            }
            let named = site_named(&site);
            // (The log's line: its words give its level, a refusal's a warning.)
            let (ended, line) = match self.join(&token, JOIN_WAIT).await {
                Ok(JoinAnswer::Waiting(_)) => continue,
                Ok(JoinAnswer::Joined(joined)) => {
                    let me = self.clone();
                    match tokio::task::spawn_blocking(move || me.joined(&joined))
                        .await
                        .unwrap_or_else(|e| Err(err(e)))
                    {
                        Ok(()) => (None, format!("link: admitted to {named}: joined")),
                        Err(e) => (
                            Some(e.to_string()),
                            format!("link: admitted to {named}, but keeping the site failed: {e}"),
                        ),
                    }
                }
                // Refused there (not admitted, the request gone): no more asking.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (
                    Some(e.to_string()),
                    format!("link: asked to join {named}: {e}"),
                ),
                // Not reached, or no answer in time: asked again.
                Err(_) => continue,
            };
            if self.0.waiting_join.load(SeqCst) == turn {
                let mut st = self.0.status.lock_ok();
                st.waiting = None;
                st.waiting_error = ended;
            }
            idn_open_protocol::log::log(&line);
            return;
        }
    }

    /// The join exchange itself, the Site Manager's answer waited for at most `wait`.
    pub(super) async fn join(
        &self,
        token: &crate::token::Token,
        wait: Duration,
    ) -> io::Result<JoinAnswer> {
        let seen = Arc::new(Mutex::new(None));
        let tls = crate::tls::join_config(token.ca_fingerprint, seen.clone())?;
        // (The site's name from the token's fingerprint, as an enrolled machine's from its
        // CA: it picks the site on a UDP port several sites share.)
        let name = crate::tls::site_name(&token.ca_fingerprint);
        let link = connect_any(&token.urls, tls, &name).await?;
        let spki = self.0.sites.key().spki();
        let ca_der = seen
            .lock_ok()
            .clone()
            .ok_or_else(|| err("the Site Manager's CA wasn't seen"))?;
        let ca_spki = idn_open_protocol::trust::pki::Anchor::new(ca_der.clone())?.ca_der_spki()?;
        // (Its name now, for that site: one another site gave it is not offered there.)
        let name = self.name_for(&token.ca_fingerprint);
        let body = serde_json::json!({
            "token": token.id_hex(),
            "name": name.name,
            "name_default": !name.set,
            "key": b64(&spki),
            "mac": b64(token.mac("device", &spki, &ca_spki)),
        });
        let it = Item::new(
            wire::OP_JOIN,
            "idn.join",
            serde_json::to_vec(&body).map_err(err)?,
        );
        // A Site Manager that takes the connection and never answers (the link's keep-alive
        // holds it up) doesn't hold the join for ever.
        let answered = ask(&link, &it, wait).await;
        link.close(if answered.is_ok() {
            "joined"
        } else {
            "no answer"
        });
        let (status, answer) = answered.map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut => io::Error::new(
                io::ErrorKind::TimedOut,
                "the Site Manager didn't answer the join",
            ),
            _ => e,
        })?;
        if status != wire::ST_OK {
            // (With the Site Manager's own code.)
            let no = Refusal::read(&answer, Code::NotAllowed);
            return Err(no.code.io_as(
                io::ErrorKind::PermissionDenied,
                format_args!("joining refused: {no}"),
            ));
        }
        let a: serde_json::Value = serde_json::from_slice(&answer).map_err(err)?;
        let field = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        // The Site Manager proves it knows the token too.
        let theirs = unb64(&field("mac"))?;
        if !crate::token::same(&theirs, &token.mac("authority", &spki, &ca_spki)) {
            return Err(err("the Site Manager's proof didn't match the token"));
        }
        // (After the proof: only the token's own site can make this machine wait.)
        if a.get("waiting").and_then(|w| w.as_bool()) == Some(true) {
            return Ok(JoinAnswer::Waiting(
                Some(field("site")).filter(|s| !s.is_empty()),
            ));
        }
        let cert = unb64(&field("cert"))?;
        // The certificate must be for this key, from this CA.
        let info = idn_open_protocol::trust::pki::Anchor::new(ca_der.clone())?
            .verify_with(&cert, false)?;
        if info.fingerprint != self.0.sites.key().fingerprint() {
            return Err(err("the certificate isn't for this machine's key"));
        }
        let tags = a
            .get("tags")
            .and_then(|t| serde_json::from_value(t.clone()).ok())
            .unwrap_or_default();
        // (Its certificate's is the token's label.)
        let at_site = Some(field("name"))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(info.name);
        // (A Site Manager that doesn't say: given unless it is the default this machine
        // offered, come back.)
        let name_given = a
            .get("name_given")
            .and_then(|g| g.as_bool())
            .unwrap_or(name.set || at_site.trim() != name.name.trim());
        Ok(JoinAnswer::Joined(Joined {
            urls: token.urls.clone(),
            ca: ca_der,
            cert,
            crl: unb64(&field("crl")).unwrap_or_default(),
            name: at_site,
            name_given,
            site_name: Some(field("site")).filter(|s| !s.is_empty()),
            tags,
        }))
    }

    /// Leaves the active site (the Node forgets it, §N.43.3; the Site Manager told first
    /// when connected) and ends the link.
    pub fn leave(&self) -> io::Result<()> {
        self.0.sites.leave()?;
        self.refresh_site();
        Ok(())
    }

    /// Tells the Site Manager this machine leaves its site (`idn.link.leave`, a link
    /// request: it drops the machine from its list), when the link is up; waits at most
    /// [`LEAVE_WAIT`] for its answer. Called by the site store just before the active site
    /// is left; never in the way of leaving.
    pub(super) fn tell_leaving(&self) {
        let Some(link) = self.0.link.lock_ok().clone() else {
            idn_open_protocol::log::log(
                "link: leaving the site while not connected: its Site Manager isn't told (it shows the machine offline)",
            );
            return;
        };
        let it = Item::new(wire::OP_LINK, LEAVE, b"{}".to_vec());
        let (tx, rx) = std::sync::mpsc::channel();
        // (On a thread of its own: the caller may be on a runtime's thread.)
        let spawned = std::thread::Builder::new()
            .name("idn-link-leave".into())
            .spawn(move || {
                let r = runtime().block_on(async move { ask(&link, &it, LEAVE_WAIT).await });
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            return;
        }
        let said = match rx.recv_timeout(LEAVE_WAIT + Duration::from_secs(1)) {
            Ok(Ok((wire::ST_OK, _))) => "told".to_owned(),
            Ok(Ok((st, p))) => format!(
                "it answered {st} ({})",
                Refusal::read(&p, Code::MachineRefused)
                    .text
                    .chars()
                    .take(200)
                    .collect::<String>()
            ),
            Ok(Err(e)) => format!("not told: {e}"),
            Err(_) => "no answer in time".to_owned(),
        };
        idn_open_protocol::log::log(&format!("link: leaving the site: its Site Manager {said}"));
    }
}
