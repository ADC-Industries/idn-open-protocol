//! A join by token (§SM.4.4): read from a link nobody has vouched for yet, checked against
//! its token, the machine enrolled, and the token done with once the machine links.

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
    /// Checks a join against its token and enrols the machine (idn-site-manager.md §SM.4.4).
    /// A token enrols one machine; that machine may ask again with it until it has linked
    /// ([`TokenRecord::unlinked`]). Blocking (the store, and a lock held over it): not on a
    /// runtime's worker.
    pub(in crate::link::server) fn redeem(&self, it: &Item) -> io::Result<Vec<u8>> {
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
        let _enrolling =
            Enrolling::mark(self, idn_open_protocol::trust::pki::key_fingerprint(&spki));
        // One new record at a time.
        let _one = self.0.new_records.lock_ok();
        let keep_revoked = self.sidecar().is_some();
        // The token checked and used up in one transaction, committed before the site CA
        // enrols the machine (whose files aren't in it): a commit that fails then has
        // enrolled nothing, and an enrolment refused after gives the token back. One
        // machine per token.
        let fp = idn_open_protocol::trust::pki::key_fingerprint(&spki);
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

    pub(in crate::link::server) async fn join(&self, link: &Link) -> io::Result<()> {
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
    pub(in crate::link::server) fn say_join(&self, what: &str) {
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
    pub(in crate::link::server) fn token_done(&self, fp: &str) {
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

/// What a join with a token this site doesn't have is told, one it withdrew included.
const UNKNOWN_TOKEN: &str = "unknown token (withdrawn?)";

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
pub(in crate::link::server) const JOINS: usize = 128;
pub(in crate::link::server) const JOINS_PER_ADDRESS: usize = 16;
/// How long a join may take to send its item, its stream included.
const JOIN_WITHIN: Duration = Duration::from_secs(10);

#[cfg(test)]
mod tests;
