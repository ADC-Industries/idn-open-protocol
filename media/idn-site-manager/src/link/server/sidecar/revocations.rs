//! Revocations the application applies (sidecar §SC.5): idempotent and add-only, for
//! machines this Site Manager knows or not (revoked after the snapshot it was restored
//! from). After a start, with `revocations_first`, machine links wait for the first call.

use super::*;

impl SiteManager {
    /// Applies the application's list of revoked fingerprints: each not yet revoked is
    /// revoked now (its link closed, refused from now on, known machine or not); none is
    /// ever un-revoked. The first call since the start lets machine links in. The answer's
    /// `unlisted` (left out when 0): how many of them the site's other machines aren't told
    /// of, their revocation list being full ([`Authority::unlisted`]).
    pub fn apply_revocations(&self, list: &[String], by: &str) -> io::Result<serde_json::Value> {
        let mut fps = Vec::with_capacity(list.len());
        for f in list {
            let f = f.trim().to_ascii_lowercase().replace(':', "");
            if !fingerprint_ok(&f) {
                return Err(idn_common::err::invalid_input(format!(
                    "{f:?} isn't a machine's fingerprint (64 hex digits)"
                )));
            }
            fps.push(f);
        }
        fps.sort();
        fps.dedup();
        let (added, already) = self.revoke_fingerprints(&fps, by, "revocations.apply")?;
        let first = !self
            .0
            .sidecar
            .revocations_applied
            .swap(true, std::sync::atomic::Ordering::Relaxed);
        if first || added > 0 {
            self.log(&format!(
                "site manager: revocations applied: {added} new, {already} already revoked{}",
                if first && self.revocations_first() {
                    "; machine links taken from now on"
                } else {
                    ""
                }
            ));
        }
        if added > 0 || first {
            self.journal(serde_json::json!({
                "event": "revocations_applied", "added": added, "already": already,
            }));
        }
        let mut answer = serde_json::json!({
            "ok": true, "added": added, "already": already, "links_open": true,
        });
        // (Refused by this Site Manager all the same; the caller is told, each time.)
        let unlisted = self.0.authority.unlisted(&fps).len();
        if unlisted > 0 {
            answer["unlisted"] = unlisted.into();
        }
        Ok(answer)
    }

    /// The revocations that the list machine `fp` holds (`crl` of its hello `h`) names and
    /// this Site Manager lacks, restored from a backup made before them: each revoked here
    /// again, with an audit line of what came and from whom. Only what the site's CA signed
    /// counts, so a machine can't make any up. True when there was any.
    pub(in crate::link::server) fn take_back_revocations(
        &self,
        fp: &str,
        h: &serde_json::Value,
    ) -> bool {
        let Some(der) = h["crl"].as_str().and_then(unb64) else {
            return false;
        };
        let got = match self.0.authority.take_back(&der) {
            Ok(got) if got.is_empty() => return false,
            Ok(got) => got,
            Err(e) => {
                self.log(&format!(
                    "site manager: the revocation list {fp} holds isn't one of this site's: {e}"
                ));
                return false;
            }
        };
        self.taken_back(fp, &got);
        true
    }

    /// The revocations `got` that the site's CA took back from the list machine `fp` holds
    /// (its link's, or its trust connection's): those machines revoked here too, and audited.
    pub(crate) fn taken_back(&self, fp: &str, got: &idn_authority::TakenBack) {
        let (machines, certificates) = (got.machines.len(), got.certificates);
        self.log(&format!(
            "site manager: {fp} holds revocations this site had lost (restored from a backup?): \
             {machines} machines and {certificates} certificates revoked again"
        ));
        if let Err(e) = self.revoke_fingerprints(&got.machines, "site", "machine.list") {
            self.log(&format!("site manager: revoking them again: {e}"));
        }
        self.audit(
            "site",
            fp,
            "revocations.taken_back",
            serde_json::json!({ "machines": machines, "certificates": certificates }),
        );
        self.files_changed();
    }

    /// Every fingerprint revoked here, with when and by whom.
    pub fn revocations(&self) -> io::Result<Vec<serde_json::Value>> {
        let mut out = Vec::new();
        self.0.store.read(|r| {
            r.scan(REVOKED, .., false, |k, v| {
                let mut j: serde_json::Value =
                    serde_json::from_slice(&v).unwrap_or_else(|_| serde_json::json!({}));
                j["fingerprint"] = k.into();
                out.push(j);
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// Revokes a machine from the API: a known machine (its record, or any certificate
    /// the site CA ever gave it, one it left the site with included) only. `Ok(false)`:
    /// no such machine.
    pub fn revoke_machine(&self, fp: &str, by: &str) -> io::Result<bool> {
        let known = self.0.authority.ever_enrolled(fp) || self.find_machine(fp)?.is_some();
        if !known {
            return Ok(false);
        }
        self.revoke_fingerprints(&[fp.to_owned()], by, "api")?;
        Ok(true)
    }

    /// Whether `fp` is on the list of revoked fingerprints. `Err`: the list can't be read
    /// now; the callers refuse (read as "not listed", a store error let a revoked machine
    /// link).
    pub(super) fn listed_revoked(&self, fp: &str) -> io::Result<bool> {
        Ok(self.0.store.read(|r| r.get(REVOKED, fp))?.is_some())
    }

    /// Revokes fingerprints, whether this Site Manager knows them or not: listed for good,
    /// their records marked, the site CA's certificates of them revoked where it has any,
    /// each on the site CA's denied list (so no join by passphrase, code, approval or
    /// token lets it back in) and named in the revocation list every machine gets (so they
    /// refuse it too), their links closed. Returns (newly revoked, revoked
    /// already).
    ///
    /// Done in bulk, so a list of 100 000 doesn't hold the links' gate for minutes: one
    /// read finds what needs doing, one commit lists and marks it all, and the CA and the
    /// audit are touched only for what was newly revoked.
    pub(in crate::link::server) fn revoke_fingerprints(
        &self,
        fps: &[String],
        by: &str,
        source: &str,
    ) -> io::Result<(usize, usize)> {
        let record = |v: &[u8]| serde_json::from_slice::<Machine>(v).ok();
        // What needs anything: not listed yet, or a record not yet marked.
        let todo: Vec<&str> = self.0.store.read(|r| {
            let mut todo = Vec::new();
            for fp in fps {
                let unlisted = r.get(REVOKED, fp.as_str())?.is_none();
                let unmarked = r
                    .get(MACHINES, fp.as_str())?
                    .and_then(|v| record(&v))
                    .is_some_and(|m| !m.revoked);
                if unlisted || unmarked {
                    todo.push(fp.as_str());
                }
            }
            Ok(todo)
        })?;
        // Listed and marked in one commit, each checked again inside it: a revoke or a
        // recovery (§SC.6) may have come between. A recovery writes its record in a
        // transaction that checks the list, so it either comes first (and its record is
        // marked here) or sees the fingerprint listed.
        // (fingerprint, a machine this Site Manager has a record of)
        let mut added: Vec<(String, bool)> = Vec::new();
        if !todo.is_empty() {
            let rec = serde_json::to_vec(&serde_json::json!({ "at_ms": wire::now_ms(),
                "by": by, "source": source }))
            .map_err(err)?;
            self.0.store.write(|w| {
                for fp in todo {
                    // What waits to go down to it goes with it.
                    SiteManager::drop_down_in(w, fp)?;
                    let was_listed = w.get(REVOKED, fp)?.is_some();
                    if !was_listed {
                        w.insert(REVOKED, fp, rec.as_slice())?;
                    }
                    let m = w.get(MACHINES, fp)?.and_then(|v| record(&v));
                    let has_record = m.is_some();
                    // Newly revoked: a machine whose record wasn't, or a fingerprint not
                    // listed before.
                    let newly = match m {
                        Some(mut m) if !m.revoked => {
                            m.revoked = true;
                            w.insert(
                                MACHINES,
                                fp,
                                serde_json::to_vec(&m).map_err(err)?.as_slice(),
                            )?;
                            true
                        }
                        Some(_) => false,
                        None => !was_listed,
                    };
                    if newly {
                        added.push((fp.to_owned(), has_record));
                    }
                }
                Ok(())
            })?;
            self.records_changed();
        }
        // The CA's own list (and so its revocation list): only for a machine it knows with
        // a certificate not yet revoked; every fingerprint given is looked at, which also
        // mends a CA a stop left behind the list.
        // A failure there (its files not written) is returned at the end: the CA has
        // revoked in memory regardless, and the links must still close.
        let given: std::collections::HashSet<&str> = fps.iter().map(String::as_str).collect();
        let mut on_ca = std::collections::HashSet::new();
        let mut ca_changed = false;
        let mut ca_err: Option<io::Error> = None;
        for d in self.0.authority.devices() {
            if !given.contains(d.fingerprint.as_str()) {
                continue;
            }
            if !d.revoked {
                match self.0.authority.revoke(&d.fingerprint) {
                    Ok(()) => ca_changed = true,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        ca_changed = true;
                        ca_err = ca_err.or(Some(e));
                    }
                }
            }
            on_ca.insert(d.fingerprint);
        }
        // Denied at the CA, every one: `revoke` above only covers a machine with an active
        // certificate. One that left the site (its certificates withdrawn, not listed) or
        // that the CA never saw would otherwise be refused at the link but could still join
        // again on the LAN, and that join would take it off the revoked list (§SM.4.5).
        match self.0.authority.deny_fingerprints(fps) {
            Ok(n) => ca_changed |= n > 0,
            Err(e) => {
                ca_changed = true;
                ca_err = ca_err.or(Some(e));
            }
        }
        // The site CA's revocation list, sent to the store's copy of the folder at once.
        if ca_changed {
            self.files_changed();
        }
        // (Gone from the site: their links ending is no `offline` beside `revoked`.)
        for (fp, _) in &added {
            self.0.journal.gone(fp);
        }
        // Their links closed (a link put in after this sees the list: `still_admitted`).
        let links: Vec<(&String, Link)> = {
            let mut on = self.0.online.lock_ok();
            fps.iter()
                .filter_map(|fp| on.remove(fp.as_str()).map(|(l, _, _)| (fp, l)))
                .collect()
        };
        for (fp, l) in &links {
            l.close("revoked");
            // (Said for a machine on the link as for one on the LAN: one on the link alone
            // was removed with no line of the connection that ended, nor its address.)
            self.log(&format!(
                "site manager: {fp} revoked: its link ({}, from {}) ended",
                l.transport, l.remote
            ));
        }
        // (After their links: nothing more of theirs comes.)
        self.drop_left_by(fps);
        // Audited and told one by one for the machines this Site Manager knows; the
        // fingerprints it has never seen (listed so they can't be recovered later) in one
        // audit record: a list of thousands isn't thousands of commits.
        let mut unseen = 0usize;
        for (fp, has_record) in &added {
            if *has_record || on_ca.contains(fp) {
                self.emit(Event::Revoked(fp.clone()));
                self.audit(
                    by,
                    fp,
                    "machine.revoke",
                    serde_json::json!({ "source": source }),
                );
            } else {
                unseen += 1;
            }
        }
        if unseen > 0 {
            self.audit(
                by,
                "",
                "revocations.listed",
                serde_json::json!({ "source": source, "fingerprints": unseen }),
            );
        }
        if let Some(e) = ca_err {
            return Err(e);
        }
        Ok((added.len(), fps.len() - added.len()))
    }
}
