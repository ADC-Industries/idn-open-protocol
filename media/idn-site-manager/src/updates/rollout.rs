//! Offers and staged rollouts: started, ticked on, stopped, rolled back, and their state.

use super::*;

impl Updates {
    /// Offers `product`'s `version` to the machines of `scope` (`all`,
    /// `machine:<fingerprint>` or `tag:<key>=<value>`; a pinned one only when named),
    /// `when` `now` or `restart`, each the way it is reached: the machines it went to and
    /// those it didn't, with why. A machine named that doesn't take it is an error
    /// (`InvalidInput`, its name and why); one neither way reaches: nothing.
    pub fn offer(
        &self,
        product: &str,
        version: &str,
        scope: &str,
        when: &str,
        by: &str,
    ) -> io::Result<Offered> {
        if when != "now" && when != "restart" {
            return Err(invalid("when is now or restart"));
        }
        let r = self
            .open(product, version)
            .map_err(|e| invalid(e.to_string()))?;
        let named = scope.strip_prefix("machine:");
        let pinned = if named.is_some() {
            Vec::new()
        } else {
            self.pins()?
        };
        let census = self.census();
        let tag = match scope.strip_prefix("tag:") {
            Some(t) => Some(
                t.split_once('=')
                    .ok_or_else(|| invalid("a tag scope is tag:<key>=<value>"))?,
            ),
            None if scope == "all" || named.is_some() => None,
            None => {
                return Err(invalid(
                    "a scope is all, machine:<fingerprint> or tag:<key>=<value>",
                ));
            }
        };
        let chosen: Vec<&Reach> = census
            .iter()
            .filter(|(fp, _, f)| match (named, tag) {
                (Some(n), _) => fp == n,
                (None, Some((k, v))) => {
                    f.tags.get(k).map(String::as_str) == Some(v) && !pinned.contains(fp)
                }
                (None, None) => !pinned.contains(fp),
            })
            .collect();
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
                "scope": scope, "when": when,
                "machines": chosen.iter().map(|(_, _, f)| f.name.as_str()).collect::<Vec<_>>(),
            }),
        );
        let sent = self.send_all(&chosen, &r, &token, when, by);
        let name = |fp: &str| {
            census
                .iter()
                .find(|(f, ..)| f == fp)
                .map_or_else(|| fp.to_owned(), |(_, _, x)| x.name.clone())
        };
        let mut out = Offered::default();
        for (fp, res) in &sent {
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
                Err(why) if named.is_some() => {
                    let hint = if why.contains(" track") {
                        " (set its update.track to beta)"
                    } else {
                        ""
                    };
                    return Err(invalid(format!("{}: {why}{hint}", name(fp))));
                }
                Err(why) => out.refused.push((name(fp), why.clone())),
            }
        }
        Ok(out)
    }

    /// Starts a rollout of `product`'s `version` to `to` (`when`: `now` or `restart`;
    /// `staged`: one machine first, the rest once its install is done). The job as
    /// [`state`](Self::state) shows it.
    pub fn start(
        &self,
        product: &str,
        version: &str,
        to: Vec<String>,
        when: &str,
        staged: bool,
        by: &str,
    ) -> Result<Value, String> {
        if to.is_empty() {
            return Err("choose the machines".into());
        }
        if !matches!(when, "now" | "restart") {
            return Err("when: now or restart".into());
        }
        // One start at a time, from the check below to the job set.
        let _one = self.starting.lock_ok();
        let r = self.open(product, version).map_err(|e| e.to_string())?;
        if self
            .job
            .lock_ok()
            .as_ref()
            .is_some_and(|j| j.first.is_some())
        {
            return Err("an update is waiting for its first machine: wait, or stop it".into());
        }
        let census = self.census();
        // Each refused here with why (another carrier, the track, an install, unreachable);
        // the rest in order.
        let mut refused: Vec<SendResult> = Vec::new();
        let mut take: Vec<&Reach> = Vec::new();
        for fp in &to {
            match census.iter().find(|(f, ..)| f == fp) {
                None => refused.push((
                    fp.clone(),
                    Err(
                        "it isn't reporting on the LAN and isn't a machine of the link: try \
                         again once it is online"
                            .into(),
                    ),
                )),
                Some(x) => match self.refusal(fp, &x.2, &r) {
                    Some(why) => refused.push((fp.clone(), Err(why))),
                    None => take.push(x),
                },
            }
        }
        if take.is_empty() {
            return Err(all_refused(&refused));
        }
        let token = self.new_token(&r.manifest.product, version);
        let (first, rest) = if staged && take.len() > 1 {
            (
                vec![take[0]],
                take[1..].iter().map(|x| x.0.clone()).collect(),
            )
        } else {
            (take, Vec::new())
        };
        let sent = self.send_all(&first, &r, &token, when, by);
        let first_ok = sent.first().is_some_and(|s| s.1.is_ok());
        let mut job = Job {
            product: r.manifest.product.clone(),
            version: version.to_owned(),
            when: when.to_owned(),
            token,
            by: by.to_owned(),
            first: None,
            rest: Vec::new(),
            started_ms: now_ms(),
            state: String::new(),
            sent: refused,
        };
        job.sent.extend(sent);
        if rest.is_empty() {
            job.state = "sent".into();
        } else if first_ok {
            job.first = Some(first[0].0.clone());
            job.rest = rest;
            job.state = "first".into();
        } else {
            job.rest = rest;
            job.state = "stopped: the first machine refused it".into();
        }
        let out = job_json(&job);
        self.keep_job(Some(&job));
        *self.job.lock_ok() = Some(job);
        Ok(out)
    }

    /// The staged rollout's next step (every few seconds): the first machine done → the
    /// rest; failed or too long → stopped. How its install goes is what its way says. (The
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
        let (state, version) = census
            .iter()
            .find(|(f, ..)| *f == first)
            .and_then(|(_, _, x)| x.update.clone())
            .unwrap_or_default();
        let mut g = self.job.lock_ok();
        // (Stopped, or another started, meanwhile.)
        let Some(job) = g.as_mut().filter(|j| j.token == token && j.first.is_some()) else {
            return;
        };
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
        }
    }

    /// Machines sent a release on the LAN with no answer in time ([`Via::Unanswered`])
    /// settled by what they report since, either way (their `node/update`): that version
    /// downloading, installing or done counts as taken, its failure as refused; said once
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
        self.unanswered.lock_ok().retain(|fp, (version, since)| {
            let said = census
                .iter()
                .find(|(f, ..)| f == fp)
                .and_then(|(_, _, x)| x.update.clone());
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
    pub(super) fn send_rest(&self, token: &str, census: &[Reach]) {
        let Some((rest, product, version, when, by)) = self
            .job
            .lock_ok()
            .as_ref()
            .filter(|j| j.token == token)
            .map(|j| {
                (
                    j.rest.clone(),
                    j.product.clone(),
                    j.version.clone(),
                    j.when.clone(),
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
                idn_open_protocol::log::log(&format!(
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
            if self.authority.closing() {
                return;
            }
            let sent = self.send_some(some, &r, token, &when, &by);
            self.rest_sent(token, sent, None);
        }
        // (Gone from both ways since: said, not dropped.)
        let gone: Vec<SendResult> = rest
            .iter()
            .filter(|fp| !reach.iter().any(|(f, ..)| f == *fp))
            .map(|fp| (fp.clone(), Err("no longer reachable".to_owned())))
            .collect();
        // Just after a restart a LAN machine isn't listed until it reports again: left
        // waiting (the job still sending, a later tick sends it), not said gone.
        if !gone.is_empty() && self.made.elapsed() < SEEN_WAIT {
            return;
        }
        self.rest_sent(token, gone, Some("sent"));
    }

    /// Results `sent` of rollout `token` kept: each machine moved from `rest` to `sent`,
    /// and the state set to `state` if given; nothing if another rollout took its place.
    pub(super) fn rest_sent(&self, token: &str, sent: Vec<SendResult>, state: Option<&str>) {
        if let Some(job) = self.job.lock_ok().as_mut()
            && job.token == token
        {
            job.rest.retain(|fp| !sent.iter().any(|(f, _)| f == fp));
            job.sent.extend(sent);
            if let Some(s) = state {
                job.state = s.into();
            }
            self.keep_job(Some(&*job));
        }
    }

    /// Stops a staged rollout before the rest are sent.
    pub fn stop(&self) {
        let mut g = self.job.lock_ok();
        if let Some(j) = g.as_mut()
            && j.first.is_some()
        {
            j.first = None;
            j.state = "stopped".into();
            self.keep_job(Some(&*j));
        }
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
