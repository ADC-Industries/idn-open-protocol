//! Trying a site before joining it: the site the Node follows for a while, and leaving it again.

use super::*;

impl NodeCore {
    /// The site being asked to join, found on the network and not kept yet, if any.
    pub fn trial_site(&self) -> Option<TrialSite> {
        self.trial_site.lock_ok().clone()
    }

    /// Asks the site found at `server` to join, without keeping its address: kept once it
    /// approves and this machine joins ([`NodeCore::follow_trial_site`]). Not once a site
    /// or a server is set, or the search is off (a change made while the network was
    /// looked at: its trial and slot stayed behind), nor while the hosting program runs a
    /// Site Manager beside this Node (its site is that one's).
    pub fn try_site(&self, server: String, name: String) {
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        if now.server.is_some()
            || now.site.is_some()
            || !self.auto_site_on(&now)
            || self.own_site_manager.lock_ok().is_some()
        {
            return;
        }
        // Its own slot (§N.43), kept as the site's if it approves.
        let slot = match self.new_slot() {
            Ok(slot) => {
                let r = sites::SiteRecord {
                    server: server.clone(),
                    name: name.clone(),
                    ..Default::default()
                };
                self.save_record(&slot, &r);
                Some(slot)
            }
            Err(e) => {
                self.log(&format!("site: no folder to ask {name} from: {e}"));
                None
            }
        };
        let old = self.trial_site.lock_ok().replace(TrialSite {
            server,
            name,
            slot,
            failing_since: None,
        });
        if let Some(slot) = old.and_then(|t| t.slot) {
            self.drop_slot(&slot);
        }
        self.rebuild_member();
    }

    /// Each round of the site loop: a trial site that approved this machine (it joined) is
    /// kept as the server; one that denied it, or hasn't answered for 2 minutes, is
    /// forgotten, and the search goes on.
    pub fn follow_trial_site(&self) {
        let Some(t) = self.trial_site() else { return };
        if self.settings().server.is_some() {
            // A server set meanwhile: the site being asked isn't any more; its slot goes
            // unless it is the active site's (it stayed listed as a site not joined).
            let _one_at_a_time = self.changing.lock_ok();
            let s = self.settings();
            if let Some(t) = self.trial_site.lock_ok().take()
                && let Some(slot) = t.slot
                && s.site.as_deref() != Some(slot.as_str())
            {
                self.let_go_unjoined(Some(&slot));
            }
            return;
        }
        let state = self.enrollment().map(|e| e.state());
        match state {
            Some(TrustState::Enrolled { .. }) => {
                let _one_at_a_time = self.changing.lock_ok();
                let now = self.settings();
                // (Still the same site being asked, and no server set meanwhile.)
                let same = self
                    .trial_site
                    .lock_ok()
                    .as_ref()
                    .is_some_and(|x| x.slot == t.slot && x.server == t.server);
                if !same || now.server.is_some() {
                    return;
                }
                let mut s = now.clone();
                s.server = Some(t.server.clone());
                // Its slot is the active site's from now (§N.43).
                s.site = t.slot.clone();
                // Kept as it is: the membership already runs on it (restarting it would
                // drop the connection the site just approved). The site being asked ends
                // only once saved: a save that failed left the machine enrolled in no
                // site, with nothing to try again; it is tried
                // again at the next round.
                let kept = self.commit(
                    &now,
                    s,
                    Commit {
                        member_runs: true,
                        ..Default::default()
                    },
                );
                match kept {
                    Ok(()) => self.log(&format!(
                        "site: {} approved this machine; its address {} kept",
                        t.name, t.server
                    )),
                    Err(e) => self.log(&format!("site: keeping its address: {e}")),
                }
            }
            Some(TrustState::Denied) | Some(TrustState::Revoked) => {
                self.drop_trial_site("it refused this machine")
            }
            Some(s) if waits_for_a_person(&s) => {
                if let Some(x) = self.trial_site.lock_ok().as_mut() {
                    x.failing_since = None;
                }
            }
            _ => {
                let since = {
                    let mut g = self.trial_site.lock_ok();
                    let Some(x) = g.as_mut() else { return };
                    *x.failing_since.get_or_insert_with(Instant::now)
                };
                if since.elapsed() >= Duration::from_secs(120) {
                    self.drop_trial_site("it hasn't answered for 2 minutes");
                }
            }
        }
    }

    pub(super) fn drop_trial_site(&self, why: &str) {
        let Some(t) = self.trial_site.lock_ok().take() else {
            return;
        };
        if let Some(slot) = &t.slot {
            self.drop_slot(slot);
        }
        self.log(&format!(
            "site: not joining {} at {}: {why}; looking for a site again",
            t.name, t.server
        ));
        self.rebuild_member();
    }
}

/// The site being asked has answered, and a person is to do something next: approve this
/// machine there, or confirm or type a code here. (Given up and found again, a site that takes
/// no codes would be asked for approval by itself.)
fn waits_for_a_person(s: &TrustState) -> bool {
    match s {
        TrustState::Pending { .. }
        | TrustState::ConfirmCode { .. }
        | TrustState::WaitingForPairing
        | TrustState::CodeNeeded
        | TrustState::CodeAccepted
        | TrustState::WrongCode { .. }
        | TrustState::CodeExpired => true,
        TrustState::Error(why) => why == idn_open_protocol::trust::CODE_NOT_TAKEN,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A site that takes no codes is kept as the one being asked, as one with a wrong code
    /// is; one that can't be reached is given up in time.
    #[test]
    fn a_site_that_takes_no_codes_is_not_searched_for_anew() {
        let error = |why: &str| TrustState::Error(why.into());
        assert!(waits_for_a_person(&error(
            idn_open_protocol::trust::CODE_NOT_TAKEN
        )));
        assert!(waits_for_a_person(&TrustState::WrongCode { left: 2 }));
        assert!(!waits_for_a_person(&error("no route")));
        assert!(!waits_for_a_person(&TrustState::NoAuthority));
    }
}
