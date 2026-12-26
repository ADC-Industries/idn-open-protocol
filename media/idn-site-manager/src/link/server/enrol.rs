//! Enrolment by token (idn-site-manager.md §SM.4.4): tokens minted, listed and revoked, joins checked against
//! them, machines listed and revoked.

use super::*;
use idn_common::code::Code;

/// What a join's token check found.
enum Redeem {
    /// Enrol it: the token's record, its secret, and the machine's entry taken off the
    /// revoked list (put back if the enrolment is refused); and whether the token had
    /// enrolled it before (its answer lost).
    Go(Box<TokenRecord>, [u8; 32], Option<Vec<u8>>, bool),
    /// A waiting token not decided yet: its record, its secret, and whether this
    /// asking was the first.
    Wait(Box<TokenRecord>, [u8; 32], bool),
}

impl SiteManager {
    /// Mints a token valid for `ttl`, giving the machine `name` (if set) and `tags`
    /// (checked as [`set_tags`](Self::set_tags) checks them: the machine gets them as
    /// it enrols, with no other check on the way). `InvalidInput` for a bad tag or a name
    /// over [`TOKEN_NAME_CHARS`].
    pub fn mint_token(
        &self,
        name: Option<String>,
        tags: BTreeMap<String, String>,
        ttl: Duration,
    ) -> io::Result<(String, TokenRecord)> {
        self.mint(name, tags, ttl, false)
    }

    /// As [`mint_token`](Self::mint_token), for a machine that is not yet trusted: its
    /// join with this token is only a request ([`waiting`](Self::waiting)). It gets no
    /// certificate, is no machine of the site and is sent nothing until an administrator
    /// admits it ([`admit_waiting`](Self::admit_waiting)); it asks again by itself and is enrolled at its
    /// first asking after that. The request must be made before the token runs out; it
    /// then stands for as long as the token's record is kept ([`InboxLimits::tokens_kept`]).
    pub fn mint_token_waiting(
        &self,
        name: Option<String>,
        tags: BTreeMap<String, String>,
        ttl: Duration,
    ) -> io::Result<(String, TokenRecord)> {
        self.mint(name, tags, ttl, true)
    }

    /// The requests made with waiting tokens that nobody has decided yet, newest first:
    /// each token's record, with the machine in `used_by` and its request in `asked`.
    pub fn waiting(&self) -> io::Result<Vec<TokenRecord>> {
        Ok(self
            .tokens()?
            .into_iter()
            .filter(|t| {
                t.used_by.is_some() && t.asked.as_ref().is_some_and(|a| a.decision.is_none())
            })
            .collect())
    }

    /// Admits the machine waiting on token `id`: it is enrolled when it next asks (within
    /// seconds while it runs). Whether there was such a request, undecided.
    pub fn admit_waiting(&self, id: &str) -> io::Result<bool> {
        self.decide_waiting(id, true)
    }

    /// Refuses the machine waiting on token `id`: its next asking is told so, and the
    /// token is spent. Whether there was such a request, undecided.
    pub fn refuse_waiting(&self, id: &str) -> io::Result<bool> {
        self.decide_waiting(id, false)
    }

    fn decide_waiting(&self, id: &str, admit: bool) -> io::Result<bool> {
        let decided = self.0.store.write(|w| {
            let rec: Option<TokenRecord> = w
                .get(TOKENS, id)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            let Some(mut rec) = rec.filter(|r| !r.withdrawn) else {
                return Ok(None);
            };
            match rec.asked.as_mut().filter(|a| a.decision.is_none()) {
                Some(a) if rec.used_by.is_some() => a.decision = Some(admit),
                _ => return Ok(None),
            }
            w.insert(
                TOKENS,
                id,
                serde_json::to_vec(&rec).map_err(err)?.as_slice(),
            )?;
            Ok(Some(rec))
        })?;
        let Some(rec) = decided else {
            return Ok(false);
        };
        self.log(&format!(
            "site manager: the machine waiting on token {id} ({}) was {}",
            rec.used_by.as_deref().unwrap_or(""),
            if admit { "admitted" } else { "refused" }
        ));
        let name = rec.asked.as_ref().map_or("", |a| a.name.as_str());
        self.journal(serde_json::json!({
            "event": "join_waiting_ended", "level": if admit { "info" } else { "warning" },
            "text": format!(
                "{name} waiting to join the site was {}",
                if admit { "admitted" } else { "refused" }
            ),
            "fingerprint": rec.used_by.as_deref().unwrap_or(""), "machine": name, "name": name,
            "token": id, "admitted": admit,
        }));
        Ok(true)
    }

    fn mint(
        &self,
        name: Option<String>,
        tags: BTreeMap<String, String>,
        ttl: Duration,
        waiting: bool,
    ) -> io::Result<(String, TokenRecord)> {
        check_tags(&tags)?;
        if name
            .as_ref()
            .is_some_and(|n| n.chars().count() > TOKEN_NAME_CHARS)
        {
            return Err(idn_common::err::invalid_input(format!(
                "name: {TOKEN_NAME_CHARS} characters at most"
            )));
        }
        let t = Token::new(&self.ca_fingerprint(), self.public_urls())?;
        let now = wire::now_ms();
        let rec = TokenRecord {
            id: t.id_hex(),
            secret: b64(t.secret),
            name: name.filter(|n| !n.trim().is_empty()),
            tags,
            created_ms: now,
            expires_ms: now + ttl.as_millis() as i64,
            used_by: None,
            waiting,
            asked: None,
            withdrawn: false,
            unlinked: false,
        };
        let bytes = serde_json::to_vec(&rec).map_err(err)?;
        self.0
            .store
            .write(|w| w.insert(TOKENS, rec.id.as_str(), bytes.as_slice()))?;
        Ok((t.encode(), rec))
    }

    /// Every token not withdrawn, newest first.
    pub fn tokens(&self) -> io::Result<Vec<TokenRecord>> {
        let mut v: Vec<TokenRecord> = Vec::new();
        self.0.store.read(|r| {
            r.scan(TOKENS, .., false, |_, b| {
                if let Ok(t) = serde_json::from_slice::<TokenRecord>(&b)
                    && !t.withdrawn
                {
                    v.push(t);
                }
                Ok(true)
            })
        })?;
        v.sort_by_key(|t: &TokenRecord| -t.created_ms);
        Ok(v)
    }

    /// Withdraws a token: gone from the list, and remembered until it would have run out, so
    /// that a machine asking with it is told it was taken back ([`Code::CodeRevoked`]) and
    /// not that there is none. Whether there was one.
    pub fn revoke_token(&self, id: &str) -> io::Result<bool> {
        let now = wire::now_ms();
        self.0.store.write(|w| {
            let Some(v) = w.get(TOKENS, id)? else {
                return Ok(false);
            };
            match serde_json::from_slice::<TokenRecord>(&v) {
                Ok(t) if t.withdrawn => return Ok(false),
                Ok(mut t) if t.expires_ms >= now => {
                    t.withdrawn = true;
                    w.insert(TOKENS, id, serde_json::to_vec(&t).map_err(err)?.as_slice())?;
                }
                // (Past its time, or not to be read: nothing to remember.)
                _ => {
                    w.remove(TOKENS, id)?;
                }
            }
            Ok(true)
        })
    }

    /// Drops the tokens that ran out longer than [`InboxLimits::tokens_kept`] ago, used or not
    /// (they were kept for ever, and listed), and those withdrawn as soon as they run out.
    /// The number dropped.
    pub(super) fn prune_tokens(&self) -> io::Result<u64> {
        let now = wire::now_ms();
        let before = now - self.0.cfg.inbox.tokens_kept.as_millis() as i64;
        self.0.store.write(|w| {
            w.retain(TOKENS, |_, b| {
                serde_json::from_slice::<TokenRecord>(b).map_or(true, |t| {
                    t.expires_ms >= if t.withdrawn { now } else { before }
                })
            })
        })
    }

    /// Checks a join against its token and enrols the machine (idn-site-manager.md §SM.4.4).
    /// A token enrols one machine; that machine may ask again with it until it has linked
    /// ([`TokenRecord::unlinked`]). Blocking (the store, and a lock held over it): not on a
    /// runtime's worker.
    pub(super) fn redeem(&self, it: &Item) -> io::Result<Vec<u8>> {
        if it.op != wire::OP_JOIN {
            return Err(Code::BadRequest.io_as(io::ErrorKind::Other, "not a join"));
        }
        let j: serde_json::Value = serde_json::from_slice(&it.payload)
            .map_err(|_| Code::BadRequest.io_as(io::ErrorKind::Other, "bad join"))?;
        let field = |k: &str| j.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let spki = unb64(&field("key"))
            .ok_or_else(|| Code::BadRequest.io_as(io::ErrorKind::Other, "bad key"))?;
        let mac = unb64(&field("mac"))
            .ok_or_else(|| Code::BadRequest.io_as(io::ErrorKind::Other, "bad proof"))?;
        let id = field("token");
        let ca_spki =
            idn_open_protocol::trust::pki::Anchor::new(self.0.authority.ca_der())?.ca_der_spki()?;
        // The token and its proof first, by a plain read: only one who has the token takes
        // the lock that enrolments wait for, and a write. (Joins with made-up tokens queued
        // there held up everyone's.)
        let found = self.0.store.read(|r| r.get(TOKENS, id.as_str()))?;
        proven(&token_of(found.as_deref())?, &mac, &spki, &ca_spki)?;
        // Its record is this enrolment's to make (with the token's tags), not the
        // authority's join event's (`machine_joined`).
        let _enrolling = Enrolling::mark(self, idn_open_protocol::trust::pki::fingerprint(&spki));
        // One new record at a time.
        let _one = self.0.new_records.lock_ok();
        let keep_revoked = self.sidecar().is_some();
        // The token checked and used up in one transaction, committed before the site CA
        // enrols the machine (whose files aren't in it): a commit that fails then has
        // enrolled nothing, and an enrolment refused after gives the token back. One
        // machine per token.
        let fp = idn_open_protocol::trust::pki::fingerprint(&spki);
        let asked_name = idn_authority::Authority::clean_name(&field("name"));
        // The machine's name: its own if set on purpose; else the one the site knows it
        // by already (a token never renames a machine), else the token's, else the one it
        // offers. The token's stays the enrolment's label. (Joined under the token's name,
        // it went by its own from its first hello on: one machine under two names.)
        let own_name = hello_set_name(&j);
        let there = self.machine(&fp).filter(|m| !m.revoked && !m.left);
        let known_as = there
            .as_ref()
            .map(|m| m.name.clone())
            .or_else(|| {
                let on_site = self.0.authority.has_active_certificate(&fp);
                on_site.then(|| crate::machines::name_on_site(&self.0.authority, &fp, None))
            })
            .filter(|n| !n.is_empty());
        // Revoked, denied or left: a token it used before does nothing for it any more.
        let gone = self.gone_from_site(&fp);
        let redeemed = self.0.store.write(|w| {
            let mut rec = token_of(w.get(TOKENS, id.as_str())?.as_deref())?;
            // A waiting token's own machine asks again and again until it is decided:
            // not "used" for it, and not held to the token's life once it has asked.
            let its_own = rec.used_by.as_deref() == Some(fp.as_str());
            let asking_again = rec.waiting && its_own;
            // Enrolled with it, and not linked since: the answer was lost on its way, or a
            // step after the enrolment failed. It gets another. (It was told that its token
            // was used, and stayed out of the site for good.)
            let once_more = !rec.waiting
                && its_own
                && rec.unlinked
                && !gone
                && w.get(sidecar::REVOKED, fp.as_str())?.is_none();
            if rec.used_by.is_some() && !asking_again && !once_more {
                return Err(Code::CodeUsed.io_as(io::ErrorKind::Other, "token already used"));
            }
            if wire::now_ms() > rec.expires_ms && !asking_again && !once_more {
                return Err(Code::CodeExpired.io_as(io::ErrorKind::Other, "token expired"));
            }
            let secret = proven(&rec, &mac, &spki, &ca_spki)?;
            if rec.waiting {
                match rec.asked.as_ref().and_then(|a| a.decision) {
                    // Admitted: enrolled below as with any token.
                    Some(true) => {}
                    Some(false) => {
                        return Err(Code::CodeRevoked.io("an administrator refused this machine"));
                    }
                    None => {
                        if keep_revoked && w.get(sidecar::REVOKED, fp.as_str())?.is_some() {
                            return Err(Code::CodeRevoked
                                .io_as(io::ErrorKind::Other, "this machine was revoked"));
                        }
                        // Its request kept (once): nothing else is made for it.
                        let new = rec.asked.is_none();
                        if new {
                            rec.used_by = Some(fp.clone());
                            rec.asked = Some(Asked {
                                name: rec.name.clone().unwrap_or_else(|| asked_name.clone()),
                                asked_ms: wire::now_ms(),
                                decision: None,
                            });
                            w.insert(
                                TOKENS,
                                id.as_str(),
                                serde_json::to_vec(&rec).map_err(err)?.as_slice(),
                            )?;
                        }
                        return Ok(Redeem::Wait(Box::new(rec), secret, new));
                    }
                }
            }
            // On the application's revoked list (kept for good): the machine would be
            // enrolled and then refused at every link. Refused here instead, the token
            // left unused (nothing of this write is kept).
            if keep_revoked && w.get(sidecar::REVOKED, fp.as_str())?.is_some() {
                return Err(
                    Code::CodeRevoked.io_as(io::ErrorKind::Other, "this machine was revoked")
                );
            }
            rec.used_by = Some(fp.clone());
            rec.unlinked = true;
            w.insert(
                TOKENS,
                id.as_str(),
                serde_json::to_vec(&rec).map_err(err)?.as_slice(),
            )?;
            // Enrolled again after a revoke: no longer on the revoked list (a sidecar's
            // list is the application's, kept for good). Put back if the enrolment is
            // refused.
            let unrevoked = if keep_revoked {
                None
            } else {
                w.remove(sidecar::REVOKED, fp.as_str())?
            };
            Ok(Redeem::Go(Box::new(rec), secret, unrevoked, once_more))
        })?;
        let (rec, unrevoked, once_more) = match redeemed {
            Redeem::Go(rec, secret, unrevoked, again) => ((*rec, secret), unrevoked, again),
            Redeem::Wait(rec, secret, new) => {
                if new {
                    let asked = rec.asked.as_ref().map_or("", |a| a.name.as_str());
                    self.audit(
                        "machine",
                        "",
                        "machine.waiting",
                        serde_json::json!({ "fingerprint": fp, "name": asked,
                            "token": rec.id, "tags": rec.tags }),
                    );
                    // (What a host shows its approval prompt on, without asking the
                    // list of those waiting again and again.)
                    self.journal(serde_json::json!({
                        "event": "join_waiting", "level": "warning",
                        "text": format!("{asked} asks to join the site and waits to be admitted"),
                        "fingerprint": fp, "machine": asked, "name": asked, "token": rec.id,
                        "tags": rec.tags,
                    }));
                    self.log(&format!(
                        "site manager: {asked} asked to join with token {} and waits to be admitted",
                        rec.id
                    ));
                }
                // No certificate, no record of a machine: only the proof that this is
                // the token's site, and that it waits.
                let answer = serde_json::json!({
                    "waiting": true,
                    "mac": b64(token::mac(&secret, "authority", &spki, &ca_spki)),
                    "site": self.site_name(),
                });
                return serde_json::to_vec(&answer).map_err(err);
            }
        };
        // (Its next link looks for its token's mark.)
        if let Some(l) = self.0.unlinked.lock_ok().as_mut() {
            l.insert(fp.clone());
        }
        let name_given = own_name.is_none()
            && (known_as.as_ref().is_some_and(|k| *k != asked_name) || rec.0.name.is_some());
        let name = rec
            .0
            .name
            .clone()
            .or_else(|| own_name.clone())
            .or_else(|| known_as.clone())
            .unwrap_or_else(|| field("name"));
        let (cert, dev) = match self.0.authority.enrol_approved(&spki, &name, "app") {
            Ok(v) => v,
            Err(e) => {
                // The token unused again (only if this join's mark is still on it), and
                // the machine back on the revoked list if it was. Should that fail too,
                // the token stays used: one machine per token holds either way.
                let undone = self.0.store.write(|w| {
                    let mine = w
                        .get(TOKENS, id.as_str())?
                        .and_then(|v| serde_json::from_slice::<TokenRecord>(&v).ok())
                        .filter(|t| t.used_by.as_deref() == Some(fp.as_str()));
                    // (A waiting token stays its machine's: it asks again. So does one
                    // that enrolled it before: never free for another machine.)
                    if let Some(mut t) = mine.filter(|t| !t.waiting && !once_more) {
                        t.used_by = None;
                        t.unlinked = false;
                        w.insert(
                            TOKENS,
                            id.as_str(),
                            serde_json::to_vec(&t).map_err(err)?.as_slice(),
                        )?;
                    }
                    if let Some(v) = &unrevoked {
                        w.insert(sidecar::REVOKED, fp.as_str(), v.as_slice())?;
                    }
                    Ok(())
                });
                if let Err(u) = undone {
                    self.log(&format!(
                        "site manager: token {id} left used after a refused enrolment: {u}"
                    ));
                }
                return Err(e);
            }
        };
        if rec.0.waiting {
            // Enrolled: from here it is a used token as any other (its machine, revoked
            // later, can't enrol itself again with it).
            let spent = self.0.store.write(|w| {
                let t: Option<TokenRecord> = w
                    .get(TOKENS, id.as_str())?
                    .and_then(|v| serde_json::from_slice(&v).ok());
                if let Some(mut t) = t {
                    t.waiting = false;
                    w.insert(
                        TOKENS,
                        id.as_str(),
                        serde_json::to_vec(&t).map_err(err)?.as_slice(),
                    )?;
                }
                Ok(())
            });
            if let Err(e) = spent {
                self.log(&format!(
                    "site manager: token {id} not marked spent after its machine was admitted: {e}"
                ));
            }
        }
        let now = wire::now_ms();
        // (Its join told already: only its answer was lost.)
        let told = once_more && there.is_some();
        // (A known machine's topic stays as made.)
        let topic = match there.map(|m| m.topic).filter(|t| !t.is_empty()) {
            Some(t) => t,
            None => self.unique_topic(&dev.name, &dev.fingerprint)?,
        };
        let m = Machine {
            fingerprint: dev.fingerprint.clone(),
            name: own_name.or(known_as).unwrap_or_else(|| dev.name.clone()),
            topic,
            tags: rec.0.tags.clone(),
            enrolled_ms: now,
            last_seen_ms: now,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        // A machine given tags on the LAN before (§SM.4.5) keeps them when the token gives
        // none; moved into its record in the write that makes it.
        let m = self.0.store.write(move |w| {
            let mut m = m;
            // A machine of the site joining again (a second token, while its record is
            // neither revoked nor left) keeps the tags it has: the token's are added, and
            // win where both have a key. Tags are taken away by a tag change only
            // (`set_tags`).
            let there: Option<Machine> = w
                .get(MACHINES, m.fingerprint.as_str())?
                .and_then(|v| serde_json::from_slice(&v).ok());
            if let Some(old) = there.filter(|o| !o.revoked && !o.left) {
                let mut tags = old.tags;
                tags.append(&mut m.tags);
                m.tags = tags;
            }
            let lan = w
                .remove(LAN_TAGS, m.fingerprint.as_str())?
                .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok());
            if let Some(t) = lan.filter(|_| m.tags.is_empty()) {
                m.tags = t;
            }
            w.insert(
                MACHINES,
                m.fingerprint.as_str(),
                serde_json::to_vec(&m).map_err(err)?.as_slice(),
            )?;
            Ok(m)
        })?;
        self.records_changed();
        self.name_told(&m.fingerprint);
        // The site CA's new device, sent to the store's copy of the folder.
        self.files_changed();
        if !told {
            self.emit(Event::Enrolled(Box::new(m.clone()), "token"));
        }
        self.audit(
            "machine",
            &m.topic,
            "machine.enrol",
            serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name,
                "token": rec.0.id, "tags": m.tags }),
        );
        self.log(&format!(
            "site manager: {} joined with token {}",
            m.name, rec.0.id
        ));
        let answer = serde_json::json!({
            "cert": b64(&cert),
            "crl": b64(self.0.authority.crl_der()),
            "mac": b64(token::mac(&rec.1, "authority", &spki, &ca_spki)),
            "name": m.name,
            // The name is the site's own for the machine (its token's, or the one it knew
            // the machine by), not the one the machine offered: only such a name is the
            // machine's to keep as given by this site.
            "name_given": name_given,
            "tags": m.tags,
            // What the machine calls the site it remembers.
            "site": self.site_name(),
        });
        serde_json::to_vec(&answer).map_err(err)
    }

    pub(super) async fn join(&self, link: &Link) -> io::Result<()> {
        let until = tokio::time::Instant::now() + JOIN_WITHIN;
        let (mut s, mut r) = tokio::time::timeout_at(until, link.accept())
            .await
            .map_err(|_| Code::Timeout.io_as(io::ErrorKind::Other, "no join in time"))??;
        // Read through a cap: the link is not authenticated yet, and a join (a token, a
        // name, a key and its proof) is small.
        let mut capped = tokio::io::AsyncReadExt::take(&mut r, MAX_JOIN_ITEM);
        let it = tokio::time::timeout_at(until, wire::read_item(&mut capped))
            .await
            .map_err(|_| Code::Timeout.io_as(io::ErrorKind::Other, "no join in time"))??;
        // (Off the runtime's workers: with a database that gives no answer, the joins that
        // waited for each other held every worker up.)
        let redeemed = sidecar::blocking(self, move |sm| {
            Ok(sm.redeem(&it).map_err(|e| {
                let by_itself = !join_refused(&e) && sm.asks_by_itself(&it);
                (e, by_itself)
            }))
        })
        .await
        .unwrap_or_else(|e| Err((e, true)));
        match redeemed {
            Ok(answer) => wire::write_answer(&mut s, wire::ST_OK, &answer).await,
            // A failure here, no refusal: a machine that waits takes any refusal as the end
            // of its asking, and no answer as a reason to ask again.
            Err((e, true)) => Err(e),
            Err((e, false)) => {
                let e = if join_refused(&e) {
                    e
                } else {
                    idn_common::code::said_as(&e, format!("{e}; try again with the same token"))
                };
                self.say_join(&format!("join refused: {e}"));
                let said = idn_common::code::Refusal::from(&e).wire();
                wire::write_answer(&mut s, wire::ST_REFUSED, &said).await
            }
        }
    }

    /// A join that came to nothing, in the log: anyone can send them, so a few seconds apart
    /// at least, with how many there were.
    pub(super) fn say_join(&self, what: &str) {
        static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> = std::sync::Mutex::new(
            idn_open_protocol::log::Throttle::new(Duration::from_secs(5)),
        );
        SAID.lock_ok().log(
            &named_line(
                self.0.cfg.log_name.as_deref(),
                &format!("site manager: {what}"),
            ),
            "joins not done",
        );
    }

    /// Whether the machine that sent the join `it` asks again by itself: its token is one
    /// that waits (or waited) to be admitted, or can't be read now.
    fn asks_by_itself(&self, it: &Item) -> bool {
        let j: serde_json::Value = serde_json::from_slice(&it.payload).unwrap_or_default();
        let id = j["token"].as_str().unwrap_or("");
        match self.0.store.read(|r| r.get(TOKENS, id)) {
            Ok(v) => v
                .and_then(|v| serde_json::from_slice::<TokenRecord>(&v).ok())
                .is_some_and(|t| t.asked.is_some()),
            Err(_) => true,
        }
    }

    /// The machine `fp` is admitted at its link: the token it was enrolled with has done its
    /// work and enrols it no more ([`TokenRecord::unlinked`]). Called before the link's hello
    /// is answered. Blocking. A store that doesn't take it is said; its next link tries again.
    pub(super) fn token_done(&self, fp: &str) {
        let mut unlinked = self.0.unlinked.lock_ok();
        if let Err(e) = self.token_done_in(&mut unlinked, fp) {
            self.log(&format!("site manager: the token {fp} joined with: {e}"));
        }
    }

    fn token_done_in(
        &self,
        unlinked: &mut Option<std::collections::HashSet<String>>,
        fp: &str,
    ) -> io::Result<()> {
        let known = match unlinked {
            Some(known) => known,
            None => {
                let of = |t: TokenRecord| t.used_by.filter(|_| t.unlinked);
                unlinked.insert(self.tokens()?.into_iter().filter_map(of).collect())
            }
        };
        if !known.contains(fp) {
            return Ok(());
        }
        self.0.store.write(|w| {
            let mut done = Vec::new();
            w.scan(TOKENS, .., false, |id, b| {
                if let Ok(t) = serde_json::from_slice::<TokenRecord>(&b)
                    && t.unlinked
                    && t.used_by.as_deref() == Some(fp)
                {
                    done.push((id, t));
                }
                Ok(true)
            })?;
            for (id, mut t) in done {
                t.unlinked = false;
                // (Should its mark as spent have failed after it was admitted.)
                t.waiting = false;
                w.insert(
                    TOKENS,
                    id.as_str(),
                    serde_json::to_vec(&t).map_err(err)?.as_slice(),
                )?;
            }
            Ok(())
        })?;
        known.remove(fp);
        Ok(())
    }

    /// A machine that joined by code or approval (the site's trust connection, §SM.4.1):
    /// `joined` told with `method` and audited `machine.join`. No record is made for it
    /// here: a record is the link's, made when the machine first connects over the link
    /// ([`record_at_link`](Self::record_at_link)), so a machine only on the LAN has none (and no
    /// `link` in the machine list). Nothing when it is enrolling by token now (that makes
    /// its own) or has a record already; one marked revoked or left (the machine cleared
    /// and joined again) is taken back, and off the revoked list: the site CA let it in
    /// again (§SM.4.5). One approved again while its record is active is told as joined too,
    /// but not the approval a token's join (told by itself) made a moment ago.
    pub(crate) fn machine_joined(&self, fp: &str, name: &str, method: &'static str) {
        if !sidecar::fingerprint_ok(fp) || self.0.enrolling.lock_ok().contains(fp) {
            return;
        }
        // One record change at a time (a first link making it meanwhile).
        let _one = self.0.new_records.lock_ok();
        let keep_revoked = self.sidecar().is_some();
        let now = wire::now_ms();
        let made = self.0.store.write(|w| {
            let there: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            if !keep_revoked {
                w.remove(sidecar::REVOKED, fp)?;
            }
            let m = match there {
                Some(m) if !m.revoked && !m.left => {
                    return Ok(if now - m.enrolled_ms < TOKEN_JOIN_TOLD_MS {
                        Rejoined::Told
                    } else {
                        Rejoined::Already
                    });
                }
                // Back after a revoke cleared, or after leaving: its topic and tags kept.
                Some(mut m) => {
                    m.revoked = false;
                    m.left = false;
                    m.name = name.to_owned();
                    m.enrolled_ms = now;
                    m
                }
                None => return Ok(Rejoined::NoRecord),
            };
            w.insert(
                MACHINES,
                fp,
                serde_json::to_vec(&m).map_err(err)?.as_slice(),
            )?;
            Ok(Rejoined::TakenBack(Box::new(m)))
        });
        let m = match made {
            Ok(Rejoined::TakenBack(m)) => *m,
            Ok(Rejoined::Told) => return,
            Ok(Rejoined::Already) => {
                // (By the name it has here: approved again doesn't rename it.)
                let name = self.name_of(fp).unwrap_or_else(|| name.to_owned());
                self.journal_joined(fp, &name, self.topic_of(fp), method);
                return;
            }
            Ok(Rejoined::NoRecord) => {
                // Told as a join with a record would be, its topic the one it has, else the
                // one the site's broker gives a machine by its name.
                let topic = self
                    .topic_of(fp)
                    .or_else(|| idn_mqtt::topic::machine_level(name));
                self.journal_joined(fp, name, topic.clone(), method);
                self.audit(
                    "machine",
                    topic.as_deref().unwrap_or(""),
                    "machine.join",
                    serde_json::json!({ "fingerprint": fp, "name": name, "method": method }),
                );
                return;
            }
            Err(e) => {
                self.log(&format!("site manager: {name}'s record: {e}"));
                return;
            }
        };
        self.records_changed();
        self.files_changed();
        self.emit(Event::Enrolled(Box::new(m.clone()), method));
        self.audit(
            "machine",
            &m.topic,
            "machine.join",
            serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name,
                "method": method }),
        );
    }

    /// `joined` of the machine `fp`, whose record says nothing new, into the journal.
    fn journal_joined(&self, fp: &str, name: &str, topic: Option<String>, method: &str) {
        let mut ev = crate::journal::machine_event("joined", fp, name, topic.as_deref());
        ev["method"] = method.into();
        ev["kind"] = self.device_kind(fp).into();
        self.journal(ev);
    }

    /// The machine `fp`'s kind (`output`, `input` or `app`), as the site CA enrolled it.
    pub(super) fn device_kind(&self, fp: &str) -> Option<String> {
        self.0
            .authority
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == fp)
            .map(|d| d.kind)
    }

    /// The record of machine `fp` when it has none: made at its first link if the site
    /// CA enrolled it (on the LAN, by code or approval:
    /// `first_link_record`), else recovered as after a restore (sidecar §SC.6,
    /// [`recover_machine`](Self::recover_machine)).
    pub(crate) fn record_at_link(&self, fp: &str, hello: &serde_json::Value) -> Option<Machine> {
        let m = match self
            .0
            .authority
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == fp)
        {
            Some(dev) => self.first_link_record(dev, hello),
            None => self.recover_machine(fp, hello),
        };
        if m.is_some() {
            self.name_told(fp);
        }
        m
    }

    /// The record of a machine the site CA enrolled on the LAN (code or approval), made
    /// when it first connects over the link: the name it joined under (the site's, maybe
    /// the administrator's at approval; its hello's only if that is empty: a name set on
    /// the machine since it started is in its join, not yet in its hello), the tags it was
    /// given on the LAN (moved out of [`LAN_TAGS`]; else none), a topic of its own;
    /// `linked` journalled and audited `machine.linked`. `None` when it is revoked.
    fn first_link_record(
        &self,
        dev: idn_authority::EnrolledDevice,
        hello: &serde_json::Value,
    ) -> Option<Machine> {
        let fp = dev.fingerprint.as_str();
        // (The revoked list is checked in the record's write below.)
        if dev.revoked || self.0.authority.is_denied(fp) {
            return None;
        }
        let _one = self.0.new_records.lock_ok();
        if let Some(m) = self.machine(fp) {
            return Some(m); // another link made it a moment ago
        }
        let name = Some(dev.name.trim().to_owned())
            .filter(|n| !n.is_empty())
            .or_else(|| hello_name(hello))
            .unwrap_or_default();
        let topic = match self.unique_topic(&name, fp) {
            Ok(t) => t,
            Err(e) => {
                self.log(&format!("site manager: {name}'s record: {e}"));
                return None;
            }
        };
        let now = wire::now_ms();
        let m = Machine {
            fingerprint: fp.to_owned(),
            topic,
            name,
            tags: BTreeMap::new(),
            enrolled_ms: now,
            last_seen_ms: now,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        let written = self.0.store.write(|w| {
            if w.get(sidecar::REVOKED, fp)?.is_some() {
                return Ok(None);
            }
            if let Some(there) = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice::<Machine>(&v).ok())
            {
                return Ok(Some((there, false)));
            }
            // The tags it was given on the LAN go into its record, in this write (§SM.4.5).
            let mut made = m.clone();
            if let Some(t) = w
                .remove(LAN_TAGS, fp)?
                .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
            {
                made.tags = t;
            }
            w.insert(
                MACHINES,
                fp,
                serde_json::to_vec(&made).map_err(err)?.as_slice(),
            )?;
            Ok(Some((made, true)))
        });
        let m = match written {
            Ok(Some((got, false))) => return Some(got),
            Ok(Some((made, true))) => made,
            Ok(None) => return None,
            Err(e) => {
                self.log(&format!("site manager: {}'s record: {e}", m.name));
                return None;
            }
        };
        self.records_changed();
        self.files_changed();
        let detail = serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name });
        self.audit("machine", &m.topic, "machine.linked", detail.clone());
        let mut ev = detail;
        ev["event"] = "linked".into();
        ev["machine"] = m.topic.clone().into();
        self.journal(ev);
        self.log(&format!(
            "site manager: {} (joined on the LAN) connected over the link for the first time",
            m.name
        ));
        Some(m)
    }

    /// A machine revoked elsewhere in the Site Manager (the LAN API, the console): as a
    /// revoke on this API, on the revoked list and its record marked in one write, its
    /// link closed; `revoked` told when it has a record not marked before, or (a machine
    /// only on the LAN) none and wasn't listed yet. (The audit is the revoking API's.)
    pub(crate) fn machine_revoked(&self, fp: &str) {
        if !sidecar::fingerprint_ok(fp) {
            return;
        }
        let rec = serde_json::to_vec(&serde_json::json!({ "at_ms": wire::now_ms(),
            "by": "site", "source": "lan" }))
        .unwrap_or_default();
        let marked = self.0.store.write(|w| {
            // What waits to go down to it goes with it.
            Self::drop_down_in(w, fp)?;
            let newly_listed = w.get(sidecar::REVOKED, fp)?.is_none();
            if newly_listed {
                w.insert(sidecar::REVOKED, fp, rec.as_slice())?;
            }
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) if !m.revoked => {
                    m.revoked = true;
                    w.insert(
                        MACHINES,
                        fp,
                        serde_json::to_vec(&m).map_err(err)?.as_slice(),
                    )?;
                    Ok(true)
                }
                Some(_) => Ok(false),
                // A machine only on the LAN (no record): told once, as it is listed.
                None => Ok(newly_listed),
            }
        });
        if matches!(marked, Ok(true)) {
            self.records_changed();
        }
        if let Some((l, _, _)) = self.0.online.lock_ok().remove(fp) {
            l.close("revoked");
        }
        self.0.journal.gone(fp);
        self.drop_left_by(&[fp.to_owned()]);
        match marked {
            Ok(true) => self.emit(Event::Revoked(fp.to_owned())),
            Ok(false) => {}
            Err(e) => self.log(&format!("site manager: revoking {fp}: {e}")),
        }
    }

    /// A machine that left the site (its Node's `leave`, told by the site CA): its record
    /// marked left, its link closed and refused until it joins again (then
    /// [`machine_joined`](Self::machine_joined) takes the record back, with a `joined`
    /// event). Nothing when it has no record.
    pub(crate) fn machine_left(&self, fp: &str) {
        let marked = match self.update_machine(fp, |m| m.left = true) {
            Ok(m) => m,
            Err(e) => {
                self.log(&format!("site manager: {fp} left: {e}"));
                None
            }
        };
        if let Some((l, _, _)) = self.0.online.lock_ok().remove(fp) {
            // (Closed a moment later: when it was the machine's own leave, asked on this
            // link, its answer goes out first, and the machine knows it was told.)
            let later = l.clone();
            let spawned = std::thread::Builder::new()
                .name("idn-sm-left".into())
                .spawn(move || {
                    std::thread::sleep(LEFT_CLOSE_AFTER);
                    later.close("left the site");
                });
            if spawned.is_err() {
                l.close("left the site");
            }
        }
        self.0.journal.gone(fp);
        if let Some(m) = marked {
            self.publish_status(fp);
            self.audit(
                "machine",
                &m.topic,
                "machine.left",
                serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name }),
            );
        }
    }

    /// A machine whose join was withdrawn after its approval (§E.10.4: it declined the
    /// certificate). Its approval may have taken a record back that was left or revoked
    /// ([`machine_joined`](Self::machine_joined)); with no other certificate of the site
    /// still active it is not on the site, so an active record is marked left again
    /// ([`machine_left`](Self::machine_left)). One with another active certificate (it
    /// joined again beside one it still holds) is left as it is.
    pub(crate) fn machine_withdrawn(&self, fp: &str) {
        if self.0.authority.has_active_certificate(fp) {
            return;
        }
        if self.machine(fp).is_some_and(|m| !m.left && !m.revoked) {
            self.machine_left(fp);
        }
    }

    /// The site's name as machines show it: the name the site is announced by on the LAN
    /// (this machine's name), so a machine joined by token shows the name it would show
    /// on finding the site there. A sidecar, never on a LAN (its machine's name is a
    /// container's): the host of its first public address, else this machine's name.
    pub fn site_name(&self) -> String {
        if self.sidecar().is_none() {
            return idn_open_protocol::discovery::hostname();
        }
        self.public_urls()
            .iter()
            .find_map(|u| {
                let rest = u.split_once("://").map_or(u.as_str(), |(_, r)| r);
                let host = rest.split(['/', '?']).next().unwrap_or("");
                // (An IPv6 address keeps its brackets; a port goes.)
                let host = match host.rfind(':') {
                    Some(i) if !host[i..].contains(']') => &host[..i],
                    _ => host,
                };
                (!host.is_empty()).then(|| host.to_owned())
            })
            .unwrap_or_else(idn_open_protocol::discovery::hostname)
    }

    /// A machine's topic (`idn/<topic>/…`), if it was given one
    /// ([`Topics`](crate::topics::Topics)).
    pub(crate) fn topic_of(&self, fp: &str) -> Option<String> {
        self.0.topics.level_of(fp)
    }

    /// What the link knows of each machine with a record (idn-site-manager.md §SM.7): its
    /// record, whether it is connected now, its version and `compat`, the `to/` items
    /// waiting for it, and its latest `health/`, `node/…` and `sql/…` values (kept retained on the broker, `idn/<machine>/v/…`),
    /// by fingerprint. The Site Manager's machine list joins it with the trust
    /// connection's side.
    pub fn link_sides(&self) -> crate::machines::LinkSides {
        // Built at most once a second: what a panel waiting for changes asks for several
        // times a second, and every list request, share it. A record changed since it was
        // built (new tags, a revoke) builds it again at once.
        let generation = self
            .0
            .records_gen
            .load(std::sync::atomic::Ordering::Acquire);
        if let Some((at, built_at, sides)) = &*self.0.sides.lock_ok()
            && *built_at == generation
            && at.elapsed() < std::time::Duration::from_secs(1)
        {
            return sides.clone();
        }
        let sides = match self.machines() {
            Ok(machines) => self.build_link_sides(&machines),
            Err(_) => return self.last_link_sides(),
        };
        *self.0.sides.lock_ok() = Some((std::time::Instant::now(), generation, sides.clone()));
        sides
    }

    /// The machines' records (or their LAN tags) were just changed: the next machine list
    /// is built from them, not from a copy made before.
    pub(super) fn records_changed(&self) {
        self.0
            .records_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// [`link_sides`](Self::link_sides) while the records can't be read: as last built, each
    /// machine connected or not as it is now. (Every machine was gone from the lists while
    /// the database was away.)
    fn last_link_sides(&self) -> crate::machines::LinkSides {
        let last = self.0.sides.lock_ok().as_ref().map(|(_, _, s)| s.clone());
        let mut sides = last.unwrap_or_default();
        let online = self.0.online.lock_ok();
        for (fp, side) in &mut sides {
            let now = online.get(fp).map(|(_, o, _)| o);
            side.online = now.is_some();
            side.record["online"] = serde_json::to_value(now).unwrap_or_default();
        }
        sides
    }

    fn build_link_sides(&self, machines: &[Machine]) -> crate::machines::LinkSides {
        let by_topic: HashMap<&str, &str> = machines
            .iter()
            .filter(|m| !m.topic.is_empty())
            .map(|m| (m.topic.as_str(), m.fingerprint.as_str()))
            .collect();
        let mut values: HashMap<String, BTreeMap<String, serde_json::Value>> = HashMap::new();
        // Each machine's own range of the retained table, in one read: not every
        // device's values on the site.
        let prefixes: Vec<String> = by_topic
            .keys()
            .flat_map(|t| super::LISTED_VALUES.map(|p| idn_mqtt::topic::value(t, p)))
            .collect();
        {
            for msg in self.0.broker.retained_under(&prefixes) {
                let Some((topic, point)) = idn_mqtt::topic::value_of(&msg.topic) else {
                    continue;
                };
                let Some(fp) = by_topic.get(topic) else {
                    continue;
                };
                let v = serde_json::from_slice(&msg.payload).unwrap_or(serde_json::Value::Null);
                values
                    .entry((*fp).to_owned())
                    .or_default()
                    .insert(point.to_owned(), v);
            }
        }
        let waiting = self.waiting_down_all(machines.iter().map(|m| m.fingerprint.as_str()));
        machines
            .iter()
            .map(|m| {
                let side = crate::machines::LinkSide {
                    record: serde_json::to_value(m).unwrap_or_default(),
                    online: m.online.is_some(),
                    version: m.version.clone(),
                    compat: compat::compat_json(&m.version),
                    values: values.remove(&m.fingerprint).unwrap_or_default(),
                    down_waiting: waiting.get(&m.fingerprint).copied().unwrap_or(0),
                    over_limits: self.0.limits.over(&m.fingerprint),
                };
                (m.fingerprint.clone(), side)
            })
            .collect()
    }

    /// Every machine, with whether it is connected now.
    pub fn machines(&self) -> io::Result<Vec<Machine>> {
        let mut v: Vec<Machine> = Vec::new();
        self.0.store.read(|r| {
            r.scan(MACHINES, .., false, |_, b| {
                if let Ok(m) = serde_json::from_slice::<Machine>(&b) {
                    v.push(m);
                }
                Ok(true)
            })
        })?;
        let online = self.0.online.lock_ok();
        let mut v: Vec<Machine> = v
            .into_iter()
            .map(|mut m| {
                m.online = online.get(&m.fingerprint).map(|(_, o, _)| o.clone());
                m
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    /// Machine `fp`'s record, to show or fill in: `None` also when it can't be read now.
    /// What would be lost or refused for a machine that is gone asks
    /// [`find_machine`](Self::find_machine).
    pub(super) fn machine(&self, fp: &str) -> Option<Machine> {
        self.find_machine(fp).ok().flatten()
    }

    /// Machine `fp`'s record; `Ok(None)`: there is none. `Err`: the store can't be read
    /// now, or (`InvalidData`) the record is damaged.
    pub(super) fn find_machine(&self, fp: &str) -> io::Result<Option<Machine>> {
        self.0
            .store
            .read(|r| r.get(MACHINES, fp))?
            .map(|v| {
                serde_json::from_slice(&v).map_err(|e| {
                    idn_common::err::invalid_data(format!("machine {fp}'s record is damaged: {e}"))
                })
            })
            .transpose()
    }

    /// Machine `fp`'s record with whether it is connected now, read by its key (not every
    /// record read to find one).
    pub(crate) fn machine_now(&self, fp: &str) -> Option<Machine> {
        let mut m = self.machine(fp)?;
        m.online = self.0.online.lock_ok().get(fp).map(|(_, o, _)| o.clone());
        Some(m)
    }

    /// Changes a machine's record in one write (read in it): a record read, then put back
    /// after a wait on the network, undid a revoke made meanwhile.
    /// `None`: no such machine.
    pub(super) fn update_machine(
        &self,
        fp: &str,
        change: impl FnOnce(&mut Machine),
    ) -> io::Result<Option<Machine>> {
        let r = self.0.store.write(|w| {
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) => {
                    change(&mut m);
                    w.insert(
                        MACHINES,
                        fp,
                        serde_json::to_vec(&m).map_err(err)?.as_slice(),
                    )?;
                    Ok(Some(m))
                }
                None => Ok(None),
            }
        });
        if matches!(r, Ok(Some(_))) {
            self.records_changed();
        }
        r
    }

    /// Gives a machine new tags (`plant=PD`, …): its status says them at once, settings
    /// pushed by tag follow them, and what it sends from now on carries them; items already
    /// waiting keep the tags they arrived with (idn-site-manager.md §SM.6.2).
    pub async fn set_tags(&self, fp: &str, tags: BTreeMap<String, String>) -> io::Result<()> {
        check_tags(&tags)?;
        // The record's commit and the status published off the runtime's workers.
        let f = fp.to_owned();
        sidecar::blocking(self, move |sm| {
            sm.put_tags(&f, &tags)?;
            sm.publish_status(&f);
            Ok(())
        })
        .await?;
        self.push_machine_settings(fp).await;
        Ok(())
    }

    /// Keeps machine `fp`'s tags where they live (§SM.4.5): on its link record when it has
    /// one, else, for a machine of the site on the LAN only (the site CA's, not revoked),
    /// in [`LAN_TAGS`] until its record is made. Any machine of the machine list can be
    /// tagged, not only one that has been on the link (400 "no such machine"
    /// for one on the LAN). One write, the record looked for in it: a record its first
    /// link made a moment ago takes them, not the table it was just moved out of.
    /// `NotFound` "no such machine" for any other fingerprint.
    fn put_tags(&self, fp: &str, tags: &BTreeMap<String, String>) -> io::Result<()> {
        let on_lan = self
            .0
            .authority
            .devices()
            .iter()
            .any(|d| d.fingerprint == fp && !d.revoked);
        let lan_bytes = serde_json::to_vec(tags).map_err(err)?;
        let kept = self.0.store.write(|w| {
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) => {
                    m.tags = tags.clone();
                    w.insert(
                        MACHINES,
                        fp,
                        serde_json::to_vec(&m).map_err(err)?.as_slice(),
                    )?;
                    w.remove(LAN_TAGS, fp)?;
                    Ok(true)
                }
                None if on_lan => {
                    if tags.is_empty() {
                        w.remove(LAN_TAGS, fp)?;
                    } else {
                        w.insert(LAN_TAGS, fp, lan_bytes.as_slice())?;
                    }
                    Ok(true)
                }
                None => Ok(false),
            }
        })?;
        if kept {
            // Every machine list from now on says them, not one built before.
            self.records_changed();
            Ok(())
        } else {
            // (A 404, as a pin of no such machine is: the request itself was well formed.)
            Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"))
        }
    }

    /// The tags of each machine on the LAN only that was given some (§SM.4.5), by
    /// fingerprint ([`crate::machines::lan_tags`]).
    pub(crate) fn lan_tags(&self) -> crate::machines::LanTags {
        crate::machines::lan_tags(&self.0.store, self.0.cfg.log_name.as_deref())
    }

    /// Machine `fp`'s record follows its name as its Node reports it on the LAN (a rename
    /// on its panel, `name` as `report` says it): once it no longer reports, its record's
    /// name is what names it (the machine list, its events, `crate::machines::name_now`),
    /// and that was the name from its last hello, from before the rename (one
    /// machine showed as "machine r" and "R"). Made safe as a hello's name; its topic stays
    /// as made (§SM.4.5). Nothing without a record or when the names agree.
    pub(crate) fn follow_name(&self, fp: &str, name: &str) {
        let Some(name) = hello_name(&serde_json::json!({ "name": name })) else {
            return;
        };
        if self.machine(fp).is_none_or(|m| m.name == name) {
            return;
        }
        match self.update_machine(fp, |m| m.name = name.clone()) {
            Ok(Some(_)) => {
                self.publish_status(fp);
                self.name_told(fp);
            }
            Ok(None) => {}
            Err(e) => self.log(&format!("site manager: {name} (renamed)'s record: {e}")),
        }
    }

    /// Machine `fp` has another name now: `name_taken` told when another machine of the site
    /// has that name already, and over when it next takes one of its own. (Names are the
    /// machines' own: whoever goes by one is told that it doesn't say which any more.)
    pub(super) fn name_told(&self, fp: &str) {
        let Ok(all) = self.machines() else {
            return;
        };
        let Some(m) = all.iter().find(|m| m.fingerprint == fp) else {
            return;
        };
        let other = all
            .iter()
            .find(|o| !o.revoked && o.fingerprint != fp && o.name == m.name);
        let mut ev = serde_json::json!({
            "event": "name_taken", "fingerprint": fp, "machine": m.topic, "name": m.name,
        });
        match other {
            Some(o) => {
                ev["level"] = "warning".into();
                ev["text"] = format!("{}: another machine has this name already", m.name).into();
                ev["other"] = o.fingerprint.clone().into();
            }
            None => {
                ev["level"] = "ok".into();
                ev["text"] = format!("{}: has a name of its own", m.name).into();
                ev["over"] = true.into();
            }
        }
        self.0.journal.outage(ev);
    }

    /// Machine `fp`'s values (one item's): its record follows the name it holds as
    /// `node/name` (its Node's name as it reports it, sent on the link), as
    /// [`Self::follow_name`]: a machine on the link alone renamed shows its new name at once.
    pub(crate) fn note_name(&self, fp: &str, vals: &[idn_link::Value]) {
        if let Some(name) = vals
            .iter()
            .rev()
            .find(|v| v.name == "node/name")
            .and_then(|v| v.value.as_str())
            .filter(|n| !n.trim().is_empty())
        {
            self.follow_name(fp, name);
        }
    }

    /// Revokes a machine the site CA knows: as `POST /api/machines/{fp}/revoke` (its
    /// certificate refused from now on, on the revoked list, its record marked, its link
    /// closed at once).
    pub fn revoke(&self, fp: &str) -> io::Result<()> {
        match self.0.authority.revoke(fp) {
            Ok(()) => {}
            // (Nothing active there: it is on the LAN's lists no more, or was revoked by a try
            // that couldn't be saved. The rest is done all the same: a second try ended here.)
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.revoke_fingerprints(&[fp.to_owned()], "site", "api")?;
        // The site CA's list of revoked devices, sent to the store's copy of the folder.
        self.files_changed();
        Ok(())
    }
}

/// A machine enrolling by token, marked for as long as its enrolment runs.
struct Enrolling<'a>(&'a SiteManager, String);

impl<'a> Enrolling<'a> {
    fn mark(sm: &'a SiteManager, fp: String) -> Enrolling<'a> {
        sm.0.enrolling.lock_ok().insert(fp.clone());
        Enrolling(sm, fp)
    }
}

impl Drop for Enrolling<'_> {
    fn drop(&mut self) {
        self.0.0.enrolling.lock_ok().remove(&self.1);
    }
}

/// How long after a machine's record was made an approval of it counts as the join by token
/// that made it.
const TOKEN_JOIN_TOLD_MS: i64 = 60_000;

/// What a LAN join found at the link.
enum Rejoined {
    /// A record there, in use: approved again.
    Already,
    /// A record there that a join by token made a moment ago: that join is told.
    Told,
    /// A record revoked or left before, taken back.
    TakenBack(Box<Machine>),
    /// None: the machine is on the LAN only (until it connects over the link).
    NoRecord,
}

/// The machine's own name as its hello gives it (its Node's set name, else the
/// computer's), made safe for a record: control characters dropped, at most 64
/// characters; `None` when it gives none.
pub(crate) fn hello_name(hello: &serde_json::Value) -> Option<String> {
    hello
        .get("name")
        .and_then(|n| n.as_str())
        .map(|n| {
            n.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        })
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
}

/// The machine's IDN version as its hello gives it, made safe as its name is
/// ([`hello_name`]): at most 64 characters, no control characters; empty when it gives none.
pub(crate) fn hello_version(hello: &serde_json::Value) -> String {
    let v = hello["version"].as_str().unwrap_or("").trim().chars();
    v.filter(|c| !c.is_control()).take(64).collect()
}

/// The name a hello or a join gives that was set on purpose ([`hello_name`]): `None` for
/// the machine's default (`name_default`: the computer's), which never takes the place of
/// the name the site knows it by.
pub(crate) fn hello_set_name(hello: &serde_json::Value) -> Option<String> {
    hello_name(hello).filter(|_| hello["name_default"] != true)
}

/// A tag's key or value as the site takes it (§SM.6.2): letters, digits, `-`, `_` and
/// `.`, 64 at most. The one rule (the API's and a recovery's).
pub(super) fn tag_ok(x: &str) -> bool {
    !x.is_empty()
        && x.len() <= 64
        && x.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// What a join with a token this site doesn't have is told, one it withdrew included.
const UNKNOWN_TOKEN: &str = "unknown token (withdrawn?)";

/// The longest name a token gives its machine (as a machine's own name, `hello_name`).
pub const TOKEN_NAME_CHARS: usize = 64;

/// A machine's tags as the site takes them ([`tag_ok`]). `InvalidInput` otherwise.
fn check_tags(tags: &BTreeMap<String, String>) -> io::Result<()> {
    if tags.iter().all(|(k, v)| tag_ok(k) && tag_ok(v)) {
        Ok(())
    } else {
        Err(idn_common::err::invalid_input(
            "a tag's key and value: letters, digits, -, _ and . (64 at most)",
        ))
    }
}

/// The token whose record is `kept`: unknown when there is none, or it was withdrawn (as one
/// never made once its time is over).
fn token_of(kept: Option<&[u8]>) -> io::Result<TokenRecord> {
    let rec = kept
        .and_then(|v| serde_json::from_slice::<TokenRecord>(v).ok())
        .filter(|r| !r.withdrawn || r.expires_ms >= wire::now_ms())
        .ok_or_else(|| Code::NotFound.io_as(io::ErrorKind::Other, UNKNOWN_TOKEN))?;
    if rec.withdrawn {
        return Err(Code::CodeRevoked.io_as(io::ErrorKind::Other, UNKNOWN_TOKEN));
    }
    Ok(rec)
}

/// The secret of the token `rec`, once `mac` proves that the machine with the key `spki` has
/// it.
fn proven(rec: &TokenRecord, mac: &[u8], spki: &[u8], ca_spki: &[u8]) -> io::Result<[u8; 32]> {
    let secret: [u8; 32] = unb64(&rec.secret)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| err("token damaged"))?;
    if !token::same(mac, &token::mac(&secret, "device", spki, ca_spki)) {
        return Err(Code::CodeWrong.io_as(io::ErrorKind::Other, "the token's proof didn't match"));
    }
    Ok(secret)
}

/// Whether `e` is the site's answer to a join (this token, machine or request won't do); else
/// something failed here, and the same join may do later.
fn join_refused(e: &io::Error) -> bool {
    matches!(
        idn_common::code::code_of(e),
        Code::BadRequest
            | Code::NotAllowed
            | Code::NotFound
            | Code::CodeWrong
            | Code::CodeUsed
            | Code::CodeExpired
            | Code::CodeRevoked
    )
}

/// The most bytes a join item may take on the wire (header included), read before the
/// machine has proved anything.
const MAX_JOIN_ITEM: u64 = 64 << 10;
/// Joins at once, in all and from one address ([`idn_web::shares`]): each holds a connection,
/// from anyone who reaches the door or the link's HTTP port.
pub(super) const JOINS: usize = 128;
pub(super) const JOINS_PER_ADDRESS: usize = 16;
/// How long a join may take to send its item, its stream included.
const JOIN_WITHIN: Duration = Duration::from_secs(10);
/// How long after a machine left the site its link is closed (its answer sent first).
const LEFT_CLOSE_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::code_of;

    /// A join as a machine with the key `mk` sends it, holding the token `t`.
    fn join(sm: &SiteManager, t: &Token, mk: &idn_open_protocol::trust::pki::KeyFile) -> Item {
        join_as(sm, t, mk, "booth", false)
    }

    /// As [`join`], offering the name `name`, only the machine's default or not.
    fn join_as(
        sm: &SiteManager,
        t: &Token,
        mk: &idn_open_protocol::trust::pki::KeyFile,
        name: &str,
        default: bool,
    ) -> Item {
        let ca = idn_open_protocol::trust::pki::Anchor::new(sm.0.authority.ca_der())
            .and_then(|a| a.ca_der_spki())
            .unwrap();
        let body = serde_json::json!({
            "token": t.id_hex(), "name": name, "name_default": default,
            "key": b64(mk.spki()),
            "mac": b64(t.mac("device", &mk.spki(), &ca)),
        });
        Item::new(wire::OP_JOIN, "idn.join", body.to_string().into_bytes())
    }

    async fn started(dir: &std::path::Path) -> SiteManager {
        SiteManager::start(Config {
            data_dir: dir.to_owned(),
            listen: Listen {
                public_urls: vec!["wss://site.example.com/idn/link".into()],
                ..Default::default()
            },
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap()
    }

    /// A machine keeps the name it joined by: another token doesn't rename it, nor does the
    /// default name it offers; a name set on it does. Its topic stays as made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_token_doesnt_rename_a_known_machine() {
        let d = idn_common::testing::TempDir::new("idn-sm-join-names");
        let sm = started(d.path()).await;
        let token = |name: Option<&str>| {
            let hour = Duration::from_secs(3600);
            let name = name.map(str::to_owned);
            let (text, _) = sm.mint_token(name, BTreeMap::new(), hour).unwrap();
            Token::decode(&text).unwrap()
        };
        let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let fp = idn_open_protocol::trust::pki::fingerprint(&mk.spki());
        let joined = async |t: Token, name: &str, default: bool| {
            sm.redeem(&join_as(&sm, &t, &mk, name, default)).unwrap();
            let m = sm.machine(&fp).expect("its record");
            (m.name, m.topic)
        };
        let (name, topic) = joined(token(Some("Stage")), "HOST-1", true).await;
        assert_eq!(name, "Stage");
        for t in [Some("Balcony"), None] {
            let again = joined(token(t), "HOST-1", true).await;
            assert_eq!(again, ("Stage".to_owned(), topic.clone()), "{t:?}");
        }
        let named = joined(token(Some("Balcony")), "Front desk", false).await;
        assert_eq!(named, ("Front desk".to_owned(), topic));
        sm.shutdown().await;
    }

    /// The answer says whether the name is the site's own for the machine: its token's, or
    /// the one it knew the machine by; not the one the machine offered, come back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_join_says_whether_the_site_gave_the_name() {
        let d = idn_common::testing::TempDir::new("idn-sm-join-given");
        let sm = started(d.path()).await;
        let token = |name: Option<&str>| {
            let hour = Duration::from_secs(3600);
            let name = name.map(str::to_owned);
            let (text, _) = sm.mint_token(name, BTreeMap::new(), hour).unwrap();
            Token::decode(&text).unwrap()
        };
        let key = || idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let said = async |mk: &idn_open_protocol::trust::pki::KeyFile,
                          t: Option<&str>,
                          name: &str,
                          default: bool| {
            let a = sm
                .redeem(&join_as(&sm, &token(t), mk, name, default))
                .unwrap();
            let a: serde_json::Value = serde_json::from_slice(&a).unwrap();
            (
                a["name"].as_str().unwrap().to_owned(),
                a["name_given"].clone(),
            )
        };
        // No name on the token: the machine's default comes back, not given; again so at
        // a second join.
        let plain = key();
        for _ in 0..2 {
            let a = said(&plain, None, "HOST-1", true).await;
            assert_eq!(a, ("HOST-1".to_owned(), false.into()));
        }
        // The token's name is the site's; so is the one the site knows the machine by.
        let named = key();
        let a = said(&named, Some("Stage"), "HOST-2", true).await;
        assert_eq!(a, ("Stage".to_owned(), true.into()));
        let a = said(&named, None, "HOST-2", true).await;
        assert_eq!(a, ("Stage".to_owned(), true.into()));
        // A name set on the machine is its own.
        let a = said(&key(), Some("Balcony"), "Front desk", false).await;
        assert_eq!(a, ("Front desk".to_owned(), false.into()));
        sm.shutdown().await;
    }

    /// Only a name set on purpose is a machine's own.
    #[test]
    fn a_default_name_is_not_a_set_one() {
        let hello = |default: serde_json::Value| {
            hello_set_name(&serde_json::json!({ "name": "HOST-1", "name_default": default }))
        };
        assert_eq!(hello(true.into()), None);
        assert_eq!(hello(false.into()).as_deref(), Some("HOST-1"));
        assert_eq!(hello(serde_json::Value::Null).as_deref(), Some("HOST-1"));
    }

    /// Why a join is refused has its code: a token taken back is remembered as such until
    /// it would have run out, and is gone from every list at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_join_says_why() {
        let d = idn_common::testing::TempDir::new("idn-sm-join-codes");
        let sm = started(d.path()).await;
        let mint = |ttl| {
            let (text, _) = sm.mint_token(None, BTreeMap::new(), ttl).unwrap();
            Token::decode(&text).unwrap()
        };
        let hour = Duration::from_secs(3600);
        let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let why = async |it: Item| code_of(&sm.redeem(&it).unwrap_err());

        let gone = mint(hour);
        assert!(sm.revoke_token(&gone.id_hex()).unwrap());
        assert!(!sm.revoke_token(&gone.id_hex()).unwrap(), "once");
        assert!(sm.tokens().unwrap().is_empty());
        assert_eq!(why(join(&sm, &gone, &mk)).await, Code::CodeRevoked);

        let mut never = mint(hour);
        never.id = [7; 8];
        assert_eq!(why(join(&sm, &never, &mk)).await, Code::NotFound);

        let late = mint(Duration::from_millis(1));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(why(join(&sm, &late, &mk)).await, Code::CodeExpired);
        // (One past its time has nothing to remember.)
        assert!(sm.revoke_token(&late.id_hex()).unwrap());
        assert_eq!(why(join(&sm, &late, &mk)).await, Code::NotFound);

        let once = mint(hour);
        let mut forged = mint(hour);
        forged.id = once.id;
        assert_eq!(why(join(&sm, &forged, &mk)).await, Code::CodeWrong);
        sm.redeem(&join(&sm, &once, &mk)).unwrap();
        assert_eq!(why(join(&sm, &once, &other)).await, Code::CodeUsed);
        sm.shutdown().await;
    }

    /// A join with a made-up token, or without the token's proof, is refused at once while
    /// others are being enrolled: it doesn't wait where they do, nor hold them up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_made_up_token_waits_for_nobody() {
        let d = idn_common::testing::TempDir::new("idn-sm-join-made-up");
        let sm = started(d.path()).await;
        let hour = Duration::from_secs(3600);
        let mint = || {
            let (text, _) = sm.mint_token(None, BTreeMap::new(), hour).unwrap();
            Token::decode(&text).unwrap()
        };
        let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let (mut made_up, real, mut forged) = (mint(), mint(), mint());
        made_up.id = [7; 8];
        forged.id = real.id;
        let asks = [
            (join(&sm, &made_up, &mk), Code::NotFound),
            (join(&sm, &forged, &mk), Code::CodeWrong),
        ];
        // (An enrolment under way.)
        let (locked, is) = std::sync::mpsc::channel();
        let (done, over) = std::sync::mpsc::channel::<()>();
        let me = sm.clone();
        let enrolling = std::thread::spawn(move || {
            let _one = me.0.new_records.lock_ok();
            locked.send(()).unwrap();
            let _ = over.recv();
        });
        is.recv().unwrap();
        for (it, code) in asks {
            let me = sm.clone();
            let asked = tokio::task::spawn_blocking(move || me.redeem(&it));
            let r = tokio::time::timeout(Duration::from_secs(10), asked).await;
            if r.is_err() {
                let _ = done.send(());
            }
            let e = r.expect("at once").unwrap().unwrap_err();
            assert_eq!(code_of(&e), code);
        }
        done.send(()).unwrap();
        enrolling.join().unwrap();
        sm.redeem(&join(&sm, &real, &mk)).unwrap();
        sm.shutdown().await;
    }

    /// Joins have places of their own: with none left one more is told so at once, and
    /// counted; one that never asks is given up after a while.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn joins_have_places_of_their_own() {
        let d = idn_common::testing::TempDir::new("idn-sm-join-places");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            door: Door::Own("127.0.0.1:0".parse().unwrap()),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let door = sm.0.door.lock_ok().clone().expect("its door");
        let at = door.local_addr().unwrap().to_string();
        let ca: [u8; 32] = idn_common::hex::unhex(&sm.ca_fingerprint())
            .unwrap()
            .try_into()
            .unwrap();
        let connect = || async {
            let tls = idn_link::tls::join_config(ca, Arc::default()).unwrap();
            transport::connect_quic(&at, tls, &idn_link::tls::site_name(&ca)).await
        };
        let own = || {
            sm.0.joins
                .take(idn_web::shares::from_remote("127.0.0.1:1"))
                .expect("a place")
        };
        let mut held: Vec<_> = (0..JOINS).map(|_| own()).collect();
        // (Told as it connects, or right after.)
        let busy = match connect().await {
            Err(e) => e,
            Ok(link) => tokio::time::timeout(Duration::from_secs(10), link.accept())
                .await
                .expect("closed at once")
                .err()
                .expect("no room"),
        };
        let as_busy = idn_link::busy::classify(&busy);
        assert_eq!(as_busy, idn_link::busy::Attempt::Busy, "{busy}");
        assert_eq!(sm.0.joins.refused(), 1);
        // A place free: it is taken by the next, which says nothing, and free again after.
        held.pop();
        let silent = connect().await.expect("room for it");
        let t = tokio::time::Instant::now();
        while sm.0.joins.held() < JOINS {
            assert!(t.elapsed() < Duration::from_secs(10), "it takes a place");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ended = tokio::time::timeout(JOIN_WITHIN + Duration::from_secs(10), silent.closed());
        ended.await.expect("ended");
        drop(held);
        sm.shutdown().await;
    }

    /// A machine whose answer was lost asks again with its token, past the token's time too,
    /// until it has linked; no other machine can, nor it once it was removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_answer_is_given_again_until_the_machine_links() {
        let d = idn_common::testing::TempDir::new("idn-sm-join-again");
        let sm = started(d.path()).await;
        let key = || idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let fp = |k: &idn_open_protocol::trust::pki::KeyFile| {
            idn_open_protocol::trust::pki::fingerprint(&k.spki())
        };
        let used = |it: Item| code_of(&sm.redeem(&it).unwrap_err()) == Code::CodeUsed;
        let has_cert = |a: Vec<u8>| {
            let a: serde_json::Value = serde_json::from_slice(&a).unwrap();
            a["cert"].is_string()
        };
        let mint = |waiting: bool| {
            let hour = Duration::from_secs(3600);
            let (text, rec) = sm.mint(None, BTreeMap::new(), hour, waiting).unwrap();
            (Token::decode(&text).unwrap(), rec.id)
        };
        // Its time run out meanwhile.
        let run_out = |id: &str| {
            sm.0.store
                .write(|w| {
                    let b = w.get(TOKENS, id)?.expect("the token");
                    let mut t: TokenRecord = serde_json::from_slice(&b).unwrap();
                    t.expires_ms = wire::now_ms() - 1000;
                    w.insert(TOKENS, id, serde_json::to_vec(&t).unwrap().as_slice())
                })
                .unwrap()
        };
        let (mk, other) = (key(), key());
        let (plain, id) = mint(false);
        sm.redeem(&join(&sm, &plain, &mk)).unwrap();
        run_out(&id);
        assert!(has_cert(sm.redeem(&join(&sm, &plain, &mk)).unwrap()));
        assert!(used(join(&sm, &plain, &other)));
        assert_eq!(sm.machines().unwrap().len(), 1);
        sm.token_done(&fp(&mk));
        assert!(used(join(&sm, &plain, &mk)), "it has linked");
        // The same with one that had to be admitted.
        let (waits, id) = mint(true);
        assert!(!has_cert(sm.redeem(&join(&sm, &waits, &other)).unwrap()));
        assert!(sm.admit_waiting(&id).unwrap());
        for _ in 0..2 {
            assert!(has_cert(sm.redeem(&join(&sm, &waits, &other)).unwrap()));
        }
        assert!(used(join(&sm, &waits, &mk)));
        sm.token_done(&fp(&other));
        assert!(used(join(&sm, &waits, &other)));
        // Removed before it ever linked.
        let (third, gone) = (mint(false).0, key());
        sm.redeem(&join(&sm, &third, &gone)).unwrap();
        sm.revoke(&fp(&gone)).unwrap();
        assert!(used(join(&sm, &third, &gone)));
        // Each join told once.
        sm.shutdown().await;
        let joined = sm.journal_after(0, 100).unwrap();
        let joined = joined.iter().filter(|e| e["event"] == "joined").count();
        assert_eq!(joined, 3);
    }

    /// A machine the site CA has nothing active of any more (a revoke that got no further) is
    /// revoked here all the same: its record stayed as it was, and the call failed each time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoke_goes_on_where_an_earlier_one_stopped() {
        let d = idn_common::testing::TempDir::new("idn-sm-revoke-again");
        let sm = started(d.path()).await;
        let hour = Duration::from_secs(3600);
        let (text, _) = sm.mint_token(None, BTreeMap::new(), hour).unwrap();
        let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        sm.redeem(&join(&sm, &Token::decode(&text).unwrap(), &mk))
            .unwrap();
        let fp = idn_open_protocol::trust::pki::fingerprint(&mk.spki());
        sm.authority().revoke(&fp).unwrap();
        let again = sm.authority().revoke(&fp).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::NotFound);
        sm.revoke(&fp).unwrap();
        assert!(sm.machine(&fp).is_none_or(|m| m.revoked));
        sm.shutdown().await;
    }

    /// Only the site's own answers end a machine's asking; a failure here doesn't.
    #[test]
    fn a_failure_is_no_refusal() {
        assert!(join_refused(&Code::CodeUsed.io("used")));
        assert!(join_refused(&Code::CodeRevoked.io("revoked")));
        assert!(!join_refused(&io::Error::other("the database is away")));
        assert!(!join_refused(&io::ErrorKind::TimedOut.into()));
        assert!(!join_refused(&io::Error::from_raw_os_error(28)));
    }
}
