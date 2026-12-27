//! Tokens: minted, listed, withdrawn and pruned, and the requests of machines that wait to
//! be admitted, decided.

use super::*;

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

    pub(super) fn mint(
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
    /// that a machine asking with it is told it was taken back ([`Code::CodeRevoked`](idn_common::code::Code::CodeRevoked)) and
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
    pub(in crate::link::server) fn prune_tokens(&self) -> io::Result<u64> {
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
}

/// The longest name a token gives its machine (as a machine's own name, `hello_name`).
pub const TOKEN_NAME_CHARS: usize = 64;
