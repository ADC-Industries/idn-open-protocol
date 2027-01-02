//! Offers and staged rollouts: started, ticked on, stopped, rolled back, and their state.

use super::*;
use idn_common::code::code_of;

impl Updates {
    /// Sends `product`'s `version` to the machines of `to`, `when` `now` or `restart`, each
    /// the way it is reached; `staged`: one machine first, the rest once its install is
    /// done. What it reached at once (every machine, or the first of a staged one), and the
    /// rollout as [`state`](Self::state) shows its job (`null` when no machine took it, but
    /// for a rollout whose machines have it already: that one is over, with nothing to do).
    ///
    /// One machine named alone is asked whatever it reports; with others, one that reports
    /// this version installed is left out. A pinned machine gets it only when named. Of a
    /// list, every machine refused is a refusal; so is the one machine named
    /// ([`To::Machine`]) that doesn't take it, with its name. One neither way reaches, and a
    /// tag nobody has: nothing sent.
    ///
    /// A machine refuses a release older than the one it has unless `downgrade` is set.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &self,
        product: &str,
        version: &str,
        to: &To,
        when: &str,
        staged: bool,
        downgrade: bool,
        by: &str,
    ) -> Result<(Offered, Value), SiteError> {
        if matches!(to, To::These(list) if list.is_empty()) {
            return Err("choose the machines".into());
        }
        if !matches!(when, "now" | "restart") {
            return Err("when: now or restart".into());
        }
        // One start at a time, from the check below to the job set.
        let _one = self.starting.lock_ok();
        let r = self.open(product, version).map_err(|e| {
            let code = match e.kind() {
                io::ErrorKind::NotFound => Code::NotFound,
                _ => code_of(&e),
            };
            code.why(e.to_string())
        })?;
        if let Some(j) = self.job.lock_ok().as_ref().filter(|j| j.under_way()) {
            return Err(Code::Busy.why(if j.first.is_some() {
                "an update is waiting for its first machine: wait, or stop it"
            } else {
                "an update is being sent to its machines: wait, or stop it"
            }));
        }
        let census = self.census();
        // Each refused here with why (another carrier, the track, an install, unreachable);
        // the rest in order.
        let mut refused: Vec<SendResult> = Vec::new();
        let mut take: Vec<&Reach> = Vec::new();
        let alone = match to {
            To::Machine(_) => true,
            To::These(list) => list.len() == 1,
            To::All | To::Tag(..) => false,
        };
        // Refused one that this application carries, for another reason than having it.
        let mut others_refused = false;
        for x in self.chosen(to, &census, &mut refused)? {
            let why = match alone {
                true => self.unfit(&x.0, &x.2, &r),
                false => self.refusal(&x.0, &x.2, &r),
            };
            match why {
                Some(why) => {
                    others_refused |= x.2.carrier == r.manifest.product && !has_it(&why);
                    refused.push((x.0.clone(), Err(why)));
                }
                None => take.push(x),
            }
        }
        let name = |fp: &str| {
            census
                .iter()
                .find(|(f, ..)| f == fp)
                .map_or_else(|| fp.to_owned(), |(_, _, x)| x.name.clone())
        };
        // None left that needs it: all that could take it have it. (Of a list, or the one
        // named, any other reason is a refusal.)
        let has = |(_, r): &SendResult| r.as_ref().is_err_and(|why| has_it(why));
        let nothing_to_do = take.is_empty()
            && match to {
                To::All | To::Tag(..) => !others_refused && refused.iter().any(has),
                To::These(_) => !refused.is_empty() && refused.iter().all(has),
                To::Machine(_) => false,
            };
        if take.is_empty() && !nothing_to_do {
            match (to, refused.first()) {
                (To::Machine(_), Some((fp, Err(why)))) => {
                    return Err(one_refused(Code::Conflict, &name(fp), why));
                }
                (To::These(_), _) => {
                    let known = refused
                        .iter()
                        .any(|(fp, _)| census.iter().any(|(f, ..)| f == fp));
                    let code = if known {
                        Code::Conflict
                    } else {
                        Code::MachineOffline
                    };
                    return Err(code.why(all_refused(&refused)));
                }
                _ => return Ok((self.offered(&refused, &name), Value::Null)),
            }
        }
        // One that said it had this version when last offered it: never the first, where there is
        // another (on the link its refusal comes late, or not at all when it is the same).
        let had = |x: &Reach| had_version(&x.2, version);
        if staged {
            take.sort_by_key(|x| had_version(&x.2, version));
        }
        // The first of a staged one: of a whole site or a tag, a machine there now if any
        // is (one away would hold the rest back until its time was over).
        if staged
            && matches!(to, To::All | To::Tag(..))
            && let Some(i) = take
                .iter()
                .position(|(fp, ways, _)| ways.iter().any(|w| w.connected(fp)))
            && had(take[i]) == had(take[0])
        {
            let first = take.remove(i);
            take.insert(0, first);
        }
        let token = self.new_token(&r.manifest.product, version);
        // The offer in the audit before any machine is sent it: each machine's delivery
        // has an entry of its own after it (`update.delivery`), and the link's answer
        // after that (it came first: a lab check).
        self.audit(
            by,
            "",
            "update.offer",
            json!({
                "version": version, "product": r.manifest.product, "track": r.manifest.track,
                "to": to.to_json(), "when": when, "staged": staged && take.len() > 1,
                "downgrade": downgrade,
                "machines": take.iter().map(|(_, _, f)| f.name.as_str()).collect::<Vec<_>>(),
                "refused": refused.iter().map(|(fp, r)| json!({
                    "machine": name(fp), "why": r.as_ref().err(),
                })).collect::<Vec<_>>(),
            }),
        );
        let staged = staged && take.len() > 1;
        let mut waiting: Vec<String> = take.iter().map(|x| x.0.clone()).collect();
        let mut first = if staged {
            waiting.remove(0);
            vec![take[0]]
        } else {
            take
        };
        let mut job = Job {
            product: r.manifest.product.clone(),
            version: version.to_owned(),
            when: when.to_owned(),
            downgrade,
            token,
            by: by.to_owned(),
            first: staged.then(|| first[0].0.clone()),
            rest: waiting,
            started_ms: now_ms(),
            state: if staged { "first" } else { SENDING }.into(),
            sent: refused,
            at_offer: AtOffer::default(),
        };
        let sent = loop {
            if let (true, Some((fp, ways, _))) = (staged, first.first()) {
                job.at_offer = AtOffer::now(ways, fp);
            }
            // Kept before any is sent it: the program ending while they are goes on with it at
            // the next start. (Nothing was left of it then, and the machines sent it could no
            // longer fetch its pieces.) In the store only: here it is this call that sends it.
            self.keep_job(Some(&job));
            let sent = self.send_all(&first, &r, &job.token, when, downgrade, by);
            // The first says that it has it (put there by its own installer, which its report
            // doesn't tell): the next one is the first.
            if staged && sent.iter().all(has) && !job.rest.is_empty() {
                let next = job.rest.remove(0);
                first = census.iter().filter(|(f, ..)| *f == next).collect();
                job.first = Some(next);
                job.sent.extend(sent);
                continue;
            }
            break sent;
        };
        if let (To::Machine(_), Some((fp, Err(why)))) = (to, sent.first()) {
            let there = first
                .iter()
                .any(|(fp, ways, _)| ways.iter().any(|w| w.connected(fp)));
            let code = if there {
                Code::MachineRefused
            } else {
                Code::MachineOffline
            };
            let refusal = one_refused(code, &name(fp), why);
            // (The rollout before this one is again the one kept.)
            self.keep_job(self.job.lock_ok().as_ref());
            return Err(refusal);
        }
        let first_ok = sent.first().is_some_and(|s| s.1.is_ok());
        let first_has = sent.first().is_some_and(has);
        if matches!(sent.first(), Some((_, Ok(Via::Lan | Via::Unanswered)))) {
            job.at_offer.on_lan_now();
        }
        job.sent.extend(sent);
        if nothing_to_do || (staged && first_has) {
            job.first = None;
            job.state = NOTHING_TO_DO.into();
        } else if !staged {
            job.rest.clear();
            job.state = "sent".into();
        } else if !first_ok {
            job.first = None;
            job.state = "stopped: the first machine refused it".into();
        }
        let out = (self.offered(&job.sent, &name), job_json(&job));
        self.keep_job(Some(&job));
        *self.job.lock_ok() = Some(job);
        Ok(out)
    }

    /// The machines of `to` in `census`; one of a list that isn't in it is put into
    /// `refused`.
    fn chosen<'a>(
        &self,
        to: &To,
        census: &'a [Reach],
        refused: &mut Vec<SendResult>,
    ) -> Result<Vec<&'a Reach>, SiteError> {
        let pinned = match to {
            To::All | To::Tag(..) => self.pins()?,
            To::Machine(_) | To::These(_) => Vec::new(),
        };
        let find = |fp: &str| census.iter().find(|(f, ..)| f == fp);
        Ok(match to {
            To::All => census
                .iter()
                .filter(|(fp, ..)| !pinned.contains(fp))
                .collect(),
            To::Tag(k, v) => census
                .iter()
                .filter(|(fp, _, f)| f.tags.get(k) == Some(v) && !pinned.contains(fp))
                .collect(),
            To::Machine(fp) => find(fp).into_iter().collect(),
            To::These(list) => list
                .iter()
                .filter_map(|fp| {
                    let there = find(fp);
                    if there.is_none() {
                        refused.push((
                            fp.clone(),
                            Err("it isn't reporting on the LAN and isn't a machine of the \
                                 link: try again once it is online"
                                .into()),
                        ));
                    }
                    there
                })
                .collect(),
        })
    }

    /// Results `sent` as an offer's answer says them, each machine by its `name`.
    fn offered(&self, sent: &[SendResult], name: &dyn Fn(&str) -> String) -> Offered {
        let mut out = Offered::default();
        for (fp, res) in sent {
            match res {
                Ok(Via::Unanswered) => out.unanswered.push(name(fp)),
                Ok(via) => {
                    out.via.insert(name(fp), via_name(*via).to_owned());
                    out.machines.push(name(fp));
                    if *via == Via::Link
                        && !self
                            .ways()
                            .iter()
                            .any(|w| w.name() == "link" && w.connected(fp))
                    {
                        out.held.push(name(fp));
                    }
                }
                Err(why) => out.refused.push((name(fp), why.clone())),
            }
        }
        out
    }

    /// The staged rollout's next step (every few seconds): the first machine done → the
    /// rest; failed or too long → stopped. How its install goes is what its way says since it
    /// was offered it ([`AtOffer`]: an earlier try's failure stopped the next at once). (The
    /// census is taken without the job locked: the status waits on it.) First, the
    /// machines sent a release with no answer are settled by what they report
    /// ([`settle_unanswered`](Self::settle_unanswered)).
    pub fn tick(&self) {
        self.settle_unanswered();
        let (first, token) = match self.job.lock_ok().as_ref() {
            Some(Job {
                first: Some(f),
                token,
                ..
            }) => (Some(f.clone()), token.clone()),
            // The rest's send cut short by a stop: sent on from where it was.
            Some(j) if j.state == SENDING => (None, j.token.clone()),
            _ => return,
        };
        let census = self.census();
        let Some(first) = first else {
            self.send_rest(&token, &census);
            return;
        };
        let said = census
            .iter()
            .find(|(f, ..)| *f == first)
            .and_then(|(_, ways, x)| Some((ways.first()?.name(), x)));
        let mut g = self.job.lock_ok();
        // (Stopped, or another started, meanwhile.)
        let Some(job) = g.as_mut().filter(|j| j.token == token && j.first.is_some()) else {
            return;
        };
        let before = job.at_offer.clone();
        let (state, version) = said
            .filter(|(way, x)| job.at_offer.since(way, x))
            .and_then(|(_, x)| x.update.clone())
            .unwrap_or_default();
        let limit = if job.when == "now" {
            FIRST_NOW
        } else {
            FIRST_RESTART
        };
        if version == job.version && state == "done" {
            job.first = None;
            // The rest stay listed until each is sent (kept so: a stop in the middle goes
            // on at the next start).
            job.state = SENDING.into();
            self.keep_job(Some(&*job));
            drop(g);
            self.send_rest(&token, &census);
        } else if version == job.version && matches!(state.as_str(), "failed" | "rolled_back") {
            job.first = None;
            job.state = format!(
                "stopped: the first machine {}",
                if state == "failed" {
                    "failed"
                } else {
                    "rolled back"
                }
            );
            self.keep_job(Some(&*job));
        } else if now_ms().saturating_sub(job.started_ms) > limit.as_millis() as i64 {
            job.first = None;
            job.state = "stopped: the first machine didn't finish in time".into();
            self.keep_job(Some(&*job));
        } else if job.at_offer != before {
            // (A restart knows too that its reports count now.)
            self.keep_job(Some(&*job));
        }
    }

    /// Machines sent a release on the LAN with no answer in time ([`Via::Unanswered`])
    /// settled by what they report since ([`AtOffer`]), either way (their `node/update`): that
    /// version downloading, installing or done counts as taken, its failure as refused; said once
    /// in the audit (`update.delivery`, `settled`), and a rollout's entry for it set so
    /// (a lab check: the offer was reported refused and the machine installed it). One not
    /// heard of within the day its pieces' token is good for stays "unanswered".
    pub(super) fn settle_unanswered(&self) {
        if self.unanswered.lock_ok().is_empty() {
            return;
        }
        // (Taken without the list locked: a send may add to it meanwhile.)
        let census = self.census();
        let mut settled: Vec<(String, String, Result<Via, String>)> = Vec::new();
        self.unanswered
            .lock_ok()
            .retain(|fp, (version, since, before)| {
                let said = census
                    .iter()
                    .find(|(f, ..)| f == fp)
                    .and_then(|(_, ways, x)| Some((ways.first()?.name(), x)))
                    .filter(|(way, x)| before.since(way, x))
                    .and_then(|(_, x)| x.update.clone());
                match said {
                    Some((state, v)) if v == *version && !state.is_empty() => {
                        let r = if matches!(state.as_str(), "failed" | "rolled_back") {
                            Err(format!("the machine reported {state}"))
                        } else {
                            Ok(Via::Lan)
                        };
                        settled.push((fp.clone(), version.clone(), r));
                        false
                    }
                    _ => since.elapsed() < TOKEN_FOR,
                }
            });
        if settled.is_empty() {
            return;
        }
        for (fp, version, r) in &settled {
            self.audit(
                "site manager",
                fp,
                "update.delivery",
                json!({
                    "version": version, "via": "lan", "settled": true,
                    "result": delivery_state(r), "why": r.as_ref().err(),
                }),
            );
        }
        let mut g = self.job.lock_ok();
        if let Some(job) = g.as_mut() {
            let mut changed = false;
            for (fp, res) in job.sent.iter_mut() {
                if !matches!(res, Ok(Via::Unanswered)) {
                    continue;
                }
                if let Some((_, _, r)) = settled
                    .iter()
                    .find(|(f, v, _)| f == fp && *v == job.version)
                {
                    *res = r.clone();
                    changed = true;
                }
            }
            if changed {
                self.keep_job(Some(&*job));
            }
        }
    }

    /// The rest of staged rollout `token` sent (as `census` reaches them), a group at a
    /// time, without the job locked (the status waits on it: else up to 10 s a machine).
    /// Each machine leaves `rest` only as its result is kept in `sent` (
    /// the job was kept "sent" with no rest before any was sent, and a stop lost them).
    /// Stopped meanwhile ([`stop`](Self::stop)), the groups not yet begun aren't sent.
    pub(super) fn send_rest(&self, token: &str, census: &[Reach]) {
        let Some((rest, product, version, when, downgrade, by)) = self
            .job
            .lock_ok()
            .as_ref()
            .filter(|j| j.token == token && j.state == SENDING)
            .map(|j| {
                (
                    j.rest.clone(),
                    j.product.clone(),
                    j.version.clone(),
                    j.when.clone(),
                    j.downgrade,
                    j.by.clone(),
                )
            })
        else {
            return;
        };
        let r = match self.open(&product, &version) {
            Ok(r) => r,
            // (All sent before a stop: only the state left to say.)
            Err(_) if rest.is_empty() => {
                self.rest_sent(token, Vec::new(), Some("sent"));
                return;
            }
            // The release gone meanwhile (removed, or no longer valid): the rest said,
            // the job stopped (they were never sent, and the job said "sent").
            Err(e) => {
                let why = format!("the release can't be opened: {e}");
                self.log(&format!(
                    "site manager: the rollout of {product} {version}: {why}; the rest \
                     not sent"
                ));
                let refused = rest.iter().map(|fp| (fp.clone(), Err(why.clone())));
                self.rest_sent(
                    token,
                    refused.collect(),
                    Some("stopped: the release is gone"),
                );
                return;
            }
        };
        let reach: Vec<&Reach> = rest
            .iter()
            .filter_map(|fp| census.iter().find(|(f, ..)| f == fp))
            .collect();
        for some in reach.chunks(sends_at_once()) {
            // The site stopping: the job stays as it is, sending, for the next start.
            if self.authority.closing() || !self.sending(token) {
                return;
            }
            let mut left_out: Vec<SendResult> = Vec::new();
            let mut take: Vec<&Reach> = Vec::new();
            for x in some {
                match self.refusal(&x.0, &x.2, &r) {
                    Some(why) => left_out.push((x.0.clone(), Err(why))),
                    None => take.push(x),
                }
            }
            for (fp, res) in &left_out {
                self.audit_delivery(fp, &r, &when, &by, None, res);
            }
            let mut sent = self.send_some(&take, &r, token, &when, downgrade, &by);
            sent.extend(left_out);
            self.rest_sent(token, sent, None);
        }
        // (Gone from both ways since: said, not dropped.)
        let gone: Vec<SendResult> = rest
            .iter()
            .filter(|fp| !reach.iter().any(|(f, ..)| f == *fp))
            .map(|fp| (fp.clone(), Err("no longer reachable".to_owned())))
            .collect();
        // Just after a restart a LAN machine isn't listed until it reports again: left
        // waiting (the job still sending, a later tick sends it), not said gone. (Nor are
        // they once it was stopped: they weren't to be sent.)
        if !gone.is_empty() && (self.made.elapsed() < SEEN_WAIT || !self.sending(token)) {
            return;
        }
        self.rest_sent(token, gone, Some("sent"));
    }

    /// Whether rollout `token` is still sending to its rest (not stopped, nor another in
    /// its place).
    fn sending(&self, token: &str) -> bool {
        self.job
            .lock_ok()
            .as_ref()
            .is_some_and(|j| j.token == token && j.state == SENDING)
    }

    /// Results `sent` of rollout `token` kept: each machine moved from `rest` to `sent`,
    /// and the state set to `state` if given and it wasn't stopped meanwhile; nothing if
    /// another rollout took its place.
    pub(super) fn rest_sent(&self, token: &str, sent: Vec<SendResult>, state: Option<&str>) {
        if let Some(job) = self.job.lock_ok().as_mut()
            && job.token == token
        {
            job.rest.retain(|fp| !sent.iter().any(|(f, _)| f == fp));
            job.sent.extend(sent);
            if let Some(s) = state
                && job.state == SENDING
            {
                job.state = s.into();
            }
            self.keep_job(Some(&*job));
        }
    }

    /// Stops the staged rollout under way: the rest aren't sent it, or, while they are,
    /// those whose turn hasn't come (the up to `IDN_UPDATE_SENDS` being sent it at that
    /// moment still are). The machines not sent it stay listed as waiting. `false`: none
    /// was under way, nothing stopped.
    pub fn stop(&self) -> bool {
        let mut g = self.job.lock_ok();
        let Some(j) = g.as_mut().filter(|j| j.under_way()) else {
            return false;
        };
        j.first = None;
        j.state = "stopped".into();
        self.keep_job(Some(&*j));
        true
    }

    /// The rollout under way as [`state`](Self::state)'s `job` shows it (`null`: none):
    /// without the releases' list and their signatures' checks, for what wants the job
    /// only (every site status, `GET /api/machines`).
    pub fn job(&self) -> Value {
        json!(self.job.lock_ok().as_ref().map(job_json))
    }

    /// Back to the release installed on `fp` before its current one (the machine hands the
    /// package it kept to its carrier), the way it is reached; audited. `NotFound`: neither
    /// way reaches it.
    pub fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
        let census = self.census();
        let Some(way) = census
            .iter()
            .find(|(f, ..)| f == fp)
            .and_then(|(_, ways, _)| ways.first())
        else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
        };
        let r = way.rollback(fp, by);
        self.audit(
            by,
            fp,
            "update.rollback",
            json!({ "via": way.name(), "error": r.as_ref().err().map(|e| e.to_string()) }),
        );
        // An offer held the other way withdrawn, as a send does: else it came when that
        // way next reached the machine, and put back what it was taken back from (bug
        // run 2026-12-08-2b-5).
        if r.is_ok() {
            self.withdraw_others(fp, way.name(), by);
        }
        r
    }

    /// The releases, the rollout under way, this machine's platform and the keys trusted.
    pub fn state(&self) -> Value {
        json!({
            "releases": self.releases(),
            "job": self.job.lock_ok().as_ref().map(job_json),
            "platform": release::platform(),
            "keys": self.store().key_count(),
        })
    }
}

/// The refusal of the one machine named, `name`, that didn't take a release, with `why`.
fn one_refused(code: Code, name: &str, why: &str) -> SiteError {
    let hint = if why.contains(" track") {
        " (set its update.track to beta)"
    } else {
        ""
    };
    code.why(format!("{name}: {why}{hint}"))
}

pub(super) fn job_json(j: &Job) -> Value {
    json!({"product": j.product, "version": j.version, "when": j.when, "state": j.state,
           "first": j.first, "waiting": j.rest,
           "sent": j.sent.iter().map(|(fp, r)| json!({
               // (No answer in time: not ok, not refused; its next report settles it.)
               "fingerprint": fp, "ok": matches!(r, Ok(Via::Lan | Via::Link)),
               "error": r.as_ref().err(),
               // Held for the link: taken by the Site Manager, not yet by the machine
               // (its `node/update` says how it goes; a refusal there comes later).
               "held": matches!(r, Ok(Via::Link)),
               "via": r.as_ref().ok().map(|v| via_name(*v)),
               "state": delivery_state(r),
           })).collect::<Vec<_>>()})
}
