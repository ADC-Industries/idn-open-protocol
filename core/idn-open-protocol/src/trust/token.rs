//! Site-signed access tokens (idn-site-manager.md §SM.3.5): what a caller on the
//! network shows an engine (the desk, the switcher, IDN Data, the Node's panel) in place
//! of a password. The Site Manager signs them with the site CA's key (the one that
//! issues the machines' certificates); each engine checks them with the CA's public key,
//! which its IDN Node already holds.
//!
//! A token is `idn1.<base64url(claims)>.<base64url(signature)>`: the claims a JSON
//! object, the signature Ed25519 over `"IDN token v1"` followed by the claims' bytes.
//!
//! ```json
//! {"v": 1, "site": "<x_idn_ca>", "sub": "alice", "name": "Alice",
//!  "aud": {"engine": "desk", "machine": "<fingerprint>|*"},
//!  "scope": "read", "iat": 1763450000, "exp": 1763493200, "jti": "<16 hex>"}
//! ```
//!
//! A token lives 12 hours at most. A user's tokens issued before their "not before"
//! (the site option `tokens.not_before.<id>`, [`not_before_key`]) are refused: removing a
//! user, or changing their role or password, ends their tokens at once. One token is
//! revoked on its own by its id: the site option `tokens.revoked.<jti>` ([`revoked_key`]),
//! its value the token's expiry. Both are checked by [`verify`] itself, and by
//! [`withdrawn`] for claims taken earlier.

use super::options::SiteOptions;
use super::pki::KeyFile;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io;

/// What every token starts with (the format's version).
pub const PREFIX: &str = "idn1.";
/// What the signature covers before the claims' bytes.
pub const CONTEXT: &[u8] = b"IDN token v1";
/// The longest a token may live: 12 hours.
pub const MAX_LIFE: u64 = 12 * 3600;
/// The longest a named API key may live (long-lived keys for Stream
/// Deck, Companion, a box's web page; revoked one by one): 10 years.
pub const MAX_KEY_LIFE: u64 = 10 * 365 * 24 * 3600;
/// Clock difference allowed between the Site Manager and an engine (the site clock keeps
/// machines closer than this).
pub const SKEW: u64 = 60;
/// The engines a token can be for (and a host program's own API: [`APP_PREFIX`]).
pub const ENGINES: &[&str] = &["desk", "switcher", "display", "data", "node"];
/// The audience of a program's own API (`app:myapp`): tokens the Site Manager signs for
/// a program hosting it, which checks them itself (`idn_site_manager::host::Handle::
/// verify_token`). The name after it: 1 to 32 of `a-z`, `0-9`, `-`, `_`, `.`.
pub const APP_PREFIX: &str = "app:";

/// Whether a token may be for `engine`: one of [`ENGINES`], or `app:<name>`.
pub fn engine_ok(engine: &str) -> bool {
    ENGINES.contains(&engine)
        || engine.strip_prefix(APP_PREFIX).is_some_and(|n| {
            !n.is_empty()
                && n.len() <= 32
                && n.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
                })
        })
}

/// The audience of IDN Voice's sign-in with a site token (idn-voice.md): a token for it
/// (`aud.engine` = this, `aud.machine` `*`) signs its subject in to Voice, a site user with
/// their own role, at most the token's (a named key signs nobody in). Every role may have one
/// with `read`; operators and administrators with `control` too (what keeps an operator an
/// operator in Voice).
pub const VOICE_APP: &str = "app:voice";

/// Longest name a host program issues tokens for (characters).
pub const MAX_HOST_NAME: usize = 64;

/// Starts of names a host program may not issue tokens for: the named API keys' subject
/// (`key:<id>`, whose revocation such a name would share) and IDN Voice's handset keys
/// (`handset:<id>`, `driver:<id>`, `person:<id>`, idn-voice.md §V.13.3).
pub const RESERVED_NAME_PREFIXES: &[&str] = &["key:", "handset:", "driver:", "person:"];

/// Ends of names a host program may not issue tokens for: the names IDN Voice gives its
/// guests (`NAME (guest)`) and its programs (`SOURCE (feed)`, `NAME (source)`).
pub const RESERVED_NAME_SUFFIXES: &[&str] = &[" (guest)", " (feed)", " (source)"];

/// Why a host program may not issue a token for `name` (idn-site-manager.md §SM.3.5), if it may not: 1 to
/// [`MAX_HOST_NAME`] characters, no control characters, no space at either end, not
/// starting with one of [`RESERVED_NAME_PREFIXES`] (the API key's caller `key:link` with
/// the named keys') nor ending with one of [`RESERVED_NAME_SUFFIXES`]. (Such a name was taken as one of Voice's own: a
/// guest's or a handset's recordings and calls were its.) `phone:alice`, `app:pc1`
/// and every site user's name pass.
pub fn host_name_error(name: &str) -> Option<String> {
    let n = name.chars().count();
    if n == 0 || n > MAX_HOST_NAME {
        return Some(format!("a user name of 1 to {MAX_HOST_NAME} characters"));
    }
    if name.chars().any(char::is_control) || name.trim() != name {
        return Some("a user name without control characters or spaces at its ends".into());
    }
    if let Some(p) = RESERVED_NAME_PREFIXES
        .iter()
        .find(|p| name.starts_with(**p))
    {
        return Some(format!("a user name not starting with {p:?}"));
    }
    if let Some(s) = RESERVED_NAME_SUFFIXES.iter().find(|s| name.ends_with(**s)) {
        return Some(format!("a user name not ending with {s:?}"));
    }
    None
}

/// The site option prefix of the users' "not before" times (`tokens.not_before.<id>`).
pub const NOT_BEFORE_PREFIX: &str = "tokens.not_before.";
/// The site option prefix of the tokens revoked one by one (`tokens.revoked.<jti>`, the
/// value the token's expiry in Unix seconds).
pub const REVOKED_PREFIX: &str = "tokens.revoked.";
/// The most a token may be (claims of a few hundred bytes): longer is refused unread.
const MAX_LEN: usize = 4096;

/// What a token allows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Reads only: state, meters, events, the audit. Every change is refused.
    Read,
    /// Everything the engine's API offers.
    Control,
    /// One bus of the desk (`bus:main`, `bus:aux:5`, `bus:matrix:2`, `bus:stream`): the
    /// channels' sends into it and its own master and processing, with the state, meters
    /// and limits filtered to it; enforced by the desk (idn-mixer.md §M.25). Other
    /// engines take it as [`Scope::Read`] and refuse every change.
    Bus(String),
    /// IEM mixes (`iem:<mix id>`, or several `iem:<mix>,<mix>`, in order): their changes,
    /// the IEM channels and the desk's IEM flow; enforced by the desk (idn-mixer.md
    /// §M.26). Other engines take it as [`Scope::Read`] and refuse every change. Never
    /// empty, no mix twice.
    Iem(Vec<String>),
}

/// The most mixes an `iem:` scope names.
pub const MAX_IEM_MIXES: usize = 64;

impl Scope {
    /// `read`, `control`, `bus:<bus>` or `iem:<mix>[,<mix>…]` (a bus or mix of up to 64
    /// characters: letters, digits, `:`, `-`, `_`, `.`; at most [`MAX_IEM_MIXES`] mixes,
    /// none twice).
    pub fn parse(s: &str) -> Option<Scope> {
        let ok = |x: &str| {
            !x.is_empty()
                && x.len() <= 64
                && x.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'))
        };
        match s {
            "read" => Some(Scope::Read),
            "control" => Some(Scope::Control),
            _ => {
                if let Some(b) = s.strip_prefix("bus:").filter(|b| ok(b)) {
                    Some(Scope::Bus(b.to_owned()))
                } else {
                    let list = s.strip_prefix("iem:")?;
                    let mut mixes: Vec<String> = Vec::new();
                    for m in list.split(',') {
                        if !ok(m) || mixes.iter().any(|x| x == m) {
                            return None;
                        }
                        mixes.push(m.to_owned());
                    }
                    (mixes.len() <= MAX_IEM_MIXES).then_some(Scope::Iem(mixes))
                }
            }
        }
    }

    /// As written in a token.
    pub fn as_string(&self) -> String {
        match self {
            Scope::Read => "read".into(),
            Scope::Control => "control".into(),
            Scope::Bus(b) => format!("bus:{b}"),
            Scope::Iem(m) => format!("iem:{}", m.join(",")),
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_string())
    }
}

/// A token's claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    /// The site: the first 16 hex digits of the CA's fingerprint (`x_idn_ca`).
    pub site: String,
    /// The user (the Site Manager's user name; a host program's own user for its own tokens).
    pub sub: String,
    /// The user's name for people (may be the same).
    pub name: String,
    /// The engine it is for ([`ENGINES`]).
    pub engine: String,
    /// The machine it is for: its fingerprint, or `*` for any of the site's.
    pub machine: String,
    /// What it allows.
    pub scope: Scope,
    /// Issued, Unix seconds.
    pub iat: u64,
    /// Expires, Unix seconds.
    pub exp: u64,
    /// Its id (16 hex digits), for the audit.
    pub jti: String,
    /// A named API key (its `sub` `key:<id>`): may live up to [`MAX_KEY_LIFE`], withdrawn
    /// by its own not-before.
    pub key: bool,
}

impl Claims {
    /// The longest these claims may live.
    pub fn max_life(&self) -> u64 {
        if self.key { MAX_KEY_LIFE } else { MAX_LIFE }
    }

    /// A named API key's claims: `sub` `key:<id>`, living [`MAX_KEY_LIFE`].
    pub fn new_key(
        site: &str,
        id: &str,
        name: &str,
        engine: &str,
        machine: &str,
        scope: Scope,
        iat: u64,
    ) -> io::Result<Claims> {
        let mut c = Claims::new(
            site,
            &format!("key:{id}"),
            name,
            engine,
            machine,
            scope,
            iat,
            1,
        )?;
        c.exp = iat + MAX_KEY_LIFE;
        c.key = true;
        Ok(c)
    }
}

/// Why a token was refused (each said to the caller as a 401).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// Not a token of this format.
    Malformed,
    /// Its signature isn't the site's.
    Forged,
    /// A version this engine doesn't know.
    Version,
    /// For another site.
    WrongSite,
    /// For another engine.
    WrongEngine,
    /// For another machine.
    WrongMachine,
    /// Issued in the future (beyond the allowed clock difference).
    NotYet,
    /// Past its expiry.
    Expired,
    /// Living longer than 12 hours.
    TooLong,
    /// Issued before the user's "not before" (removed, or their role or password changed),
    /// or revoked on its own (its id marked, [`revoked_key`]).
    Revoked,
    /// This machine isn't in a site (no CA to check with).
    NoSite,
    /// For any machine of the site (`aud.machine` `*`) where a token for this machine
    /// alone is required (`idn_web::TokenCheckBuilder::pinned`).
    NotPinned,
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TokenError::Malformed => "not an IDN token",
            TokenError::Forged => "the token isn't signed by this site",
            TokenError::Version => "a token version this engine doesn't know",
            TokenError::WrongSite => "the token is for another site",
            TokenError::WrongEngine => "the token is for another engine",
            TokenError::WrongMachine => "the token is for another machine",
            TokenError::NotYet => "the token isn't valid yet (check the clocks)",
            TokenError::Expired => "the token expired",
            TokenError::TooLong => "the token lives longer than 12 hours",
            TokenError::Revoked => {
                "the token was withdrawn (revoked, or the user changed or was removed)"
            }
            TokenError::NoSite => "this machine isn't in a site: no tokens",
            TokenError::NotPinned => {
                "the token is for any machine of the site; this one takes only its own"
            }
        })
    }
}

impl std::error::Error for TokenError {}

impl Claims {
    /// Claims for `sub` (`name`), for `engine` on `machine` (`*`: any), with `scope`,
    /// from `iat` for `ttl` seconds (at most 12 hours), with a new random id.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        site: &str,
        sub: &str,
        name: &str,
        engine: &str,
        machine: &str,
        scope: Scope,
        iat: u64,
        ttl: u64,
    ) -> io::Result<Claims> {
        use idn_common::err::invalid_input as bad;
        if ttl == 0 || ttl > MAX_LIFE {
            return Err(bad("a token lives 1 s to 12 hours"));
        }
        if !engine_ok(engine) {
            return Err(bad(
                "engine: desk, switcher, display, data, node or app:<name>",
            ));
        }
        if machine.is_empty() || machine.len() > 64 {
            return Err(bad("machine: a fingerprint, or * for any"));
        }
        if sub.is_empty() || sub.chars().count() > 64 || sub.chars().any(char::is_control) {
            return Err(bad("a user name of up to 64 characters"));
        }
        Ok(Claims {
            site: site.to_owned(),
            sub: sub.to_owned(),
            name: name.chars().filter(|c| !c.is_control()).take(64).collect(),
            engine: engine.to_owned(),
            machine: machine.to_owned(),
            scope,
            iat,
            exp: iat + ttl,
            jti: idn_common::hex::hex(&crate::random::secure_random::<8>()),
            key: false,
        })
    }

    /// The claims as JSON.
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "v": 1,
            "site": self.site,
            "sub": self.sub,
            "name": self.name,
            "aud": {"engine": self.engine, "machine": self.machine},
            "scope": self.scope.as_string(),
            "iat": self.iat,
            "exp": self.exp,
            "jti": self.jti,
        });
        if self.key {
            v["key"] = json!(true);
        }
        v
    }

    fn from_json(v: &Value) -> Result<Claims, TokenError> {
        if v["v"].as_u64() != Some(1) {
            return Err(if v["v"].is_u64() {
                TokenError::Version
            } else {
                TokenError::Malformed
            });
        }
        let s = |x: &Value| x.as_str().map(str::to_owned).ok_or(TokenError::Malformed);
        Ok(Claims {
            site: s(&v["site"])?,
            sub: s(&v["sub"])?,
            name: v["name"].as_str().unwrap_or("").to_owned(),
            engine: s(&v["aud"]["engine"])?,
            machine: s(&v["aud"]["machine"])?,
            scope: v["scope"]
                .as_str()
                .and_then(Scope::parse)
                .ok_or(TokenError::Malformed)?,
            iat: v["iat"].as_u64().ok_or(TokenError::Malformed)?,
            exp: v["exp"].as_u64().ok_or(TokenError::Malformed)?,
            jti: v["jti"].as_str().unwrap_or("").to_owned(),
            // (Only a `key:` subject may be a key.)
            key: v["key"] == true && v["sub"].as_str().is_some_and(|s| s.starts_with("key:")),
        })
    }
}

/// Base64url without padding (RFC 4648 §5).
fn b64url(b: &[u8]) -> String {
    idn_common::text::base64(b)
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect()
}

fn unb64url(s: &str) -> Option<Vec<u8>> {
    if s.bytes().any(|c| matches!(c, b'+' | b'/' | b'=')) {
        return None;
    }
    let mut t: String = s
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    while !t.len().is_multiple_of(4) {
        t.push('=');
    }
    idn_common::text::unbase64(t)
}

/// The bytes signed: [`CONTEXT`] and the claims' bytes.
fn signed_bytes(claims: &[u8]) -> Vec<u8> {
    let mut m = CONTEXT.to_vec();
    m.extend_from_slice(claims);
    m
}

/// Signs `claims` with the site CA's key `key` (here, or held by another process): the
/// token. Refused for claims living longer than [`Claims::max_life`].
pub fn sign(claims: &Claims, key: &KeyFile) -> io::Result<String> {
    if claims.exp <= claims.iat || claims.exp - claims.iat > claims.max_life() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            if claims.key {
                "a named API key lives 1 s to 10 years"
            } else {
                "a token lives 1 s to 12 hours"
            },
        ));
    }
    let body = claims.to_json().to_string().into_bytes();
    let sig = key.sign(&signed_bytes(&body))?;
    Ok(format!("{PREFIX}{}.{}", b64url(&body), b64url(&sig)))
}

/// A token's claims, read without checking anything (to show what a token says).
pub fn peek(token: &str) -> Result<Claims, TokenError> {
    split(token).and_then(|(body, _)| {
        let v: Value = serde_json::from_slice(&body).map_err(|_| TokenError::Malformed)?;
        Claims::from_json(&v)
    })
}

/// The audience engine a token names (`app:myapp`, `desk`), read WITHOUT checking it: only
/// to pick what checks it ([`verify`] then decides).
pub fn engine_of(token: &str) -> Option<String> {
    let (body, _) = split(token.trim()).ok()?;
    let v: Value = serde_json::from_slice(&body).ok()?;
    v["aud"]["engine"].as_str().map(str::to_owned)
}

/// The site a token names (its `site` claim: the first 16 hex digits of the site CA's
/// fingerprint), read WITHOUT checking it: for a client holding one key per site to pick
/// the one for a machine of that site (idn-node.md §N.43). The site's own check still
/// decides ([`verify`]).
pub fn site_of(token: &str) -> Option<String> {
    let (body, _) = split(token.trim()).ok()?;
    let v: Value = serde_json::from_slice(&body).ok()?;
    v["site"].as_str().map(str::to_owned)
}

fn split(token: &str) -> Result<(Vec<u8>, Vec<u8>), TokenError> {
    if token.len() > MAX_LEN {
        return Err(TokenError::Malformed);
    }
    let rest = token.strip_prefix(PREFIX).ok_or(TokenError::Malformed)?;
    let (body, sig) = rest.split_once('.').ok_or(TokenError::Malformed)?;
    Ok((
        unb64url(body).ok_or(TokenError::Malformed)?,
        unb64url(sig).ok_or(TokenError::Malformed)?,
    ))
}

/// What an engine checks a token against.
#[derive(Debug, Clone)]
pub struct Expect<'a> {
    /// The site CA's Ed25519 public key.
    pub ca_public: &'a [u8; 32],
    /// This machine's site (`x_idn_ca`).
    pub site: &'a str,
    /// This engine ([`ENGINES`]).
    pub engine: &'a str,
    /// This machine's fingerprint.
    pub machine: &'a str,
    /// Unix seconds now.
    pub now: u64,
}

/// Checks `token`: the site's signature, the version, the site, the engine, the machine
/// (this one or `*`), the time (with [`SKEW`] either way) and the life; then whether the
/// site's options `site_options` (as resolved for `want.machine`) withdraw it
/// ([`withdrawn`]: the user's "not before", or its id revoked). Its claims, or why not.
///
/// The options are taken whole, not a check of the caller's: every place that takes a
/// token checks both withdrawals, and none can leave one out.
pub fn verify(
    token: &str,
    want: &Expect,
    site_options: &SiteOptions,
) -> Result<Claims, TokenError> {
    let (body, sig) = split(token.trim())?;
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, want.ca_public);
    key.verify(&signed_bytes(&body), &sig)
        .map_err(|_| TokenError::Forged)?;
    let v: Value = serde_json::from_slice(&body).map_err(|_| TokenError::Malformed)?;
    let c = Claims::from_json(&v)?;
    if c.site != want.site {
        return Err(TokenError::WrongSite);
    }
    if c.engine != want.engine {
        return Err(TokenError::WrongEngine);
    }
    if c.machine != "*" && c.machine != want.machine {
        return Err(TokenError::WrongMachine);
    }
    if c.exp <= c.iat || c.exp - c.iat > c.max_life() {
        return Err(TokenError::TooLong);
    }
    if c.iat > want.now + SKEW {
        return Err(TokenError::NotYet);
    }
    if c.exp + SKEW < want.now {
        return Err(TokenError::Expired);
    }
    if withdrawn_at(site_options, want.machine, &c, want.now) {
        return Err(TokenError::Revoked);
    }
    Ok(c)
}

/// Whether claims `c` are withdrawn in the site's options `opts` (as resolved for machine
/// `fp`) now: issued before their subject's "not before" ([`not_before`]), or their id
/// revoked ([`revoked`]). The one test [`verify`] makes; claims taken earlier and held
/// (a push channel's, a link's) are checked again with it (`idn_web::TokenCheck::recheck`).
pub fn withdrawn(opts: &SiteOptions, fp: &str, c: &Claims) -> bool {
    withdrawn_at(opts, fp, c, idn_common::epoch::secs())
}

/// [`withdrawn`] at `now` (Unix seconds).
fn withdrawn_at(opts: &SiteOptions, fp: &str, c: &Claims, now: u64) -> bool {
    not_before(opts, fp, &c.sub).is_some_and(|nb| c.iat < nb) || revoked_at(opts, fp, &c.jti, now)
}

/// The site option that marks the token with id `jti` revoked (`tokens.revoked.<jti>`; an
/// id is 16 lower-case hex digits, so the key is a valid option key).
pub fn revoked_key(jti: &str) -> String {
    format!("{REVOKED_PREFIX}{jti}")
}

/// Whether the token with id `jti` is revoked in the site's options (as resolved for
/// machine `fp`) now: its mark ([`revoked_key`]) is set, and the mark's value (the token's
/// expiry) with the clock difference allowed ([`SKEW`]) hasn't passed. A mark past it
/// stops nothing (the token itself has expired) and may be dropped. A value that isn't a
/// number keeps the mark (refused rather than taken). A token without an id is never
/// marked.
pub fn revoked(opts: &SiteOptions, fp: &str, jti: &str) -> bool {
    revoked_at(opts, fp, jti, idn_common::epoch::secs())
}

fn revoked_at(opts: &SiteOptions, fp: &str, jti: &str, now: u64) -> bool {
    if jti.is_empty() {
        return false;
    }
    let o = opts.for_device(fp);
    o.get(&revoked_key(jti)).is_some_and(|v| {
        v.trim()
            .parse::<u64>()
            .ok()
            .is_none_or(|exp| exp.saturating_add(SKEW) >= now)
    })
}

/// The site option holding `user`'s "not before" (`tokens.not_before.<id>`, the id the
/// first 16 hex digits of the SHA-256 of the user name: option keys are lower-case).
pub fn not_before_key(user: &str) -> String {
    let h = Sha256::digest(user.as_bytes());
    format!("{NOT_BEFORE_PREFIX}{}", idn_common::hex::hex(&h[..8]))
}

/// The site option holding every person's "not before" at once ([`not_before`]): set
/// after a restore, whose backup can't know which tokens were withdrawn since it was made.
/// (Not a user's key: those end in 16 hex digits.)
pub const NOT_BEFORE_USERS: &str = "tokens.not_before.users";

/// `user`'s "not before" in the site's options (as resolved for machine `fp`), if set:
/// the later of their own and, for a person (not an API key, whose subject starts with
/// `key:`), the one for every person ([`NOT_BEFORE_USERS`]).
pub fn not_before(opts: &SiteOptions, fp: &str, user: &str) -> Option<u64> {
    let o = opts.for_device(fp);
    let at = |key: &str| o.get(key).and_then(|v| v.trim().parse::<u64>().ok());
    let own = at(&not_before_key(user));
    let all = if user.starts_with("key:") {
        None
    } else {
        at(NOT_BEFORE_USERS)
    };
    own.max(all)
}

#[cfg(test)]
mod guards;

#[cfg(test)]
mod tests;
