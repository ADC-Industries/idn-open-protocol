//! Which machines a release can reach, and sending it to them each the way it is reached.

use super::*;
use idn_open_protocol::update::INSTALLED_ALREADY;

impl Updates {
    // ---- which machine, which way

    /// Every machine an update reaches, once, by the site's one presence list
    /// ([`crate::reach::presence_of`], E9) and its one rule for an update's ways
    /// ([`crate::reach::Purpose::Update`]): the trust connection when its Node reports its
    /// update state there, then its link when it is connected (tried when the LAN gives no
    /// answer: a lab check); a machine on neither now but known to the link is held for
    /// it until it connects. What is known of it is its first way's; its tags the link
    /// record's (a LAN machine with one is offered by tag too), else those it was given
    /// on the LAN (§SM.4.5).
    pub(super) fn census(&self) -> Vec<Reach> {
        use crate::reach::{LinkSeen, Purpose, TrustSeen, Way};
        let get = |w: &RwLock<Option<Arc<dyn UpdateWay>>>| {
            w.read().unwrap_or_else(|e| e.into_inner()).clone()
        };
        let (lan, link) = (get(&self.lan), get(&self.link));
        let facts_of =
            |w: &Option<Arc<dyn UpdateWay>>| w.as_ref().map(|w| w.machines()).unwrap_or_default();
        let (lan_facts, link_facts) = (facts_of(&lan), facts_of(&link));
        let trust: Vec<TrustSeen> = lan_facts
            .iter()
            .map(|(fp, f)| TrustSeen {
                fingerprint: fp.clone(),
                name: f.name.clone(),
                reporting: true,
                revoked: false,
            })
            .collect();
        // (The link way lists its records, revoked ones left out; connected or not, an
        // update can wait there.)
        let seen: Vec<LinkSeen> = link_facts
            .iter()
            .map(|(fp, f)| LinkSeen {
                fingerprint: fp.clone(),
                name: f.name.clone(),
                tags: f.tags.clone(),
                online: link.as_ref().is_some_and(|w| w.connected(fp)),
                revoked: false,
            })
            .collect();
        let find = |facts: &[(String, UpdateFacts)], fp: &str| {
            facts.iter().find(|(f, _)| f == fp).map(|(_, x)| x.clone())
        };
        // A machine with no link record has the tags it was given on the LAN (§SM.4.5).
        let lan_tags = crate::machines::lan_tags(&self.store, self.log_name.as_deref());
        // A machine that reports only a default name goes by the one it has here.
        let enrolled: BTreeMap<String, String> = self
            .authority
            .devices()
            .into_iter()
            .map(|d| (d.fingerprint, d.name))
            .collect();
        crate::reach::presence_of(&trust, &seen)
            .into_iter()
            .filter_map(|r| {
                let ways: Vec<WayFacts> = r
                    .ways_for(Purpose::Update)
                    .into_iter()
                    .filter_map(|w| match w {
                        Way::Trust => Some((lan.clone()?, &lan_facts[..])),
                        Way::Link => Some((link.clone()?, &link_facts[..])),
                    })
                    .collect();
                let first_facts: &[(String, UpdateFacts)] = ways.first()?.1;
                let mut facts = find(first_facts, &r.fingerprint)?;
                let ways: Vec<Arc<dyn UpdateWay>> = ways.into_iter().map(|(w, _)| w).collect();
                if facts.tags.is_empty() {
                    facts.tags = r.tags.clone();
                }
                if facts.tags.is_empty() && !r.held {
                    facts.tags = lan_tags.get(&r.fingerprint).cloned().unwrap_or_default();
                }
                if facts.name.is_empty() {
                    let record = find(&link_facts[..], &r.fingerprint).map(|f| f.name);
                    let known = enrolled
                        .get(&r.fingerprint)
                        .filter(|n| !n.is_empty())
                        .unwrap_or(&r.fingerprint);
                    facts.name =
                        crate::machines::name_now(None, record.as_deref(), known).to_owned();
                }
                Some((r.fingerprint, ways, facts))
            })
            .collect()
    }

    /// Why machine `facts` isn't sent release `r` with others: it can't take it
    /// ([`unfit`](Self::unfit)), or has it. `None`: it is.
    pub(super) fn refusal(&self, fp: &str, facts: &UpdateFacts, r: &Release) -> Option<String> {
        let m = &r.manifest;
        self.unfit(fp, facts, r).or_else(|| {
            // (Its Node would refuse it: as the first machine, that stopped the rollout.)
            has_version(facts, &m.version)
                .then(|| format!("{} {} {INSTALLED_ALREADY}", m.product, m.version))
        })
    }

    /// Why machine `facts` can't take release `r` (another carrier or none, a track that
    /// doesn't take it, an install under way); `None`: it can.
    pub(super) fn unfit(&self, fp: &str, facts: &UpdateFacts, r: &Release) -> Option<String> {
        let (product, track) = (&r.manifest.product, &r.manifest.track);
        if facts.carrier.is_empty() {
            return Some(
                "no carrier registered: the application that installed IDN there updates it".into(),
            );
        }
        if facts.carrier != *product {
            return Some(format!(
                "carried by {}, not {product}: its releases only",
                facts.carrier
            ));
        }
        let t = machine_track(&self.authority, fp);
        if !release::track_fits(track, &t) {
            return Some(format!(
                "a {track} release, and the machine is on the {t} track"
            ));
        }
        // (The same release again while it fetches that one: held anew, not refused.)
        if facts.update.as_ref().is_some_and(|(s, v)| {
            matches!(s.as_str(), "downloading" | "installing") && *v != r.manifest.version
        }) {
            return Some("the carrier is installing one: wait until it is done".into());
        }
        None
    }

    /// Sends `r` to each of `to` (each checked first), [`sends_at_once`] at a time (a
    /// thread each: 200 machines were 200 threads); their results in order. `downgrade`:
    /// also where a newer one is installed (the machine refuses it otherwise).
    pub(super) fn send_all(
        &self,
        to: &[&Reach],
        r: &Release,
        token: &str,
        when: &str,
        downgrade: bool,
        by: &str,
    ) -> Vec<SendResult> {
        let mut out = Vec::with_capacity(to.len());
        for some in to.chunks(sends_at_once()) {
            // The site stopping: the rest said so at once, not each asked and waited for.
            if self.authority.closing() {
                let n = out.len();
                out.extend(
                    to[n..]
                        .iter()
                        .map(|(fp, ..)| (fp.clone(), Err("the site is stopping".to_owned()))),
                );
                break;
            }
            out.extend(self.send_some(some, r, token, when, downgrade, by));
        }
        out
    }

    /// [`send_all`](Self::send_all)'s: `to` all at once.
    pub(super) fn send_some(
        &self,
        to: &[&Reach],
        r: &Release,
        token: &str,
        when: &str,
        downgrade: bool,
        by: &str,
    ) -> Vec<SendResult> {
        std::thread::scope(|s| {
            let running: Vec<_> = to
                .iter()
                .map(|(fp, ways, facts)| {
                    let t = s.spawn(move || {
                        self.send_one(fp, ways, facts, r, token, when, downgrade, by)
                    });
                    (fp.clone(), t)
                })
                .collect();
            running
                .into_iter()
                .map(|(fp, t)| {
                    let res = t
                        .join()
                        .unwrap_or_else(|_| Err("internal error sending the update".into()));
                    (fp, res)
                })
                .collect()
        })
    }

    /// Sends `r` to machine `fp` (checked first) by its `ways` in order
    /// ([`crate::reach::deliver`]: the LAN first, then its link when the LAN gives no
    /// answer; a lab check): how it went, and so in the audit, one entry a machine
    /// (`update.delivery`, `via` `lan` or `link`; after the offer's own entry, which is
    /// written before any is sent).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_one(
        &self,
        fp: &str,
        ways: &[Arc<dyn UpdateWay>],
        facts: &UpdateFacts,
        r: &Release,
        token: &str,
        when: &str,
        downgrade: bool,
        by: &str,
    ) -> Result<Via, String> {
        let (via, res) = match self.unfit(fp, facts, r) {
            Some(why) => (None, Err(why)),
            None => {
                // The way it last went out on with no answer, if any.
                let mut unanswered_on = None;
                let (way, tried) = crate::reach::deliver(ways, |w| {
                    let t = w.send(fp, r, token, when, downgrade, by);
                    if matches!(t, Tried::NoAnswer { sent: true, .. }) {
                        unanswered_on = Some(w.name());
                    }
                    t
                });
                let way = way.map(|w| w.name());
                match tried {
                    Tried::Taken(()) => {
                        let kept = way.unwrap_or("lan");
                        // The newest offer only, the one way: anything held for it the
                        // other way withdrawn (sent on the LAN, nothing held for
                        // the link).
                        self.withdraw_others(fp, kept, by);
                        // (An earlier offer's lost answer no longer waited for.)
                        self.unanswered.lock_ok().remove(fp);
                        let via = if kept == "lan" { Via::Lan } else { Via::Link };
                        (Some(kept), Ok(via))
                    }
                    Tried::Refused(why) => (way, Err(why)),
                    // Sent, and no answer in time on any way: it may have taken it, its
                    // answer lost (a lab check: reported refused, and the machine installed
                    // it). Not refused: what it reports next settles it (`tick`).
                    Tried::NoAnswer { sent: true, .. } => {
                        let on = unanswered_on.unwrap_or("lan");
                        self.withdraw_others(fp, on, by);
                        let mut before = AtOffer::default();
                        before.note(ways.first().map_or("lan", |w| w.name()), facts);
                        before.on_lan_now();
                        let since = (r.manifest.version.clone(), Instant::now(), before);
                        self.unanswered.lock_ok().insert(fp.to_owned(), since);
                        (Some(on), Ok(Via::Unanswered))
                    }
                    Tried::NoAnswer { why, .. } => (None, Err(why)),
                }
            }
        };
        self.audit_delivery(fp, r, when, by, via, &res);
        res
    }

    /// How sending `r` to machine `fp` went, in the audit (`via`: the way, if it went).
    pub(super) fn audit_delivery(
        &self,
        fp: &str,
        r: &Release,
        when: &str,
        by: &str,
        via: Option<&str>,
        res: &Result<Via, String>,
    ) {
        self.audit(
            by,
            fp,
            "update.delivery",
            json!({
                "product": r.manifest.product, "version": r.manifest.version, "when": when,
                "via": via, "result": delivery_state(res), "why": res.as_ref().err(),
            }),
        );
    }

    /// Anything held for machine `fp` on the ways other than `kept` withdrawn: the newest
    /// offer (or a rollback) only, the one way.
    pub(super) fn withdraw_others(&self, fp: &str, kept: &str, by: &str) {
        for w in self.ways() {
            if w.name() != kept {
                w.withdraw(fp, by);
            }
        }
    }
}

/// Whether a machine reports that it has `version`: installed from here, or gone back to.
fn has_version(facts: &UpdateFacts, version: &str) -> bool {
    facts
        .update
        .as_ref()
        .is_some_and(|(s, v)| v == version && matches!(s.as_str(), "done" | "rolled_back"))
}

/// Whether a machine refused `version` when last offered it, as it had it then. It may have
/// another by now (its report stays until the next offer): asked all the same, but not as the
/// first.
pub(super) fn had_version(facts: &UpdateFacts, version: &str) -> bool {
    facts
        .update
        .as_ref()
        .is_some_and(|(s, v)| v == version && s == "failed" && has_it(&facts.error))
}

/// Whether a refusal with `why` says that the machine has the version.
pub(super) fn has_it(why: &str) -> bool {
    why.contains(INSTALLED_ALREADY)
}

/// The way a release went to a machine, as the API and the audit say it (`lan`, `link`;
/// one with no answer in time went on the LAN).
pub(super) fn via_name(v: Via) -> &'static str {
    match v {
        Via::Lan | Via::Unanswered => "lan",
        Via::Link => "link",
    }
}

/// How sending a release to a machine went, as the API and the audit say it.
pub(super) fn delivery_state(r: &Result<Via, String>) -> &'static str {
    match r {
        Ok(Via::Lan) => "sent",
        Ok(Via::Link) => "held for the link",
        Ok(Via::Unanswered) => "unanswered",
        Err(_) => "refused",
    }
}

/// The answer when no machine chosen takes the release: their reasons, each once (one
/// machine's: its reason as is).
pub(super) fn all_refused(refused: &[SendResult]) -> String {
    let mut why: Vec<&str> = Vec::new();
    for w in refused
        .iter()
        .filter_map(|(_, r)| r.as_ref().err().map(String::as_str))
    {
        if !why.contains(&w) {
            why.push(w);
        }
    }
    if why.is_empty() {
        "choose the machines".into()
    } else {
        why.join("; ")
    }
}
