//! Who is asking an engine (idn-site-manager.md §SM.3.5): the same machine (open), a network
//! login with the engine's password, a site-signed token ([`idn_open_protocol::trust::token`]), or a
//! control path of the engine's own (OSC, a control surface). Each request carries
//! a [`Who`]: what it may do (its scope) and how it is written in the audit.
//!
//! [`TokenCheck`] checks tokens for one engine on this machine with the site's CA key,
//! the site's id, this machine's fingerprint, the users' "not before" times and the tokens
//! revoked by their ids, all from the machine's site membership (an engine's
//! [`idn_open_protocol::node::Node`] holds it, kept up to date by the IDN Node).

use super::{Code, Request, Response};
use idn_common::sync::LockOk as _;
use idn_open_protocol::trust::token::{self, Claims, Scope, TokenError};
use std::sync::{Arc, Mutex};

/// How a caller reached the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Via {
    /// This machine (127.0.0.1), or the program hosting the engine.
    Local,
    /// The network, logged in with the engine's password (a machine not in a site).
    LanPassword,
    /// The network, with a site-signed token.
    Token,
    /// OSC (the desk).
    Osc,
    /// A control surface (the desk's Mackie Control).
    Surface,
    /// A WebSocket waiting for its first message, `{"token": …}`: nothing yet.
    Pending,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Local => "local",
            Via::LanPassword => "lan-password",
            Via::Token => "token",
            Via::Osc => "osc",
            Via::Surface => "surface",
            Via::Pending => "pending",
        }
    }
}

/// Who made a request: the user written in the audit, their name, what they may do, and
/// from where.
#[derive(Clone)]
pub struct Who {
    /// As the audit says it: `local`, `lan-password`, the token's user, `osc ADDR`,
    /// `surface`.
    pub user: String,
    /// The user's name for people (a token's `name`; else the same as `user`).
    pub name: String,
    /// What it may do.
    pub scope: Scope,
    /// The caller's address (empty for a surface or the hosting program).
    pub peer: String,
    /// The client's own name for itself (`X-IDN-Client`), if it gave one.
    pub client: String,
    /// How it reached the engine.
    pub via: Via,
    /// A token's claims (with `Via::Token`).
    pub token: Option<Claims>,
    /// What checks a token given later (a WebSocket's first message) or again (its life).
    check: Option<Arc<TokenCheck>>,
    /// The claims held now, one for every copy of this caller: what watches a WebSocket
    /// keeps a copy from its upgrade, and must see the newer token given on the socket.
    /// `None` for a caller without tokens; empty before a pending one's first token.
    held: Option<Arc<Mutex<Option<Claims>>>>,
}

impl std::fmt::Debug for Who {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Who")
            .field("user", &self.user)
            .field("scope", &self.scope)
            .field("peer", &self.peer)
            .field("client", &self.client)
            .field("via", &self.via)
            .finish()
    }
}

/// The client's name for itself: `X-IDN-Client`, cut to 64 characters.
fn client_of(r: &Request) -> String {
    r.header("x-idn-client")
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

impl Who {
    fn new(user: &str, scope: Scope, peer: String, client: String, via: Via) -> Who {
        Who {
            user: user.to_owned(),
            name: user.to_owned(),
            scope,
            peer,
            client,
            via,
            token: None,
            check: None,
            held: None,
        }
    }

    /// A request on this machine (127.0.0.1): everything.
    pub fn local(r: &Request) -> Who {
        Who::new(
            "local",
            Scope::Control,
            r.peer.to_string(),
            client_of(r),
            Via::Local,
        )
    }

    /// The program hosting the engine (its typed calls), as `user` (`local` when it
    /// names none): everything.
    pub fn host(user: &str) -> Who {
        let user = if user.is_empty() { "local" } else { user };
        Who::new(
            user,
            Scope::Control,
            String::new(),
            String::new(),
            Via::Local,
        )
    }

    /// A network login with the engine's password: everything.
    pub fn lan_password(r: &Request) -> Who {
        Who::new(
            "lan-password",
            Scope::Control,
            r.peer.to_string(),
            client_of(r),
            Via::LanPassword,
        )
    }

    /// A user logged in with their own name and password (the Site Manager's users,
    /// idn-site-manager.md §SM.3; `user` empty: no one logged in): changes allowed when `may_change`
    /// (the engine checks each against the user's role).
    pub fn session(r: &Request, user: &str, may_change: bool) -> Who {
        Who::new(
            user,
            if may_change {
                Scope::Control
            } else {
                Scope::Read
            },
            r.peer.to_string(),
            client_of(r),
            Via::LanPassword,
        )
    }

    /// An OSC sender at `addr`: everything (OSC has no login; the desk's `--osc-allow`).
    pub fn osc(addr: impl std::fmt::Display) -> Who {
        let a = addr.to_string();
        Who::new(
            &format!("osc {a}"),
            Scope::Control,
            a,
            String::new(),
            Via::Osc,
        )
    }

    /// A control surface on this machine: everything.
    pub fn surface() -> Who {
        Who::new(
            "surface",
            Scope::Control,
            String::new(),
            String::new(),
            Via::Surface,
        )
    }

    /// A token's holder.
    pub fn token(r: &Request, claims: Claims, check: Arc<TokenCheck>) -> Who {
        let mut w = Who::new(
            &claims.sub,
            claims.scope.clone(),
            r.peer.to_string(),
            client_of(r),
            Via::Token,
        );
        w.name = if claims.name.is_empty() {
            claims.sub.clone()
        } else {
            claims.name.clone()
        };
        w.held = Some(Arc::new(Mutex::new(Some(claims.clone()))));
        w.token = Some(claims);
        w.check = Some(check);
        w
    }

    /// A WebSocket that gives its token in its first message (browsers can't set its
    /// headers): nothing until then.
    pub fn pending(r: &Request, check: Arc<TokenCheck>) -> Who {
        let mut w = Who::new(
            "",
            Scope::Read,
            r.peer.to_string(),
            client_of(r),
            Via::Pending,
        );
        w.held = Some(Arc::default());
        w.check = Some(check);
        w
    }

    /// Whether it may be served at all (not a WebSocket still waiting for its token).
    pub fn ready(&self) -> bool {
        self.via != Via::Pending
    }

    /// Whether it may change things: `Err` with why not ("read-only", "not logged in").
    /// A token for one bus or IEM mix is read-only here: the desk enforces those scopes
    /// itself, before this (`Scope::Bus`, `Scope::Iem`).
    pub fn may_change(&self) -> Result<(), &'static str> {
        if self.via == Via::Pending {
            return Err("not logged in: send {\"token\": …} first");
        }
        match self.scope {
            Scope::Control => Ok(()),
            Scope::Read => Err("read-only"),
            Scope::Bus(_) | Scope::Iem(_) => {
                Err("this token is for one bus or IEM mix of the desk: read-only here")
            }
        }
    }

    /// The refusal of a change it may not make (`403`, or `401` before a token), if so.
    pub fn refusal(&self) -> Option<Response> {
        let e = self.may_change().err()?;
        let status = if self.via == Via::Pending {
            "401 Unauthorized"
        } else {
            "403 Forbidden"
        };
        Some(Response::json_err(status, e))
    }

    /// Whether it still holds: the token last given (by any copy of this caller) not
    /// expired, its user's not withdrawn.
    pub fn still_valid(&self) -> bool {
        let held = self.held.as_ref().and_then(|h| h.lock_ok().clone());
        match (&held, &self.check) {
            (Some(c), Some(check)) => check.recheck(c),
            _ => true,
        }
    }

    /// A token given now (a WebSocket's `{"token": …}`): checked, and this caller is its
    /// holder from now on (peer and client kept), its copies' [`still_valid`] too.
    ///
    /// [`still_valid`]: Self::still_valid
    pub fn accept_token(&mut self, tok: &str) -> Result<(), TokenError> {
        let check = self.check.clone().ok_or(TokenError::NoSite)?;
        let c = check.check(tok)?;
        self.user = c.sub.clone();
        self.name = if c.name.is_empty() {
            c.sub.clone()
        } else {
            c.name.clone()
        };
        self.scope = c.scope.clone();
        self.via = Via::Token;
        if let Some(h) = &self.held {
            *h.lock_ok() = Some(c.clone());
        }
        self.token = Some(c);
        Ok(())
    }
}

/// What a token is checked with on this machine: the site CA's public key, the site's id,
/// this machine's fingerprint, the site's options (the users' "not before").
#[derive(Clone)]
pub struct SiteKeys {
    /// The site CA's Ed25519 public key.
    pub ca_public: [u8; 32],
    /// The site's id (`x_idn_ca`).
    pub site: String,
    /// This machine's fingerprint.
    pub machine: String,
    /// The site's options (the users' "not before"s, the tokens revoked by their ids).
    pub options: Arc<idn_open_protocol::trust::SiteOptions>,
}

impl SiteKeys {
    /// The keys from the site CA a machine trusts (`anchor`), its own `fingerprint` and
    /// the site's `options`: the one way they are made, for a membership ([`of`](Self::of))
    /// and for the link's credentials (idn-link). `None` when the CA's key can't be read.
    pub fn from_creds(
        anchor: &idn_open_protocol::trust::pki::Anchor,
        fingerprint: String,
        options: Arc<idn_open_protocol::trust::SiteOptions>,
    ) -> Option<SiteKeys> {
        let spki = anchor.ca_der_spki().ok()?;
        Some(SiteKeys {
            ca_public: idn_open_protocol::trust::pki::public_from_spki(&spki)?,
            site: anchor.ca_id().to_owned(),
            machine: fingerprint,
            options,
        })
    }

    /// A site membership's, as it holds now: the CA from its certificate, the options as
    /// the authority last sent them. `None` while it isn't enrolled.
    pub fn of(e: &idn_open_protocol::trust::Enrollment) -> Option<SiteKeys> {
        let c = e.creds()?;
        SiteKeys::from_creds(&c.anchor, e.fingerprint(), e.options())
    }
}

type KeysFn = dyn Fn() -> Option<SiteKeys> + Send + Sync;

/// The machine's site membership now (`None`: none).
type MembershipFn = dyn Fn() -> Option<Arc<idn_open_protocol::trust::Enrollment>> + Send + Sync;

/// Checks tokens for one engine on this machine.
pub struct TokenCheck {
    engine: String,
    /// The keys now (`None`: not in a site).
    keys: Box<KeysFn>,
    /// Where a named API key's use is told (its site's authority, through the
    /// membership as it is at the check; idn-node.md §N.42 `last_used`), and when each key
    /// was last told.
    uses: Option<Arc<MembershipFn>>,
    told: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// Only tokens for this machine alone (`aud.machine` its fingerprint, not `*`).
    pinned: bool,
}

impl std::fmt::Debug for TokenCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TokenCheck({})", self.engine)
    }
}

/// How a [`TokenCheck`] is made ([`TokenCheck::builder`]): where its keys come from, a
/// [`membership`](Self::membership) and/or [`keys`](Self::keys), whether it is
/// [`pinned`](Self::pinned), then [`build`](Self::build).
pub struct TokenCheckBuilder {
    engine: String,
    membership: Option<Arc<MembershipFn>>,
    keys: Option<Box<KeysFn>>,
    pinned: bool,
}

impl TokenCheckBuilder {
    /// The machine's site membership, as `membership` gives it at each check (an engine's
    /// `Node::enrollment()`, or the Node's own): the CA from its certificate, the "not
    /// before" times from the site's options, both as the IDN Node keeps them now. A
    /// program whose membership may be replaced while it runs (a Node hosted in it, made
    /// new when its membership starts again) gives the one of the moment. Named API keys'
    /// uses are told through it.
    pub fn membership(
        mut self,
        membership: impl Fn() -> Option<Arc<idn_open_protocol::trust::Enrollment>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.membership = Some(Arc::new(membership));
        self
    }

    /// The keys `keys` gives at each check. With a [`membership`](Self::membership) too:
    /// the keys while there is no membership, for a machine in a site by its link alone
    /// (joined by token from elsewhere), which has the site's options from the link's
    /// settings. With both for the same site: the newer options while the trust
    /// connection is up, else the link's.
    pub fn keys(mut self, keys: impl Fn() -> Option<SiteKeys> + Send + Sync + 'static) -> Self {
        self.keys = Some(Box::new(keys));
        self
    }

    /// Takes only tokens for this machine alone: one with `aud.machine` `*` (any machine
    /// of the site) is refused ([`TokenError::NotPinned`]). For a program whose tokens
    /// must never work on another machine of the site, e.g. one token per display box
    /// (`app:` audiences included). Other machines' tokens are refused either way
    /// ([`TokenError::WrongMachine`]).
    pub fn pinned(mut self) -> Self {
        self.pinned = true;
        self
    }

    /// The check. With neither keys nor a membership it refuses every token (no site).
    pub fn build(self) -> Arc<TokenCheck> {
        let TokenCheckBuilder {
            engine,
            membership,
            keys,
            pinned,
        } = self;
        let keys: Box<KeysFn> = match (membership.clone(), keys) {
            (None, Some(keys)) => keys,
            (None, None) => Box::new(|| None),
            (Some(m), None) => Box::new(move || m().and_then(|e| SiteKeys::of(&e))),
            // (Both for the same site: with the trust connection up, the newer options;
            // with it away, e.g. the device taken off site, the link's, which its Site
            // Manager sent last whatever their version: one restored from a backup counts
            // from there.)
            (Some(m), Some(otherwise)) => Box::new(move || {
                let e = m();
                let connected = e.as_ref().is_some_and(|e| {
                    matches!(
                        e.state(),
                        idn_open_protocol::trust::TrustState::Enrolled { connected: true }
                    )
                });
                match (e.and_then(|e| SiteKeys::of(&e)), otherwise()) {
                    (Some(m), Some(l))
                        if m.site == l.site
                            && (!connected || l.options.version > m.options.version) =>
                    {
                        Some(l)
                    }
                    (Some(m), _) => Some(m),
                    (None, l) => l,
                }
            }),
        };
        Arc::new(TokenCheck {
            engine,
            keys,
            uses: membership,
            told: Default::default(),
            pinned,
        })
    }
}

impl TokenCheck {
    /// A check for `engine` (`desk`, `switcher`, `data`, `node`, …): set where its keys
    /// come from on the builder, then [`build`](TokenCheckBuilder::build).
    pub fn builder(engine: &str) -> TokenCheckBuilder {
        TokenCheckBuilder {
            engine: engine.to_owned(),
            membership: None,
            keys: None,
            pinned: false,
        }
    }

    /// The engine it checks for.
    pub fn engine(&self) -> &str {
        &self.engine
    }

    /// Whether tokens can be checked now (the machine is in a site).
    pub fn available(&self) -> bool {
        (self.keys)().is_some()
    }

    /// Checks `tok` now: its claims, or why not.
    pub fn check(&self, tok: &str) -> Result<Claims, TokenError> {
        let c = self.verify(tok)?;
        // A named API key used: told to the site, at most once a minute a key.
        if c.key
            && let (Some(uses), Some(id)) = (&self.uses, c.sub.strip_prefix("key:"))
        {
            let mut told = self.told.lock_ok();
            let due = told
                .get(id)
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(60));
            if due && let Some(e) = uses() {
                told.insert(id.to_owned(), std::time::Instant::now());
                e.report_key_use(id);
            }
        }
        Ok(c)
    }

    fn verify(&self, tok: &str) -> Result<Claims, TokenError> {
        let k = (self.keys)().ok_or(TokenError::NoSite)?;
        let c = token::verify(
            tok,
            &token::Expect {
                ca_public: &k.ca_public,
                site: &k.site,
                engine: &self.engine,
                machine: &k.machine,
                now: idn_common::epoch::secs(),
            },
            // (Its users' "not before"s and the tokens revoked one by one.)
            &k.options,
        )?;
        if self.pinned && c.machine == "*" {
            return Err(TokenError::NotPinned);
        }
        Ok(c)
    }

    /// Whether checked claims still hold: not expired, not withdrawn since (the user's
    /// "not before", or the token revoked by its id: [`token::withdrawn`], the test
    /// `token::verify` makes), the machine still in the same site.
    pub fn recheck(&self, c: &Claims) -> bool {
        let Some(k) = (self.keys)() else {
            return false;
        };
        k.site == c.site
            && c.exp + token::SKEW >= idn_common::epoch::secs()
            && !token::withdrawn(&k.options, &k.machine, c)
    }

    /// The token a request carries: `Authorization: Bearer …` ([`super::bearer`]), or
    /// `?token=…` on a WebSocket's upgrade (a browser can't set its headers; elsewhere a
    /// token in an address ends up in logs).
    pub fn carried(r: &Request) -> Option<String> {
        if let Some(t) = super::bearer(r) {
            return Some(t.to_owned());
        }
        if is_upgrade(r) {
            return r.param("token").map(str::to_owned);
        }
        None
    }

    /// The caller of a request carrying a token: `None` when it carries none.
    pub fn who(self: &Arc<Self>, r: &Request) -> Option<Result<Who, TokenError>> {
        let t = Self::carried(r)?;
        Some(self.check(&t).map(|c| Who::token(r, c, self.clone())))
    }
}

/// A WebSocket's upgrade request.
pub fn is_upgrade(r: &Request) -> bool {
    r.method == "GET"
        && r.header("upgrade")
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
}

/// A token refused, as answered: 401 with why.
pub fn refused(e: &TokenError) -> Response {
    Response::json_err("401 Unauthorized", &e.to_string())
}

/// One push channel's caller ([`super::events`]): its [`Who`], taking a first
/// `{"token": …}` message when it came without one, and ended when its token no longer
/// holds.
pub struct Channel {
    who: std::cell::RefCell<Who>,
    opened: std::time::Instant,
    checked: std::cell::Cell<std::time::Instant>,
}

/// How long a channel without a token waits for its `{"token": …}` message.
pub const TOKEN_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

impl Channel {
    pub fn new(who: Who) -> Channel {
        let now = std::time::Instant::now();
        Channel {
            who: std::cell::RefCell::new(who),
            opened: now,
            checked: std::cell::Cell::new(now),
        }
    }

    /// The caller now.
    pub fn who(&self) -> Who {
        self.who.borrow().clone()
    }

    /// Whether anything may be sent yet (a token given, or none needed).
    pub fn ready(&self) -> bool {
        self.who.borrow().ready()
    }

    /// Whether the channel is to end: no token within [`TOKEN_WAIT`], or its token no
    /// longer holds (looked at once a second).
    pub fn ended(&self) -> bool {
        let w = self.who.borrow();
        if !w.ready() {
            return self.opened.elapsed() >= TOKEN_WAIT;
        }
        if self.checked.get().elapsed() >= std::time::Duration::from_secs(1) {
            self.checked.set(std::time::Instant::now());
            return !w.still_valid();
        }
        false
    }

    /// A message the channel itself answers: `{"token": …}` (`{"type": "token", "ok",
    /// "user", "scope"}` or its error), and anything sent before a token (refused).
    /// `None`: the engine's own message.
    pub fn intercept(&self, v: &serde_json::Value) -> Option<serde_json::Value> {
        use serde_json::json;
        if let Some(t) = v.get("token").and_then(|t| t.as_str()) {
            let mut w = self.who.borrow_mut();
            if w.check.is_none() {
                return Some(
                    json!({"type": "token", "ok": false, "error": "this channel takes no token",
                        "code": Code::NotSignedIn}),
                );
            }
            return Some(match w.accept_token(t) {
                Ok(()) => {
                    json!({"type": "token", "ok": true, "user": w.user, "scope": w.scope.as_string()})
                }
                Err(e) => json!({"type": "token", "ok": false, "error": e.to_string(),
                    "code": Code::NotSignedIn}),
            });
        }
        if !self.ready() {
            let mut r = json!({"type": "error",
                "error": "not logged in: send {\"token\": …} first",
                "code": Code::NotSignedIn});
            if let Some(id) = v.get("id").filter(|i| !i.is_null()) {
                r["type"] = json!("reply");
                r["ok"] = json!(false);
                r["id"] = id.clone();
            }
            return Some(r);
        }
        None
    }

    /// Whether its caller may change things (see [`Who::may_change`]).
    pub fn may_change(&self) -> Result<(), String> {
        self.who.borrow().may_change().map_err(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pinned check takes only this machine's own tokens: `*` is refused (and says
    /// why), another machine's too, its own passes; app audiences as engines.
    #[test]
    fn a_pinned_check_takes_only_this_machines_own_tokens() {
        use idn_open_protocol::trust::pki::KeyFile;
        use idn_open_protocol::trust::token::{self, Claims, Scope, TokenError};
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let public = key.public;
        let checker = |pinned: bool| {
            let s2 = site.clone();
            let b = TokenCheck::builder("app:wall").keys(move || {
                Some(SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "box-a".into(),
                    options: Default::default(),
                })
            });
            let b = if pinned { b.pinned() } else { b };
            b.build()
        };
        let check = checker(false);
        let now = idn_common::epoch::secs();
        let make = |engine: &str, machine: &str| {
            let c =
                Claims::new(&site, "u", "u", engine, machine, Scope::Control, now, 600).unwrap();
            token::sign(&c, &key).unwrap()
        };
        let any = make("app:wall", "*");
        assert!(check.check(&any).is_ok(), "unpinned: any machine's token");
        let shared = check.clone();
        let pinned = checker(true);
        assert!(shared.check(&any).is_ok(), "the shared one unchanged");
        assert_eq!(pinned.check(&any).unwrap_err(), TokenError::NotPinned);
        assert_eq!(
            pinned.check(&make("app:wall", "box-b")).unwrap_err(),
            TokenError::WrongMachine
        );
        assert_eq!(
            pinned.check(&make("display", "box-a")).unwrap_err(),
            TokenError::WrongEngine
        );
        assert!(pinned.check(&make("app:wall", "box-a")).is_ok());
    }

    /// A token revoked by its id (`tokens.revoked.<jti>`) is refused when presented and
    /// no longer holds where it was taken before (`recheck`: a push channel, a link);
    /// the same user's other token goes on. A mark already past its value stops nothing.
    #[test]
    fn a_token_revoked_by_its_id_is_refused_and_rechecked() {
        use idn_open_protocol::trust::OptionScope;
        use idn_open_protocol::trust::SiteOptions;
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let public = key.public;
        let opts: Arc<Mutex<SiteOptions>> = Arc::default();
        let (s2, o2) = (site.clone(), opts.clone());
        let check = TokenCheck::builder("desk")
            .keys(move || {
                Some(SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "fp1".into(),
                    options: Arc::new(o2.lock().unwrap().clone()),
                })
            })
            .build();
        let now = idn_common::epoch::secs();
        let make = || {
            let c = token::Claims::new(&site, "ann", "Ann", "desk", "*", Scope::Control, now, 600)
                .unwrap();
            (token::sign(&c, &key).unwrap(), c)
        };
        let (t1, c1) = make();
        let (t2, c2) = make();
        let held = check.check(&t1).unwrap();
        assert!(check.recheck(&held));
        opts.lock()
            .unwrap()
            .set(
                &OptionScope::Site,
                &token::revoked_key(&c1.jti),
                &c1.exp.to_string(),
                "",
            )
            .unwrap();
        assert_eq!(check.check(&t1).unwrap_err(), TokenError::Revoked);
        assert!(!check.recheck(&held), "a held token ends");
        assert!(check.check(&t2).is_ok(), "the user's other token goes on");
        assert!(check.recheck(&c2));
        // A mark whose value has passed stops nothing.
        opts.lock()
            .unwrap()
            .set(
                &OptionScope::Site,
                &token::revoked_key(&c2.jti),
                &(now - 3600).to_string(),
                "",
            )
            .unwrap();
        assert!(check.check(&t2).is_ok());
    }

    /// A newer token given on a WebSocket keeps it going past the first one's end: what
    /// watches the socket holds a copy of the caller from the upgrade. Once the newer one
    /// is withdrawn too, the socket ends.
    #[test]
    fn a_newer_token_keeps_the_socket_going() {
        use idn_open_protocol::trust::{OptionScope, SiteOptions};
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let public = key.public;
        let opts: Arc<Mutex<SiteOptions>> = Arc::default();
        let (s2, o2) = (site.clone(), opts.clone());
        let check = TokenCheck::builder("desk")
            .keys(move || {
                Some(SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "fp1".into(),
                    options: Arc::new(o2.lock().unwrap().clone()),
                })
            })
            .build();
        let make = || {
            let now = idn_common::epoch::secs();
            let c = token::Claims::new(&site, "ann", "Ann", "desk", "*", Scope::Control, now, 600)
                .unwrap();
            (token::sign(&c, &key).unwrap(), c)
        };
        let revoke = |c: &Claims| {
            let (k, v) = (token::revoked_key(&c.jti), c.exp.to_string());
            opts.lock()
                .unwrap()
                .set(&OptionScope::Site, &k, &v, "")
                .unwrap();
        };
        let ((t1, c1), (t2, c2)) = (make(), make());
        let up = req(&[("upgrade", "websocket")], &format!("token={t1}"));
        let who = check.who(&up).unwrap().unwrap();
        let watching = who.clone();
        let ch = Channel::new(who);
        let r = ch.intercept(&serde_json::json!({"token": t2})).unwrap();
        assert_eq!(r["ok"], true, "{r}");
        revoke(&c1);
        assert!(watching.still_valid(), "the newer token holds");
        assert!(ch.who().still_valid());
        revoke(&c2);
        assert!(!watching.still_valid(), "the newer one withdrawn too");
    }
    use idn_open_protocol::trust::pki::KeyFile;

    fn req(headers: &[(&str, &str)], query: &str) -> Request {
        Request {
            method: "GET".into(),
            path: "/api/v1/state".into(),
            query: query.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
            peer: "10.0.0.7".parse().unwrap(),
            tls: true,
        }
    }

    #[test]
    fn a_token_makes_a_caller_with_its_scope() {
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let (public, s2) = (key.public, site.clone());
        let check = TokenCheck::builder("switcher")
            .keys(move || {
                Some(SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "fp1".into(),
                    options: Default::default(),
                })
            })
            .build();
        let c = token::Claims::new(
            &site,
            "alice",
            "Alice",
            "switcher",
            "fp1",
            Scope::Read,
            idn_common::epoch::secs(),
            600,
        )
        .unwrap();
        let tok = token::sign(&c, &key).unwrap();
        let bearer = format!("Bearer {tok}");
        let w = check
            .who(&req(
                &[("authorization", &bearer), ("x-idn-client", "ExampleApp")],
                "",
            ))
            .unwrap()
            .unwrap();
        assert_eq!(
            (w.user.as_str(), w.via, w.peer.as_str(), w.client.as_str()),
            ("alice", Via::Token, "10.0.0.7", "ExampleApp")
        );
        assert_eq!(w.may_change(), Err("read-only"));
        assert!(w.refusal().unwrap().status.starts_with("403"));
        assert!(w.still_valid());
        // ?token= only on an upgrade.
        assert!(check.who(&req(&[], &format!("token={tok}"))).is_none());
        let up = req(&[("upgrade", "websocket")], &format!("a=1&token={tok}"));
        assert!(check.who(&up).unwrap().is_ok());
        // A pending channel takes its token from its first message.
        let ch = Channel::new(Who::pending(&up, check.clone()));
        assert!(!ch.ready());
        let early = ch
            .intercept(&serde_json::json!({"id": 1, "cmd": "cut"}))
            .unwrap();
        assert_eq!(early["ok"], false);
        assert_eq!(early["code"], "not_signed_in");
        let bad = ch
            .intercept(&serde_json::json!({"token": "idn1.x.y"}))
            .unwrap();
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["code"], "not_signed_in");
        let good = ch.intercept(&serde_json::json!({"token": tok})).unwrap();
        assert_eq!(good["ok"], true, "{good}");
        assert!(ch.ready());
        assert_eq!(ch.may_change(), Err("read-only".to_owned()));
        assert!(ch.intercept(&serde_json::json!({"cmd": "cut"})).is_none());
        // Bus and IEM scopes: read-only away from the desk.
        assert!(Who::host("").may_change().is_ok());
        let mut b = Who::host("x");
        b.scope = Scope::Bus("aux:5".into());
        assert!(b.may_change().unwrap_err().contains("read-only here"));
        // Not in a site: a token refused as such.
        let none = TokenCheck::builder("desk").build();
        assert_eq!(
            none.who(&req(&[("authorization", &bearer)], ""))
                .unwrap()
                .unwrap_err(),
            TokenError::NoSite
        );
    }
}
