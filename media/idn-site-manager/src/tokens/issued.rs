//! The record of login tokens issued: kept, bounded per user, read back.

use super::*;

/// The login tokens issued (§SM.3.5): `<expiry, 20 digits>.<jti>` → the record's JSON
/// ([`IssuedToken`]), in the order they expire. Written at each issue ([`record_issue`]),
/// the expired ones dropped then; at most [`MAX_ISSUED`] rows. Never the token itself.
/// (Named API keys are listed in their own file, not here.)
pub(crate) const ISSUED: idn_store::Table<str, [u8]> = idn_store::Table::new("issued_tokens");

/// The most login tokens the record keeps: past it, the issuing user's own that end
/// soonest go from the record first, and only when they have no other there the ones of
/// anyone's that end soonest (said in the log; they still end at their time and with their
/// user's "not before", but can't be chosen one by one).
pub const MAX_ISSUED: u64 = 10_000;

/// The most login tokens of one user the record keeps (`IDN_TOKENS_PER_USER`, default):
/// past it, that user's own that end soonest go from the record, so one user issuing
/// many can't push other people's out of it.
pub const PER_USER: u64 = 200;

/// `IDN_TOKENS_PER_USER`'s range: at least a few pages' engines for one person, at most
/// the whole record.
pub(super) const PER_USER_RANGE: std::ops::RangeInclusive<u64> = 10..=MAX_ISSUED;

/// The most login tokens of one user the record keeps: `IDN_TOKENS_PER_USER`, else
/// [`PER_USER`]. A value out of [`PER_USER_RANGE`] is refused (at the start, where the
/// host sees it: `host::start`, `Config::link_from_env`).
pub(crate) fn per_user_from_env() -> std::io::Result<u64> {
    let Some(v) = idn_common::switches::value("IDN_TOKENS_PER_USER") else {
        return Ok(PER_USER);
    };
    match v.trim().parse::<u64>() {
        Ok(n) if PER_USER_RANGE.contains(&n) => Ok(n),
        _ => Err(idn_common::err::invalid_input(format!(
            "IDN_TOKENS_PER_USER: {v}: a number of login tokens, {} to {}",
            PER_USER_RANGE.start(),
            PER_USER_RANGE.end()
        ))),
    }
}

/// A login token as recorded when it was issued: never the token itself.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IssuedToken {
    /// Its id (16 hex digits).
    pub jti: String,
    /// The user it was issued to.
    pub sub: String,
    /// Their name for people.
    #[serde(default)]
    pub name: String,
    /// The engine it is for.
    pub engine: String,
    /// The machine it is for (`*`: any of the site's).
    pub machine: String,
    /// What it allows (`read`, `control`, `bus:…`, `iem:…`).
    pub scope: String,
    /// Issued, Unix seconds.
    pub iat: u64,
    /// Expires, Unix seconds.
    pub exp: u64,
}

impl IssuedToken {
    pub(super) fn of(c: &token::Claims) -> IssuedToken {
        IssuedToken {
            jti: c.jti.clone(),
            sub: c.sub.clone(),
            name: c.name.clone(),
            engine: c.engine.clone(),
            machine: c.machine.clone(),
            scope: c.scope.as_string(),
            iat: c.iat,
            exp: c.exp,
        }
    }

    /// Whether it is still taken at `now` (its expiry and the clock difference allowed,
    /// as `token::verify` takes it).
    pub fn live_at(&self, now: u64) -> bool {
        self.exp.saturating_add(token::SKEW) >= now
    }
}

/// The record's key: the expiry first (so the expired ones are one range at the start).
pub(super) fn issued_key(exp: u64, jti: &str) -> String {
    format!("{exp:020}.{jti}")
}

/// Records the token whose claims are `c` in `store` ([`ISSUED`]), dropping on the way the
/// ones expired, and past the user's share or [`MAX_ISSUED`] the ones that end soonest
/// ([`record_issue_within`], the share `IDN_TOKENS_PER_USER`). `Err`: not recorded (the
/// token is then not given out: one that can't be listed can't be revoked by its id).
/// Its log lines after `log_name` when there is one.
pub(crate) fn record_issue(
    store: &idn_store::Store,
    c: &token::Claims,
    log_name: Option<&str>,
) -> std::io::Result<()> {
    // (Refused at the start when out of range: the default then is never reached.)
    let per_user = per_user_from_env().unwrap_or(PER_USER);
    record_issue_within(store, c, per_user, MAX_ISSUED, log_name)
}

/// [`record_issue`] keeping at most `per_user` rows of one user and `max` in all: past
/// either, `c`'s user's own that end soonest go first (never the one just recorded); only
/// when that user has no other row left, and the record is still past `max`, the ones that
/// end soonest of anyone's. Its log lines after `log_name` when there is one.
pub(super) fn record_issue_within(
    store: &idn_store::Store,
    c: &token::Claims,
    per_user: u64,
    max: u64,
    log_name: Option<&str>,
) -> std::io::Result<()> {
    /// A row's user alone (the rest of it not read).
    #[derive(serde::Deserialize)]
    struct Sub {
        sub: String,
    }
    let now = idn_common::epoch::secs();
    let row = serde_json::to_vec(&IssuedToken::of(c)).map_err(std::io::Error::other)?;
    let key = issued_key(c.exp, &c.jti);
    let (own_out, others_out) = store.write(|w| {
        // Expired: every key below "expires at now less the skew" (one expiring then is
        // still taken, and kept).
        let cut = format!("{:020}", now.saturating_sub(token::SKEW));
        w.remove_range(ISSUED, ..cut.as_str())?;
        w.insert(ISSUED, key.as_str(), row.as_slice())?;
        // Every row counted, and this user's other ones, the soonest ending first.
        let (mut total, mut own) = (0u64, Vec::new());
        w.scan(ISSUED, .., false, |k, v| {
            total += 1;
            if k != key && serde_json::from_slice::<Sub>(&v).is_ok_and(|s| s.sub == c.sub) {
                own.push(k);
            }
            Ok(true)
        })?;
        let mine = own.len() as u64 + 1;
        let own_over = mine
            .saturating_sub(per_user)
            .max(total.saturating_sub(max))
            .min(own.len() as u64);
        for k in own.iter().take(own_over as usize) {
            w.remove(ISSUED, k.as_str())?;
        }
        total -= own_over;
        let others_over = total.saturating_sub(max);
        for _ in 0..others_over {
            w.pop_first(ISSUED)?;
        }
        Ok((own_over, others_over))
    })?;
    if own_out > 0 {
        crate::link::server::log_as(
            log_name,
            &format!(
                "site manager: the record of login tokens holds at most {per_user} of one user's \
             (IDN_TOKENS_PER_USER) and {max} in all: {own_out} of {}'s ending soonest left \
             out of it (they can't be revoked one by one)",
                c.sub
            ),
        );
    }
    if others_out > 0 {
        crate::link::server::log_as(
            log_name,
            &format!(
                "site manager: the record of login tokens is full ({max}): the {others_out} \
                 ending soonest left out of it (they can't be revoked one by one)"
            ),
        );
    }
    Ok(())
}

/// Every token in the record of `store` (expired ones not yet dropped included), in the
/// order they expire.
pub(super) fn issued_in(store: &idn_store::Store) -> std::io::Result<Vec<IssuedToken>> {
    let mut out = Vec::new();
    store.read(|r| {
        r.scan(ISSUED, .., false, |_, v| {
            // (A row that can't be read is no token anyone can choose.)
            if let Ok(t) = serde_json::from_slice::<IssuedToken>(&v) {
                out.push(t);
            }
            Ok(true)
        })
    })?;
    Ok(out)
}

/// The live tokens among `all` at `now`: not expired, not withdrawn by their user's "not
/// before" in the site's options `opts`, not revoked there by their ids, and not among
/// those waiting to be revoked at the next start (`pending`); of `user` only when given.
pub(crate) fn live_among(
    all: Vec<IssuedToken>,
    opts: &idn_open_protocol::trust::SiteOptions,
    pending: &std::collections::BTreeMap<String, u64>,
    user: Option<&str>,
    now: u64,
) -> Vec<IssuedToken> {
    all.into_iter()
        .filter(|t| user.is_none_or(|u| t.sub == u))
        .filter(|t| t.live_at(now))
        .filter(|t| !token::not_before(opts, "", &t.sub).is_some_and(|nb| t.iat < nb))
        .filter(|t| !token::revoked(opts, "", &t.jti))
        .filter(|t| !pending.contains_key(&t.jti))
        .collect()
}

/// Whether a token's revoke mark with value `exp` (the token's expiry) stops nothing any
/// more at `now`: past the expiry, the clock difference allowed, and that difference once
/// more for a machine whose clock is behind the Site Manager's.
pub(crate) fn revoked_mark_stale(exp: u64, now: u64) -> bool {
    exp.saturating_add(2 * token::SKEW) < now
}

/// Whether `s` is a token's id: 16 lower-case hex digits.
pub fn is_token_id(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
