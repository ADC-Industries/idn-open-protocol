//! Handsets (§V.13): devices with a credential of their own (a radio app in a truck),
//! enrolled once with a code; their records. Signing in and resuming are in `signin`,
//! drivers in `drivers`, the SOS button in `sos`, the enrolment try limiter in `enrol`.

use super::{Hub, now_ms, unkept};
use crate::model::{AtExpiry, Handset, valid_name};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_open_protocol::hash::sha256_hex;
use idn_open_protocol::random;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

// (The handsets' timings and limits, but for MAX_HANDSETS, are site settings:
// model::Settings.)
/// What a handset's credential starts with: `idnv1.<handset id>.<secret>`.
pub const CREDENTIAL_PREFIX: &str = "idnv1.";
/// Why an enrolment code is refused.
const WRONG_CODE: &str = "wrong or expired code";
/// Handsets a site keeps at most.
const MAX_HANDSETS: usize = 1000;

/// Constant-time equality of a hash or token kept (`want`) and one given; an empty one
/// never matches (core's `same_secret`, refactor 2026-12-02).
pub(super) fn same(want: &str, given: &str) -> bool {
    idn_open_protocol::trust::proto::same_secret(given.as_bytes(), want.as_bytes())
}

/// A code as typed: its letters and digits, upper case (dashes, spaces dropped).
fn bare_code(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `len` characters (10 to 16 of [`random::CODE_ALPHABET`], 5 bits each: 10 are 50
/// bits; no 0/O, 1/I, typed from a screen or paper), shown in two halves `ABCDE-FGHJK`.
fn new_code(len: usize) -> String {
    let c = random::code_base32(len.clamp(10, 16));
    let half = c.len().div_ceil(2);
    format!("{}-{}", &c[..half], &c[half..])
}

/// Whether `h`'s expiry has passed at `now` (Unix ms).
pub(super) fn expired(h: &Handset, now: i64) -> bool {
    h.expires_ms.is_some_and(|e| e <= now)
}

/// An expiry as given: a time ahead, or none.
fn check_expiry(expires_ms: Option<i64>, now: i64) -> Result<(), String> {
    match expires_ms {
        Some(e) if e <= now => Err("expires_ms: a time ahead (Unix ms)".into()),
        _ => Ok(()),
    }
}

/// Why a handset past its expiry isn't given a credential or reinstated.
const PAST_EXPIRY: &str = "this handset's expiry has passed: clear it or move it first";

fn no_such() -> Refusal {
    Code::NotFound.why("no such handset")
}

/// Why nothing is done for `key`, no handset of the site.
pub(super) fn no_handset(key: &str) -> Refusal {
    Code::NotFound.why(format!("no handset {}", key.trim()))
}

fn new_id() -> String {
    format!("h{}", random::token_b32(5))
}

/// A credential: the handset's id (to find it) and 256 secret bits.
fn new_credential(id: &str) -> String {
    format!("{CREDENTIAL_PREFIX}{id}.{}", random::token_b32(32))
}

impl Hub {
    // ---- the records

    /// Every handset as administrators see it, with its sessions on now.
    pub fn handset_list(&self) -> Vec<Value> {
        let list: Vec<Handset> = self.hs.lock_ok().values().cloned().collect();
        let mut on: HashMap<String, usize> = HashMap::new();
        for s in self.st.lock_ok().sessions.values() {
            if let Some(h) = &s.who.handset {
                *on.entry(h.id.clone()).or_default() += 1;
            }
        }
        let now = now_ms();
        let mut out: Vec<Value> = list
            .iter()
            .map(|h| {
                let mut v = h.public(now);
                v["connected"] = json!(on.get(&h.id).copied().unwrap_or(0));
                v
            })
            .collect();
        out.sort_by_key(|v| v["name"].as_str().unwrap_or_default().to_lowercase());
        out
    }

    /// A handset by its id, else its name (any case).
    pub fn handset_find(&self, key: &str) -> Option<Handset> {
        let hs = self.hs.lock_ok();
        handset_id(&hs, key).map(|id| hs[&id].clone())
    }

    /// Changes handset `key` with `f`, stored before it is kept (the records' lock held
    /// throughout, so two changes don't undo each other; `hs` let go for the write, so
    /// signing in never waits for the store).
    fn handset_update(
        &self,
        key: &str,
        f: impl FnOnce(&mut Handset) -> Result<(), Refusal>,
    ) -> Result<Handset, Refusal> {
        let _records = self.records.lock_ok();
        let mut h = self.handset_find(key).ok_or_else(|| no_handset(key))?;
        f(&mut h)?;
        self.store.put_handset(&h).map_err(unkept)?;
        self.hs.lock_ok().insert(h.id.clone(), h.clone());
        Ok(h)
    }

    /// A new handset, not enrolled yet.
    pub fn handset_add(&self, name: &str) -> Result<Handset, Refusal> {
        self.handset_add_expiring(name, None, AtExpiry::Revoke)
    }

    /// A new handset, not enrolled yet, expiring at `expires_ms` (Unix ms, a time ahead;
    /// `None`: never), then revoked or removed as `at_expiry` says.
    pub fn handset_add_expiring(
        &self,
        name: &str,
        expires_ms: Option<i64>,
        at_expiry: AtExpiry,
    ) -> Result<Handset, Refusal> {
        check_expiry(expires_ms, now_ms())?;
        let name = name.trim();
        if !valid_name(name) {
            return Err("a handset's name: 1 to 64 characters".into());
        }
        let _records = self.records.lock_ok();
        {
            let hs = self.hs.lock_ok();
            if hs.values().any(|h| h.name.eq_ignore_ascii_case(name)) {
                return Err("there is a handset of that name".into());
            }
            if hs.len() >= MAX_HANDSETS {
                return Err(format!("{MAX_HANDSETS} handsets at most").into());
            }
        }
        let h = Handset {
            id: new_id(),
            name: name.to_owned(),
            device: String::new(),
            created_ms: now_ms(),
            enrolled_ms: 0,
            last_seen_ms: 0,
            revoked: false,
            secret_sha256: String::new(),
            code_sha256: String::new(),
            code_until_ms: 0,
            driver: None,
            talk_off: Vec::new(),
            expires_ms,
            at_expiry,
        };
        self.store.put_handset(&h).map_err(unkept)?;
        self.hs.lock_ok().insert(h.id.clone(), h.clone());
        Ok(h)
    }

    /// A one-time enrolment code for handset `key`, working for `valid` (the API: the
    /// site's `code_hours`), `code_length` characters; one made before stops working. Only
    /// its hash is kept.
    pub fn handset_code(&self, key: &str, valid: Duration) -> Result<(Handset, String), Refusal> {
        let code = new_code(self.settings().code_length as usize);
        let hash = sha256_hex(bare_code(&code).as_bytes());
        let now = now_ms();
        let until = now + valid.as_millis() as i64;
        let h = self.handset_update(key, |h| {
            if expired(h, now) {
                return Err(PAST_EXPIRY.into());
            }
            h.code_sha256 = hash;
            h.code_until_ms = until;
            Ok(())
        })?;
        Ok((h, code))
    }

    /// A new credential for handset `key` at once (a program provisioning it, no code):
    /// the one before stops working and its sessions end.
    pub fn handset_issue(&self, key: &str) -> Result<(Handset, String), Refusal> {
        let id = self.handset_find(key).ok_or_else(no_such)?.id;
        let cred = new_credential(&id);
        let hash = sha256_hex(cred.as_bytes());
        let now = now_ms();
        let h = self.handset_update(&id, |h| {
            if expired(h, now) {
                return Err(PAST_EXPIRY.into());
            }
            h.secret_sha256 = hash;
            h.enrolled_ms = now;
            h.revoked = false;
            h.code_sha256.clear();
            h.code_until_ms = 0;
            Ok(())
        })?;
        self.handset_end(&h.id, "this handset was given a new credential");
        Ok((h, cred))
    }

    /// Enrolment with a code (once, within its time): the handset and its new credential.
    /// An earlier credential of that handset stops working, its sessions end.
    pub fn handset_enrol(&self, code: &str, device: &str) -> Result<(Handset, String), Refusal> {
        let given = sha256_hex(bare_code(code).as_bytes());
        let now = now_ms();
        let id = {
            let hs = self.hs.lock_ok();
            // Every pending code compared in full: no early way out that tells which.
            let mut hit = None;
            for h in hs.values() {
                if !h.code_sha256.is_empty()
                    && same(&h.code_sha256, &given)
                    && h.code_until_ms > now
                {
                    hit = Some(h.id.clone());
                }
            }
            hit
        }
        .ok_or_else(|| Code::CodeWrong.why(WRONG_CODE))?;
        let cred = new_credential(&id);
        let hash = sha256_hex(cred.as_bytes());
        let device: String = device
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();
        let h = self.handset_update(&id, |h| {
            // (Used meanwhile by another try with the same code: once only.)
            if h.code_sha256.is_empty() || !same(&h.code_sha256, &given) {
                return Err(Code::CodeWrong.why(WRONG_CODE));
            }
            if expired(h, now) {
                return Err("this handset has expired".into());
            }
            h.code_sha256.clear();
            h.code_until_ms = 0;
            h.secret_sha256 = hash;
            h.enrolled_ms = now;
            h.revoked = false;
            h.device = device;
            Ok(())
        })?;
        self.handset_end(&h.id, "this handset was enrolled again");
        Ok((h, cred))
    }

    pub fn handset_rename(&self, key: &str, name: &str) -> Result<Handset, Refusal> {
        let name = name.trim().to_owned();
        if !valid_name(&name) {
            return Err("a handset's name: 1 to 64 characters".into());
        }
        let me = self.handset_find(key).ok_or_else(no_such)?;
        if self
            .hs
            .lock_ok()
            .values()
            .any(|h| h.id != me.id && h.name.eq_ignore_ascii_case(&name))
        {
            return Err("there is a handset of that name".into());
        }
        let h = self.handset_update(&me.id, |h| {
            h.name = name;
            Ok(())
        })?;
        self.handset_follow(&h.id);
        Ok(h)
    }

    /// Revoked: its credential and any code stop working, its sessions end at once. The
    /// credential's hash is kept: [`Self::handset_reinstate`] makes it work again. `Err` of
    /// [`Code::Internal`]: the store didn't take it, and the handset is as it was, signed in
    /// too (to be revoked again).
    pub fn handset_revoke(&self, key: &str) -> Result<Handset, Refusal> {
        let h = self.handset_update(key, |h| {
            h.revoked = true;
            h.code_sha256.clear();
            h.code_until_ms = 0;
            Ok(())
        })?;
        self.handset_end(&h.id, "this handset was revoked");
        Ok(h)
    }

    /// A revoked handset active again with the credential it had: no new enrolment. Not
    /// one never enrolled (a new code then), nor one past its expiry (cleared or moved
    /// first).
    pub fn handset_reinstate(&self, key: &str) -> Result<Handset, Refusal> {
        let now = now_ms();
        self.handset_update(key, |h| {
            if h.secret_sha256.is_empty() {
                return Err("this handset was never enrolled: give it a new code".into());
            }
            if !h.revoked {
                return Err("this handset isn't revoked".into());
            }
            if expired(h, now) {
                return Err(PAST_EXPIRY.into());
            }
            h.revoked = false;
            Ok(())
        })
    }

    /// Handset `key`'s expiry: `expires_ms` `Some(Some(t))` sets it (Unix ms, a time
    /// ahead), `Some(None)` clears it, `None` keeps it; `at_expiry` `Some` changes what it
    /// does.
    pub fn handset_expiry(
        &self,
        key: &str,
        expires_ms: Option<Option<i64>>,
        at_expiry: Option<AtExpiry>,
    ) -> Result<Handset, Refusal> {
        if let Some(e) = expires_ms {
            check_expiry(e, now_ms())?;
        }
        self.handset_update(key, |h| {
            if let Some(e) = expires_ms {
                h.expires_ms = e;
            }
            if let Some(a) = at_expiry {
                h.at_expiry = a;
            }
            Ok(())
        })
    }

    /// Handsets past their expiry: revoked (their sessions end) or removed, as each says;
    /// audited `voice.handset.expired`. From the clean-up. The store is written with `hs` let
    /// go: signing in never waits for it. The sessions end whether the store takes it or
    /// not; not `write`: they alone. `Some`: why the store didn't take it.
    pub(super) fn handset_expire(&self, mut write: bool) -> Option<std::io::Error> {
        let mut failed = None;
        let now = now_ms();
        let due: Vec<String> = self
            .hs
            .lock_ok()
            .values()
            .filter(|h| expired(h, now) && (!h.revoked || h.at_expiry == AtExpiry::Delete))
            .map(|h| h.id.clone())
            .collect();
        for id in due {
            let done = {
                let _records = self.records.lock_ok();
                // (Looked at again: its expiry may have been moved meanwhile.)
                let still = self.hs.lock_ok().get(&id).cloned();
                let Some(mut h) = still.filter(|h| expired(h, now)) else {
                    continue;
                };
                let at = h.at_expiry;
                if at == AtExpiry::Revoke && h.revoked {
                    continue;
                }
                if !write {
                    self.handset_end(&id, "this handset expired");
                    continue;
                }
                // (Written before its session is told: who hears the end finds it so.)
                let done = match at {
                    AtExpiry::Delete => self.store.remove_handset(&id).map(|()| {
                        self.hs.lock_ok().remove(&id);
                        h
                    }),
                    AtExpiry::Revoke => {
                        h.revoked = true;
                        h.code_sha256.clear();
                        h.code_until_ms = 0;
                        self.store.put_handset(&h).map(|()| {
                            self.hs.lock_ok().insert(id.clone(), h.clone());
                            h
                        })
                    }
                };
                self.handset_end(&id, "this handset expired");
                done
            };
            match done {
                Ok(h) => self.host.audit(
                    "voice",
                    "voice.handset.expired",
                    json!({"handset": h.id, "name": h.name, "action": h.at_expiry, "expires_ms": h.expires_ms}),
                ),
                Err(e) => {
                    failed = Some(e);
                    write = false;
                }
            }
        }
        failed
    }

    /// Its talk in `channel` switched on or off: off, a talk of it there ends at once and
    /// it stays in the channel listening (`may_talk` false); on, it talks there again as
    /// the channel lets it. Kept with the handset, across its sessions.
    pub fn handset_talk(&self, key: &str, channel: u32, on: bool) -> Result<Handset, Refusal> {
        if !self.st.lock_ok().channels.contains_key(&channel) {
            return Err(Code::NotFound.why("no such channel"));
        }
        let h = self.handset_update(key, |h| {
            h.talk_off.retain(|c| *c != channel);
            if !on {
                h.talk_off.push(channel);
                h.talk_off.sort_unstable();
            }
            Ok(())
        })?;
        self.handset_follow(&h.id);
        Ok(h)
    }

    pub fn handset_remove(&self, key: &str) -> Result<Handset, Refusal> {
        let h = self.handset_find(key).ok_or_else(no_such)?;
        {
            let _records = self.records.lock_ok();
            self.store.remove_handset(&h.id).map_err(unkept)?;
            self.hs.lock_ok().remove(&h.id);
        }
        self.handset_end(&h.id, "this handset was removed");
        Ok(h)
    }

    /// When it was last on.
    pub fn handset_seen(&self, id: &str) {
        let _ = self.handset_update(id, |h| {
            h.last_seen_ms = now_ms();
            Ok(())
        });
    }
}

/// The id of handset `key`: its id, else its name (any case).
pub(super) fn handset_id(hs: &BTreeMap<String, Handset>, key: &str) -> Option<String> {
    let key = key.trim();
    hs.get(key)
        .or_else(|| hs.values().find(|h| h.name.eq_ignore_ascii_case(key)))
        .map(|h| h.id.clone())
}
