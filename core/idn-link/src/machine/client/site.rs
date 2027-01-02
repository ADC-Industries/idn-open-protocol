//! Following the active site (idn-link.md §L.4, idn-node.md §N.43): the link moved with
//! it, the outbox kept to the site its items were queued for; joining a site by token and
//! leaving it.

use super::*;
use idn_common::code::{Code, Refusal, code_of};
use idn_common::fsutil::Saved;

/// The outbox's note of the site its items were queued for; while it is held for a new site
/// that can't be read ([`LinkClient::hold_outbox`]), a second line with the number of the
/// last item that is the site's.
const OUTBOX_SITE: &str = "outbox.site";

/// The outbox's note as read: the site, and the last item that is its while held.
fn parse_note(s: &str) -> (String, Option<u64>) {
    let mut lines = s.lines().map(str::trim);
    let site = lines.next().unwrap_or_default().to_owned();
    (site, lines.next().and_then(|n| n.parse().ok()))
}

/// The outbox in `state` is a new one, its numbers begun again: a note that holds back the
/// items up to a number of the old one's holds back none. (What is queued for the new site
/// from here on has lower numbers, and was deleted as the last site's.)
pub(super) fn outbox_begun_anew(state: &std::path::Path) {
    let path = state.join(OUTBOX_SITE);
    let kept = match std::fs::read_to_string(&path).map(|s| parse_note(&s)) {
        Ok((was, Some(_))) => {
            idn_common::fsutil::write_atomic(&path, format!("{was}\n0").as_bytes())
        }
        _ => Ok(()),
    };
    if let Err(e) = kept {
        idn_open_protocol::log::log(&format!("link: {}: {e}", path.display()));
    }
}

/// How long a join by token waits for the Site Manager's answer.
const JOIN_WAIT: Duration = Duration::from_secs(30);
/// How often a join that waits to be admitted asks again.
const WAITING_ASK_EVERY: Duration = Duration::from_secs(10);

/// The longest wait before it asks again when the site admitted this machine and keeping
/// that failed here (each time it is asked, the site makes a new certificate).
const WAITING_KEEP_MOST: Duration = Duration::from_secs(600);
/// The join that waits to be admitted, in the state folder: a private file, as the token is
/// a secret.
const WAITING_FILE: &str = "waiting-join.json";

/// What [`WAITING_FILE`] holds.
#[derive(serde::Serialize, serde::Deserialize)]
struct WaitingJoin {
    token: String,
    /// The site's name, empty when it gave none.
    #[serde(default)]
    site: String,
}

/// Whether keeping a site failed for something that may pass (the disk, a file that can't be
/// read now), not because this machine may not have it.
fn may_pass(e: &io::Error) -> bool {
    e.raw_os_error().is_some()
        || matches!(
            e.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        )
        || matches!(code_of(e), Code::Internal | Code::Busy)
}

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
    /// alone is just kept. A site that can't be read now changes nothing, and is looked at
    /// again at the next look; but when it is another one than the link's, that link ends and
    /// the outbox is held for it ([`Self::hold_outbox`]). (The machine stayed linked to the
    /// site it was switched away from, and sent it what was queued.)
    ///
    /// The first read after a start that couldn't read it: the site of the last run is no
    /// change, so the link starts on it and nobody is told of another site. (They were, and
    /// what the Site Manager had set here was cleared until its next hello.)
    pub fn refresh_site(&self) {
        // One at a time, from the read of the active site on: the 2 s refresh and a
        // join's or leave's, interleaved, put back the site read before the other's
        // change (and deleted the new site's outbox).
        let _one = self.0.site.refreshing.lock_ok();
        let active = match self.0.sites.active_checked() {
            Ok(s) => s,
            Err(e) => {
                let last = self.site_slot();
                if last.is_some_and(|slot| self.0.sites.switched_from(&slot)) {
                    self.0
                        .site
                        .unread
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    self.hold_outbox();
                    self.change_site(Err(&e), false);
                } else {
                    self.site_unread(&e);
                }
                return;
            }
        };
        let now = linked(active.clone());
        let read_again = self
            .0
            .site
            .unread
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        if read_again {
            idn_open_protocol::log::log("link: the active site is read again");
        }
        let first_read = self
            .0
            .site
            .unread_since_start
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let mut moved = false;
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
                moved = cur.as_ref().map(|s| &s.urls) != now.as_ref().map(|s| &s.urls);
                *cur = now.clone();
            }
            changed
        };
        // (New addresses for a link that is down: tried now, not after the wait between tries.)
        if moved && !self.0.status.lock_ok().connected {
            self.0.kick.notify_one();
        }
        if !changed {
            // (Not followed at a start that couldn't read the site.)
            if read_again {
                self.follow_outbox(active.as_ref());
                if now.is_none() {
                    // (That it couldn't be read.)
                    self.0.status.lock_ok().last_error = None;
                }
            }
            return;
        }
        let as_before = first_read && self.is_last_runs(now.as_ref());
        self.change_site(Ok(active), as_before);
    }

    /// Whether `site` is the one the outbox's note names: the active site of the last run.
    fn is_last_runs(&self, site: Option<&LinkSite>) -> bool {
        let id = site.and_then(|s| crate::machine::sites::ca_id(&s.ca));
        let note = std::fs::read_to_string(self.0.cfg.state_dir.join(OUTBOX_SITE));
        match (id, note) {
            (Some(id), Ok(note)) => !id.is_empty() && parse_note(&note).0 == id,
            _ => false,
        }
    }

    /// Puts another site in the link's place (`active`, as just read; `Err`: it can't be
    /// read now, so there is no link until it can). `as_before`: it is the site of the last
    /// run, only now read, so `on_site` isn't told. `site.refreshing` is held.
    fn change_site(&self, active: Result<Option<LinkSite>, &io::Error>, as_before: bool) {
        let now = active.as_ref().ok().cloned().flatten();
        let now = linked(now);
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
                st.revoked = false;
                st.last_error = active
                    .as_ref()
                    .err()
                    .map(|e| format!("the active site can't be read now: {e}"));
            }
            idn_open_protocol::log::log(&match (&now, &active) {
                (Some(s), _) => format!(
                    "link: the active site is {} ({})",
                    s.slot,
                    s.urls.join(", ")
                ),
                (None, Ok(_)) => {
                    "link: no active site with link addresses: the link is off".to_owned()
                }
                (None, Err(e)) => format!(
                    "link: another site is the active one and can't be read now: the link to the last one ends, the outbox is kept, and it is looked at again: {e}"
                ),
            });
            if let Ok(site) = &active {
                self.follow_outbox(site.as_ref());
            }
            let f = self.0.config.on_site.lock_ok().clone();
            if let Some(f) = f.filter(|_| !as_before) {
                f();
            }
        }
        self.drop_link("the active site changed");
        self.0.kick.notify_one();
    }

    /// Another site is the active one and can't be read: nothing is sent from the outbox, and
    /// nothing deleted, until it can. What it holds now is the last site's; what is queued
    /// from here on is the new one's ([`Self::follow_outbox`]): the number that parts them is
    /// kept in the outbox's note, for a restart meanwhile. (It was forgotten then, and what
    /// was queued for the new site deleted with the last one's.)
    fn hold_outbox(&self) {
        self.0
            .site
            .outbox_foreign
            .store(true, std::sync::atomic::Ordering::Relaxed);
        match self.0.outbox.last_seq() {
            Ok(seq) => {
                *self.0.site.outbox_upto.lock_ok() = Some(seq);
                let path = self.0.cfg.state_dir.join(OUTBOX_SITE);
                let kept = std::fs::read_to_string(&path).and_then(|s| {
                    let (was, _) = parse_note(&s);
                    idn_common::fsutil::write_atomic(&path, format!("{was}\n{seq}").as_bytes())
                });
                if let Err(e) = kept {
                    idn_open_protocol::log::log(&format!("link: {}: {e}", path.display()));
                }
            }
            Err(e) => idn_open_protocol::log::log(&format!("link: reading the outbox: {e}")),
        }
    }

    /// The active site couldn't be read (`e`): said once, until it reads again. With no link
    /// for it (a start that couldn't read it), it is the status's `last_error` too. (Only the
    /// log said why the link was off.)
    pub(super) fn site_unread(&self, e: &io::Error) {
        if self.site_slot().is_none() {
            self.0.status.lock_ok().last_error =
                Some(format!("the active site can't be read now: {e}"));
        }
        if !self
            .0
            .site
            .unread
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            idn_open_protocol::log::log(&format!(
                "link: the active site can't be read now: the link and the outbox stay as they are, and it is looked at again: {e}"
            ));
        }
    }

    /// `site`'s Site Manager answered that it revoked this machine: the store lets go of the
    /// site ([`SiteStore::revoked`]), and the link with it, at once. Blocks.
    pub(super) fn site_revoked(&self, site: &LinkSite) {
        self.0.sites.revoked(site);
        self.refresh_site();
        // (Not of a site the store keeps, or one joined meanwhile.)
        let mut st = self.0.status.lock_ok();
        st.revoked = !st.enrolled;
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

    /// The outbox is the active site's (`site`, with link addresses or not): when the site
    /// its items were queued under (noted in `outbox.site`) is no longer the active one, they
    /// are deleted, and with them the copies of files that site's Site Manager was offered:
    /// it can't fetch them any more (they stayed, and counted in `keep_gb`, for 30 days).
    /// Items queued while no site was active go to the next one, and so do those queued
    /// while the new site couldn't be read ([`Self::hold_outbox`]). The site they were queued
    /// for with no link addresses now (its `link.json` damaged) keeps them, for when it has
    /// some again.
    ///
    /// When they can't be deleted (the outbox's store fails), the note keeps the old site and
    /// nothing is sent from the outbox (`outbox_foreign`) until a later try empties it: noted
    /// as the new site's all the same, the old site's items went to the new site's Site
    /// Manager. The same when the note itself can't be read now (taken for an outbox of no
    /// site's, the old site's items went there too), or not written (the new site's items
    /// were deleted as the old one's after a restart). Each is said once, not at every try.
    pub(super) fn follow_outbox(&self, site: Option<&LinkSite>) {
        use std::sync::atomic::Ordering::Relaxed;
        let ca = site
            .and_then(|s| crate::machine::sites::ca_id(&s.ca))
            .unwrap_or_default();
        // (Without link addresses: as no site, for what is queued from now on.)
        let id = if site.is_some_and(|s| !s.urls.is_empty()) {
            ca.as_str()
        } else {
            ""
        };
        let path = self.0.cfg.state_dir.join(OUTBOX_SITE);
        let (was, held) = match std::fs::read_to_string(&path) {
            Ok(s) => parse_note(&s),
            // (`InvalidData`: read, and no note of ours.)
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                (String::new(), None)
            }
            Err(e) => {
                if !self.0.site.outbox_foreign.swap(true, Relaxed) {
                    idn_open_protocol::log::log(&format!(
                        "link: {}: {e}: nothing is sent from the outbox until it says whose items those are",
                        path.display()
                    ));
                }
                return;
            }
        };
        if was == id || (!was.is_empty() && was == ca) {
            // (The number goes first: left behind, what is queued from here on would pass for
            // another site's at the next switch.)
            if held.is_none() || self.write_note(&path, &was) {
                self.outbox_followed();
            } else {
                self.0.site.outbox_foreign.store(true, Relaxed);
            }
            return;
        }
        let mut emptied = true;
        if !was.is_empty() {
            // (Listed before anything is deleted: nothing of the new site's Site Manager is
            // among them but what is still queued.)
            let copies = self.0.files.kept_out();
            // (Not held: all there is now. Kept for a later try: what is queued until then is
            // the new site's.)
            let known = (*self.0.site.outbox_upto.lock_ok()).or(held);
            let upto = match known.map_or_else(|| self.0.outbox.last_seq(), Ok) {
                Ok(n) => n,
                Err(e) => {
                    self.emptying_failed(&e);
                    emptied = false;
                    0
                }
            };
            if emptied {
                *self.0.site.outbox_upto.lock_ok() = Some(upto);
            }
            let mut gone = 0usize;
            while emptied {
                // (A thousand at a time, 16 MiB at most: items may be large.)
                match self.0.outbox.peek_within(0, 1000, 16 << 20) {
                    Ok(mut b) => {
                        b.retain(|(seq, _)| *seq <= upto);
                        if b.is_empty() {
                            break;
                        }
                        let seqs: Vec<u64> = b.iter().map(|(s, _)| *s).collect();
                        if let Err(e) = self.0.outbox.remove_all(&seqs) {
                            self.emptying_failed(&e);
                            emptied = false;
                            break;
                        }
                        // A file offer deleted: the copy kept for it in `files/out/` too.
                        for (_, it) in &b {
                            self.0.files.offer_settled(it);
                        }
                        gone += seqs.len();
                    }
                    Err(e) => {
                        self.emptying_failed(&e);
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
            if emptied {
                self.0.files.site_left(copies, || self.queued_files());
            }
        }
        if !emptied {
            self.0.site.outbox_foreign.store(true, Relaxed);
            if self.0.site.outbox_said.is_new("holds", &was) {
                idn_open_protocol::log::log(&format!(
                    "link: the outbox still holds items for site {was}: nothing is sent from it until they are deleted"
                ));
            }
            return;
        }
        if self.write_note(&path, id) {
            self.outbox_followed();
        } else {
            self.0.site.outbox_foreign.store(true, Relaxed);
        }
    }

    /// The outbox is the active site's from here on: it may be sent.
    fn outbox_followed(&self) {
        let site = &self.0.site;
        *site.outbox_upto.lock_ok() = None;
        for what in ["holds", "emptying", "note"] {
            site.outbox_said.over(what);
        }
        site.outbox_foreign
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// The outbox couldn't be emptied: said once for each reason.
    fn emptying_failed(&self, e: &io::Error) {
        if self.0.site.outbox_said.is_new("emptying", &e.to_string()) {
            idn_open_protocol::log::log(&format!("link: emptying the outbox: {e}"));
        }
    }

    /// The outbox's note written: site `id`'s, with nothing held. Whether it was; when not,
    /// said once for each reason.
    fn write_note(&self, path: &std::path::Path, id: &str) -> bool {
        match idn_common::fsutil::write_atomic(path, id.as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                if self.0.site.outbox_said.is_new("note", &e.to_string()) {
                    idn_open_protocol::log::log(&format!(
                        "link: {}: {e}: nothing is sent from the outbox until it is written",
                        path.display()
                    ));
                }
                false
            }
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
        // (Which site is active isn't known now: nothing deleted for one that seems gone.)
        if self.0.site.unread.load(Relaxed) {
            return false;
        }
        let linked = self.0.site.now.lock_ok().clone();
        // (With no link: the active site may still be the one the items are for.)
        let site = match linked {
            Some(s) => Some(s),
            None => match self.0.sites.active_checked() {
                Ok(s) => s,
                Err(_) => return false,
            },
        };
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
            // (Under the status' lock: a cancel between the two left this one shown as
            // waiting for good.)
            let mut st = self.0.status.lock_ok();
            let turn = self
                .0
                .waiting_join
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            st.waiting = site;
            st.waiting_error = None;
            turn
        };
        match runtime().block_on(async move { me.join(&t, JOIN_WAIT).await })? {
            JoinAnswer::Joined(joined) => {
                self.keep_waiting(turn(None), None);
                self.joined(&joined)?;
            }
            JoinAnswer::Waiting(site) => {
                let site = site.unwrap_or_default();
                let turn = turn(Some(site.clone()));
                self.keep_waiting(turn, Some((&token, &site)));
                // (Said once here, and once as it ends: not at each ask.)
                idn_open_protocol::log::log(&format!(
                    "link: asked to join {}: waiting for an administrator to admit this machine",
                    site_named(&site)
                ));
                self.ask_on(token, site, turn);
            }
        }
        Ok(self.status())
    }

    /// [`ask_until_admitted`](Self::ask_until_admitted), in the background.
    fn ask_on(&self, token: crate::token::Token, site: String, turn: u64) {
        let me = self.clone();
        runtime().spawn(async move {
            me.ask_until_admitted(token, site, turn, WAITING_ASK_EVERY)
                .await
        });
    }

    /// The waiting join of `turn` written to its file, or (`None`) the file removed: what
    /// waits now is all it ever holds. Nothing when another turn has come since, which
    /// does its own.
    pub(super) fn keep_waiting(&self, turn: u64, what: Option<(&crate::token::Token, &str)>) {
        let _one = self.0.waiting_file.lock_ok();
        if self
            .0
            .waiting_join
            .load(std::sync::atomic::Ordering::SeqCst)
            != turn
        {
            return;
        }
        let path = self.0.cfg.state_dir.join(WAITING_FILE);
        let done = match what {
            Some((token, site)) => serde_json::to_vec(&WaitingJoin {
                token: token.encode(),
                site: site.to_owned(),
            })
            .map_err(err)
            .and_then(|b| idn_common::fsutil::write_private(&path, &b)),
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = done {
            idn_open_protocol::log::log(&format!(
                "link: the join that waits to be admitted: {}: {e}",
                path.display()
            ));
        }
    }

    /// A join that waited to be admitted when the link last stopped is asked again from now
    /// on. (It was forgotten at a restart, and the administrator's yes, hours later, admitted
    /// a machine that no longer asked.)
    pub(super) fn take_up_waiting(&self) {
        let path = self.0.cfg.state_dir.join(WAITING_FILE);
        let say = |m: &str| idn_open_protocol::log::log(&format!("link: {m}"));
        let read = |b: &[u8]| {
            let w: WaitingJoin = serde_json::from_slice(b).ok()?;
            Some((crate::token::Token::decode(&w.token).ok()?, w.site))
        };
        let (token, site) = match idn_common::fsutil::read_saved(&path, read) {
            Saved::Read(Some(w)) => w,
            Saved::Read(None) => return,
            Saved::Damaged(why) => {
                return say(&format!(
                    "the join that waited to be admitted is lost: {why}; join with the token again"
                ));
            }
            Saved::Unread(why) => {
                return say(&format!(
                    "the join that waits to be admitted can't be read now: {why}; asked again after the next start"
                ));
            }
        };
        let turn = self
            .0
            .waiting_join
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        // Joined already: the stop came between that and the file's removal.
        let there = self.0.site.now.lock_ok().as_ref().and_then(site_id);
        if there.is_some_and(|id| id == idn_common::hex::hex(&token.ca_fingerprint)) {
            return self.keep_waiting(turn, None);
        }
        self.0.status.lock_ok().waiting = Some(site.clone());
        say(&format!(
            "still waiting for an administrator to admit this machine to {}",
            site_named(&site)
        ));
        self.ask_on(token, site, turn);
    }

    /// Ends a token join still waiting to be admitted, if one is: this machine asks no
    /// more, and an administrator's yes that comes later joins nothing here. For whatever
    /// takes its place by a person's choice: a join by code, another site made active by
    /// hand, leaving. (Only another token join ended it: the machine moved to that site
    /// when it was admitted, hours after it was told to leave.)
    pub fn cancel_waiting(&self) {
        let turn = {
            let mut st = self.0.status.lock_ok();
            st.waiting = None;
            st.waiting_error = None;
            self.0
                .waiting_join
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1
        };
        self.keep_waiting(turn, None);
    }

    /// A join's certificate kept as a remembered site and made the active one.
    fn joined(&self, joined: &Joined) -> io::Result<()> {
        self.0.sites.join(joined)?;
        self.refresh_site();
        Ok(())
    }

    /// A waiting join to `site` (its name, empty when it gave none) asked again every
    /// `every` until the site admits this machine (joined then, as
    /// [`enrol`](Self::enrol) does), refuses it, or forgets the request; ended by a newer
    /// join, by [`cancel_waiting`](Self::cancel_waiting) and when the link stops (taken up
    /// again at the next start). A Site Manager that can't be reached is asked again, and so
    /// is one that admitted this machine when keeping that failed here: the disk may have
    /// room later. (One failed write threw the admission away.)
    pub(super) async fn ask_until_admitted(
        &self,
        token: crate::token::Token,
        site: String,
        turn: u64,
        every: Duration,
    ) {
        use std::sync::atomic::Ordering::SeqCst;
        let named = site_named(&site);
        let over = || self.0.waiting_join.load(SeqCst) != turn;
        let mut wait = every;
        let mut not_kept = Backoff::new(every, WAITING_KEEP_MOST);
        loop {
            tokio::time::sleep(wait).await;
            if self.stopped() {
                return;
            }
            if over() {
                idn_open_protocol::log::log(&format!(
                    "link: no longer asking to join {named}: something else was chosen since"
                ));
                return;
            }
            let answer = self.join(&token, JOIN_WAIT).await;
            // (Ended while it was asked. Admitted in that moment, the site has enrolled the
            // machine by now: not joined here all the same.)
            if over() {
                idn_open_protocol::log::log(&match answer {
                    Ok(JoinAnswer::Joined(_)) => format!(
                        "link: admitted to {named} after something else was chosen: not joined (that site lists this machine, offline)"
                    ),
                    _ => format!(
                        "link: no longer asking to join {named}: something else was chosen since"
                    ),
                });
                return;
            }
            // (The log's line: its words give its level, a refusal's a warning.)
            let (ended, line) = match answer {
                Ok(JoinAnswer::Waiting(_)) => continue,
                Ok(JoinAnswer::Joined(joined)) => {
                    let me = self.clone();
                    // (Refused a thread: the system's own error, one that may pass.)
                    match crate::blocking::run("keeping the joined site", move || {
                        me.joined(&joined)
                    })
                    .await
                    .and_then(|r| r)
                    {
                        Ok(()) => (None, format!("link: admitted to {named}: joined")),
                        Err(e) if may_pass(&e) => {
                            wait = not_kept.next();
                            let why = e.to_string();
                            let mut st = self.0.status.lock_ok();
                            if !over() && st.waiting_error.as_ref() != Some(&why) {
                                idn_open_protocol::log::log(&format!(
                                    "link: admitted to {named}, but keeping the site failed: {why}; tried again"
                                ));
                                st.waiting_error = Some(why);
                            }
                            continue;
                        }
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
            {
                let mut st = self.0.status.lock_ok();
                if !over() {
                    st.waiting = None;
                    st.waiting_error = ended;
                }
            }
            let me = self.clone();
            let kept = crate::blocking::run("removing the waiting join's file", move || {
                me.keep_waiting(turn, None)
            })
            .await;
            // (Refused a thread: removed here, a small file.)
            if kept.is_err() {
                self.keep_waiting(turn, None);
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
    /// when connected) and ends the link, and a token join still waiting.
    pub fn leave(&self) -> io::Result<()> {
        self.0.sites.leave()?;
        self.cancel_waiting();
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
        let spawned = crate::blocking::start("telling the Site Manager we leave", move || {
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
