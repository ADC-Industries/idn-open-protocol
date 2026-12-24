//! Listing the remembered sites, making one active, forgetting one, and the server set
//! that picks or makes a slot (§N.43.2, §N.43.3).

use super::*;
use crate::server::requests::Req;

impl NodeCore {
    /// The remembered sites, in slot order.
    pub fn remembered_sites(&self) -> Vec<RememberedSite> {
        let s = self.settings();
        let found = self.sites_seen.lock_ok().clone();
        let locked = self.site_locked();
        let link = self.link_now();
        // The link runs in this Node (the service's, or a user's given `--api-listen`;
        // a user's Node otherwise runs none).
        let link_runs = self.link_state.lock_ok().is_some();
        self.slots()
            .into_iter()
            .map(|slot| {
                let r = self.record(&slot);
                let active = s.site.as_deref() == Some(slot.as_str());
                // Reached over the link: a membership joined over it (its link file), or
                // one joined on the LAN that was told the link's addresses, when this Node
                // runs the link (else that membership is the LAN's only: told the
                // addresses, nothing uses them).
                let has_link = crate::link::sites::has_link_file(&self.slot_dir(&slot))
                    || (link_runs
                        && r.pushed
                            .get(LINK_URLS)
                            .is_some_and(|v| !v.trim().is_empty()));
                RememberedSite {
                    via: match (!r.server.is_empty(), has_link) {
                        (true, true) => SiteVia::Both,
                        (false, true) => SiteVia::Link,
                        _ => SiteVia::Lan,
                    },
                    link: link.as_ref().filter(|l| active && l.slot == slot).map(|l| {
                        if l.connected {
                            LinkConn::Connected
                        } else {
                            LinkConn::Connecting
                        }
                    }),
                    found: !r.id.is_empty() && found.contains(&r.id),
                    locked: active && locked,
                    joined: self.slot_joined(&slot),
                    name: r.shown_name(),
                    id: r.id,
                    server: r.server,
                    last_address: r.last_address,
                    active,
                    revoked: r.revoked,
                    damaged: r.damaged,
                    last_active: r.last_active,
                    slot,
                }
            })
            .collect()
    }

    /// The remembered sites as `<sites>` (status, IPC `sites`).
    pub fn sites_element(&self) -> Element {
        self.sites_now().element()
    }

    /// The remembered sites with the auto-switch, its holds and limits, as they are now
    /// (§N.43).
    pub(crate) fn sites_now(&self) -> crate::server::SitesNow {
        let s = self.settings();
        let auto_switch = self.auto_switch_on(&s);
        let holds = self.site_holds.lock_ok().values().cloned().collect();
        crate::server::SitesNow {
            auto_switch,
            switch_after: s.sites.switch_after,
            max: s.sites.max,
            holds,
            remembered: self.remembered_sites(),
        }
    }

    /// A slot by its name, its site's id (or the id's start, 4 characters at least) or its
    /// name.
    pub(in crate::server) fn find_slot(&self, which: &str) -> Option<String> {
        let w = which.trim();
        if w.is_empty() {
            return None;
        }
        let all = self.remembered_sites();
        all.iter()
            .find(|x| x.slot == w)
            .or_else(|| all.iter().find(|x| !x.id.is_empty() && x.id == w))
            .or_else(|| {
                let m: Vec<_> = all
                    .iter()
                    .filter(|x| w.len() >= 4 && x.id.starts_with(w))
                    .collect();
                (m.len() == 1).then(|| m[0])
            })
            .or_else(|| {
                let m: Vec<_> = all
                    .iter()
                    .filter(|x| x.name.eq_ignore_ascii_case(w))
                    .collect();
                (m.len() == 1).then(|| m[0])
            })
            .map(|x| x.slot.clone())
    }

    /// The slot of a remembered site at `server` (as set, or as last reached).
    fn slot_at(&self, server: &str) -> Option<String> {
        let host = host_of(server);
        self.slots().into_iter().find(|slot| {
            let r = self.record(slot);
            r.server.eq_ignore_ascii_case(server)
                || (!r.server.is_empty()
                    && host_of(&r.server).eq_ignore_ascii_case(&host)
                    && port_of(&r.server) == port_of(server))
                || r.last_address
                    .as_deref()
                    .is_some_and(|a| a == host && port_of(&r.server) == port_of(server))
        })
    }

    /// The joined, unrevoked sites remembered (the limit counts them).
    pub(in crate::server) fn joined_count(&self) -> usize {
        self.slots()
            .iter()
            .filter(|s| self.slot_joined(s) && !self.record(s).revoked)
            .count()
    }

    /// The settings with `server` set (from a change of settings, `changing` held): a
    /// remembered site there is switched to, a new one gets a slot of its own and the
    /// active site is kept remembered (§N.43.2); `None` leaves every site inactive. The
    /// slot left (an unfinished join) is let go by the caller once the change is saved
    /// ([`Self::let_go_unjoined`]): a change that fails after this kept it. With the
    /// settings, the slot made here, if one was (for the caller to drop if the change
    /// fails after this: only that one, not a slot made meanwhile by someone else).
    pub(in crate::server) fn settings_for_server(
        &self,
        now: &Settings,
        server: Option<String>,
    ) -> io::Result<(Settings, Option<String>)> {
        let server = server
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        if server == now.server {
            return Ok((now.clone(), None));
        }
        self.tag_crashes();
        let Some(server) = server else {
            // No site, by choice: the auto-switch doesn't undo it while the Node runs
            // (§N.43.2: "leaves every site inactive").
            self.pause_auto_switch();
            return Ok((self.compose(now, None), None));
        };
        if let Some(slot) = self.slot_at(&server) {
            if self.record(&slot).revoked {
                return Err(Code::CodeRevoked
                    .io("that site revoked this machine: forget it first, then join it again"));
            }
            return Ok((self.compose(now, Some(&slot)), None));
        }
        if self.joined_count() >= now.sites.max as usize {
            self.problem_events.emit(
                "too_many_sites",
                "warning",
                &format!(
                    "this machine remembers {} sites already: forget one to join another",
                    now.sites.max
                ),
                serde_json::json!({"max": now.sites.max}),
            );
            return Err(too_many_sites(now.sites.max));
        }
        let slot = self.new_slot()?;
        let r = SiteRecord {
            server: server.clone(),
            name: host_of(&server),
            ..Default::default()
        };
        if let Err(e) = self.keep_record(&slot, &r) {
            self.drop_slot(&slot);
            return Err(e);
        }
        let mut s = self.compose(now, Some(&slot));
        // (A passphrase of the machine's own, set before any site, goes with the first.)
        if now.site.is_none() && s.psk.is_none() {
            s.psk = now.psk;
        }
        Ok((s, Some(slot)))
    }

    /// The auto-switch waits until the active site has been connected and lost again (a
    /// choice by hand; no site by choice: until the next start).
    pub(in crate::server) fn pause_auto_switch(&self) {
        self.auto_paused.store(true, Ordering::Relaxed);
        // Counted as lost already: the next turn out of reach doesn't end the pause.
        self.auto_lost.store(true, Ordering::Relaxed);
    }

    /// Makes `which` (a slot, site id or name) the active site (§N.43.2): by hand, or by
    /// the auto-switch (`auto`).
    pub fn switch_site(&self, which: &str, auto: bool) -> Result<(), Refusal> {
        let slot = self
            .find_slot(which)
            .ok_or_else(|| Code::NotFound.why(format!("no remembered site {which:?}")))?;
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        if now.site.as_deref() == Some(slot.as_str()) {
            return Ok(());
        }
        if self.site_locked() {
            return Err(Code::SiteLocked
                .why("this machine is locked by its site: its Site Manager lets it go"));
        }
        // A hold that came while the network was searched.
        if auto && !self.site_holds.lock_ok().is_empty() {
            return Err(Code::Conflict.why("a program holds the auto-switch back"));
        }
        if self.runs_own_site_now(&now) {
            return Err(Code::Conflict
                .why("this machine runs its site's Site Manager: turn that off first"));
        }
        let r = self.record(&slot);
        if r.revoked {
            return Err(Code::CodeRevoked
                .why("that site revoked this machine: forget it, then join it again"));
        }
        if !self.slot_joined(&slot) {
            return Err(Code::Conflict.why("that site hasn't approved this machine yet"));
        }
        self.tag_crashes();
        let from = now.site.clone().map(|s| self.record(&s));
        let s = self.compose(&now, Some(&slot));
        // The slot left goes only once the change is saved, if its join never finished
        // (let go before a save that failed, the site still active had lost its folder).
        self.commit(
            &now,
            s,
            Commit {
                let_go: now.site.clone(),
                ..Default::default()
            },
        )
        .map_err(|e| Refusal::from(e).said(|e| format!("saving: {e}")))?;
        if !auto {
            // Until the site chosen has been connected and lost again (§N.43.2): not the
            // next turn it isn't connected yet.
            self.pause_auto_switch();
        }
        let text = format!(
            "switched to the site {}{}",
            r.shown_name(),
            if auto {
                " (its Site Manager found, the other not)"
            } else {
                ""
            }
        );
        self.log(&format!("sites: {text}"));
        self.problem_events.emit(
            "site_switched",
            "info",
            &text,
            serde_json::json!({
                "from": from.as_ref().map(|r| r.id.clone()),
                "from_name": from.as_ref().map(SiteRecord::shown_name),
                "to": r.id,
                "to_name": r.shown_name(),
                "why": if auto { "auto" } else { "hand" },
            }),
        );
        Ok(())
    }

    /// Forgets a remembered site that isn't active (§N.43.3): its folder deleted; the site
    /// isn't told.
    pub fn forget_site(&self, which: &str) -> Result<(), Refusal> {
        let slot = self
            .find_slot(which)
            .ok_or_else(|| Code::NotFound.why(format!("no remembered site {which:?}")))?;
        let _one_at_a_time = self.changing.lock_ok();
        if self.settings().site.as_deref() == Some(slot.as_str()) {
            return Err(Code::Conflict.why("that site is active: leave it instead"));
        }
        let r = self.record(&slot);
        // A site still being joined: the join ends with it (its membership ran on in the
        // deleted folder, and the Node looked for no other site).
        let joining = self
            .trial_site
            .lock_ok()
            .as_ref()
            .is_some_and(|t| t.slot.as_deref() == Some(slot.as_str()));
        if joining {
            self.drop_trial_site("forgotten");
        } else {
            self.drop_slot(&slot);
        }
        self.log(&format!(
            "sites: forgot the site {} ({})",
            r.shown_name(),
            if r.id.is_empty() { "not joined" } else { &r.id }
        ));
        let _ = self.events.send(self.identity().to_xml());
        Ok(())
    }

    /// Remembered sites (§N.43), listed.
    pub(in crate::server) fn req_sites(&self, rq: &Req<'_>) -> Element {
        self.sites_element().with_attr("id", &rq.id)
    }

    /// Remembered sites (§N.43): one made active, or forgotten. (As leaving: while
    /// programs need approval, only root or an elevated administrator; the request
    /// table's `AdminWhileApproving`.)
    pub(in crate::server) fn req_site_switch_or_forget(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let which = m.attr("site").unwrap_or("");
        let r = if m.name == "site_switch" {
            self.switch_site(which, false)
        } else {
            self.forget_site(which)
        };
        match r {
            Ok(()) => rq.ok(),
            Err(e) => rq.refused(e),
        }
    }
}
