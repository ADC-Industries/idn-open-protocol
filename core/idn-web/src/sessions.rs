//! Logins: hand-off tokens, sessions, roles, the password gate, password hashes.

use super::*;

/// How long a login lasts when nothing says.
const LOGIN_HOURS: u64 = 12;

/// How long a login to a panel (or an API session, or Voice's page) lasts, the same in
/// every program: `IDN_LOGIN_HOURS`, 1 to 720, else 12. Read once.
pub fn login_life() -> Duration {
    static LIFE: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *LIFE.get_or_init(|| {
        let v = idn_common::switches::value("IDN_LOGIN_HOURS");
        login_life_of(v.as_deref()).unwrap_or_else(|| {
            idn_open_protocol::log::log(&format!(
                "IDN_LOGIN_HOURS is not a number of hours, 1 to 720: {LOGIN_HOURS} used"
            ));
            Duration::from_secs(LOGIN_HOURS * 3600)
        })
    })
}

/// [`login_life`] as the switch's value says; `None` when it can't be used.
pub(crate) fn login_life_of(v: Option<&str>) -> Option<Duration> {
    let hours = match v {
        Some(v) => v.trim().parse().ok().filter(|h| (1..=720).contains(h))?,
        None => LOGIN_HOURS,
    };
    Some(Duration::from_secs(hours * 3600))
}

/// One-time tokens one program issues and another takes, with a key they share: the IDN
/// Node's panel opening IDN Data's. A token is good once, for 60 s:
/// `time.nonce.mac`, the MAC an HMAC-SHA256 of the time and nonce.
pub struct HandOff {
    key: ::ring::hmac::Key,
    raw: [u8; 32],
    used: Mutex<Vec<(String, u64)>>,
}

impl HandOff {
    const LIFE: u64 = 60;

    pub fn random() -> Self {
        Self::from_key(idn_open_protocol::random::secure_random::<32>())
    }

    pub fn from_key(raw: [u8; 32]) -> Self {
        HandOff {
            key: ::ring::hmac::Key::new(::ring::hmac::HMAC_SHA256, &raw),
            raw,
            used: Mutex::new(Vec::new()),
        }
    }

    /// The key as 64 hex digits (for the other program's environment), and back.
    pub fn key_hex(&self) -> String {
        idn_common::hex::hex(&self.raw)
    }

    pub fn from_hex(h: &str) -> Option<Self> {
        let raw = idn_common::hex::unhex(h.trim())?;
        Some(Self::from_key(raw.try_into().ok()?))
    }

    fn now() -> u64 {
        idn_common::epoch::secs()
    }

    fn mac(&self, t: u64, nonce: &str) -> ::ring::hmac::Tag {
        ::ring::hmac::sign(&self.key, format!("idn-handoff\0{t}.{nonce}").as_bytes())
    }

    pub fn issue(&self) -> String {
        let t = Self::now();
        let nonce = idn_open_protocol::random::token_hex(16);
        let mac = idn_common::hex::hex(self.mac(t, &nonce).as_ref());
        format!("{t}.{nonce}.{mac}")
    }

    /// True once for a token issued with this key within the last minute.
    pub fn take(&self, token: &str) -> bool {
        let mut parts = token.split('.');
        let (Some(t), Some(nonce), Some(mac), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let Ok(t) = t.parse::<u64>() else {
            return false;
        };
        let now = Self::now();
        if t > now + 5 || now.saturating_sub(t) > Self::LIFE || nonce.len() != 32 || mac.len() != 64
        {
            return false;
        }
        let Some(mac) = idn_common::hex::unhex(mac) else {
            return false;
        };
        if ::ring::hmac::verify(
            &self.key,
            format!("idn-handoff\0{t}.{nonce}").as_bytes(),
            &mac,
        )
        .is_err()
        {
            return false;
        }
        let mut used = self.used.lock_ok();
        used.retain(|(_, at)| now.saturating_sub(*at) <= Self::LIFE + 5);
        if used.iter().any(|(n, _)| n == nonce) {
            return false;
        }
        used.push((nonce.to_owned(), t));
        true
    }
}

/// Logged-in sessions, by random id: each with its user ("" where a panel has no users)
/// and what else the program keeps with it (`T`: nothing for most panels; a
/// Site Manager's UI keeps the user's role).
pub struct Sessions<T = ()> {
    ttl: Duration,
    /// Each session's start, its user and its payload.
    ids: Mutex<HashMap<String, (Instant, String, T)>>,
}

impl Sessions {
    /// Sessions lasting `ttl`, nothing kept beside the user.
    pub fn new(ttl: Duration) -> Self {
        Self::with_payload(ttl)
    }
}

impl<T> Sessions<T> {
    /// Sessions lasting `ttl`, each keeping a `T` beside its user.
    pub fn with_payload(ttl: Duration) -> Self {
        Sessions {
            ttl,
            ids: Mutex::new(HashMap::new()),
        }
    }

    /// A new session id.
    pub fn create(&self) -> String
    where
        T: Default,
    {
        self.create_for("")
    }

    /// A new session id for `user`.
    pub fn create_for(&self, user: &str) -> String
    where
        T: Default,
    {
        self.create_with(user, T::default())
    }

    /// A new session id for `user`, keeping `payload` with it. The sessions past their
    /// time are dropped here (a lookup checks only its own: every request went over them
    /// all).
    pub fn create_with(&self, user: &str, payload: T) -> String {
        let id = idn_open_protocol::random::token_hex(16);
        let mut s = self.ids.lock_ok();
        s.retain(|_, (at, _, _)| at.elapsed() < self.ttl);
        s.insert(id.clone(), (Instant::now(), user.to_owned(), payload));
        id
    }

    /// Runs `f` on a live session's user and payload (one past its time dropped).
    fn with_live<R>(&self, id: Option<&str>, f: impl FnOnce(&str, &T) -> R) -> Option<R> {
        let id = id?;
        let mut s = self.ids.lock_ok();
        match s.get(id) {
            Some((at, u, p)) if at.elapsed() < self.ttl => Some(f(u.as_str(), p)),
            Some(_) => {
                s.remove(id);
                None
            }
            None => None,
        }
    }

    pub fn valid(&self, id: Option<&str>) -> bool {
        self.with_live(id, |_, _| ()).is_some()
    }

    /// The user of a live session (`Some("")` for one made by [`create`](Self::create)).
    pub fn user(&self, id: Option<&str>) -> Option<String> {
        self.with_live(id, |u, _| u.to_owned())
    }

    /// A live session's user and payload.
    pub fn get(&self, id: Option<&str>) -> Option<(String, T)>
    where
        T: Clone,
    {
        self.with_live(id, |u, p| (u.to_owned(), p.clone()))
    }

    /// Ends `user`'s sessions (their password or role changed, or they were removed).
    pub fn end_user(&self, user: &str) {
        self.ids.lock_ok().retain(|_, (_, u, _)| u != user);
    }

    pub fn end(&self, id: Option<&str>) {
        if let Some(id) = id {
            self.ids.lock_ok().remove(id);
        }
    }

    /// Ends every session (the password changed).
    pub fn end_all(&self) {
        self.ids.lock_ok().clear();
    }

    /// The `Set-Cookie` value for session `id` named `name` ([`set_cookie`]: `HttpOnly`,
    /// `SameSite=Strict`, kept as long as the session).
    pub fn cookie(&self, name: &str, id: &str, secure: bool) -> String {
        set_cookie(name, id)
            .max_age(self.ttl)
            .secure(secure)
            .to_string()
    }
}

/// Who may do what on a panel with users (the Site Manager,
/// idn-site-manager.md §SM.3, §SM.10.1). Ordered: each role may do what
/// the ones before it may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// Watches: status, monitoring, logs, the audit.
    Viewer,
    /// Watches and operates: routes, presets, routers, remote control and chat.
    Operator,
    /// Everything: machines, settings, users, backups, updates.
    Admin,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "viewer" => Some(Role::Viewer),
            "operator" => Some(Role::Operator),
            "admin" => Some(Role::Admin),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
}

/// A password in front of a panel served on the network: login and logout requests,
/// sessions in a cookie, failed logins rate-limited per address and over all addresses
/// together ([`Logins::check_in_turn`] with the name ""), the password kept only
/// as an Argon2id hash. Used by the switcher's, the mixing desk's and the IDN Node's
/// network panels.
/// With a [`TokenCheck`], site-signed tokens are taken too (idn-site-manager.md §SM.3.5), and a
/// gate may have tokens and no password (a machine in a site).
pub struct PasswordGate {
    door: Arc<Door>,
    logins: Logins,
    /// This gate's password checks running at once.
    checks: PasswordChecks,
    /// The cookie's name, and the header every change must carry (`X-IDN-…: 1`).
    cookie: &'static str,
    header: &'static str,
    tokens: Option<Arc<TokenCheck>>,
    /// Where logins and wrong passwords are written, beside the log.
    audit: Option<Arc<audit::Audit>>,
}

/// A gate's password as it is now, and the sessions opened with it.
struct Door {
    /// The password's hash now (`None`: no password set).
    hash: Box<dyn Fn() -> Option<String> + Send + Sync>,
    /// The hash the sessions were opened with.
    seen: Mutex<Option<String>>,
    sessions: Sessions,
}

impl Door {
    /// The hash now, every session ended first when it isn't the one they were opened
    /// with. `f` runs before the hash can be seen to change again.
    fn with_hash<R>(&self, f: impl FnOnce(Option<&str>) -> R) -> R {
        let mut seen = self.seen.lock_ok();
        // (Read with `seen` held: one read earlier and compared later would end the
        // sessions of the password after it.)
        let now = (self.hash)();
        if *seen != now {
            self.sessions.end_all();
            *seen = now;
        }
        f(seen.as_deref())
    }

    /// Whether session `id` is open, with the password as it is now.
    fn valid(&self, id: Option<&str>) -> bool {
        id.is_some() && self.with_hash(|_| self.sessions.valid(id))
    }

    /// A new session for a login checked against `hash`; `None` when the password was
    /// changed meanwhile.
    fn open(&self, hash: &str) -> Option<String> {
        self.with_hash(|now| (now == Some(hash)).then(|| self.sessions.create()))
    }
}

impl PasswordGate {
    /// The fewest characters a new password may have ([`MIN_PASSWORD`]).
    pub const MIN_PASSWORD: usize = MIN_PASSWORD;

    /// [`check_password_rules`], reachable from the gate's type.
    pub fn check_password_rules(password: &str) -> Result<(), String> {
        check_password_rules(password)
    }

    /// A gate for `password` (at least [`MIN_PASSWORD`] characters, else an
    /// `InvalidInput` error), sessions lasting `ttl`.
    pub fn new(
        password: &str,
        ttl: Duration,
        cookie: &'static str,
        header: &'static str,
    ) -> io::Result<Self> {
        // A new password meets the one minimum.
        check_password_rules(password)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let hash = hash_password(password)?;
        Ok(Self::following(
            move || Some(hash.clone()),
            ttl,
            cookie,
            header,
        ))
    }

    /// A gate whose password can change while it runs: `hash` gives its hash now
    /// (`None`: none set, no logins), asked at each login and each request with a login's
    /// cookie. A changed one ends every session opened before it.
    pub fn following(
        hash: impl Fn() -> Option<String> + Send + Sync + 'static,
        ttl: Duration,
        cookie: &'static str,
        header: &'static str,
    ) -> Self {
        PasswordGate {
            door: Arc::new(Door {
                hash: Box::new(hash),
                seen: Mutex::new(None),
                sessions: Sessions::new(ttl),
            }),
            logins: Logins::default(),
            checks: PasswordChecks::default(),
            cookie,
            header,
            tokens: None,
            audit: None,
        }
    }

    /// A gate that takes only site-signed tokens (no password; no logins).
    pub fn tokens_only(check: Arc<TokenCheck>, cookie: &'static str, header: &'static str) -> Self {
        Self::following(|| None, Duration::from_secs(1), cookie, header).with_tokens(check)
    }

    /// This gate taking site-signed tokens too.
    pub fn with_tokens(mut self, check: Arc<TokenCheck>) -> Self {
        self.tokens = Some(check);
        self
    }

    /// This gate writing logins and wrong passwords in `audit` too.
    pub fn with_audit(mut self, audit: Arc<audit::Audit>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// A login of `r`'s in the audit, `error` when it was refused.
    fn audit_login(&self, r: &Request, error: Option<&str>) {
        if let Some(a) = &self.audit {
            let mut who = Who::lan_password(r);
            if error.is_some() {
                // (No one's: it isn't the password's holder.)
                who.user = String::new();
            }
            a.record(&who, "login", &serde_json::json!({}), error);
        }
    }

    /// Whether `r` comes from a logged-in session, or carries a valid token.
    pub fn allowed(&self, r: &Request) -> bool {
        self.who(r).is_ok_and(|w| w.ready())
    }

    /// Who sent `r`: a valid token's holder, a logged-in session (`lan-password`), or a
    /// WebSocket that will give its token in its first message (while tokens can be
    /// checked here: refused at once otherwise, there is nothing to wait for); else the
    /// answer: 401 either way, a token refused or no login (one "not logged in" status
    /// across the programs; 403 is for a caller who is in but may not).
    pub fn who(&self, r: &Request) -> Result<Who, Response> {
        if let Some(t) = TokenCheck::carried(r) {
            let Some(check) = &self.tokens else {
                return Err(Response::json_err(
                    "401 Unauthorized",
                    "this engine takes no tokens here",
                ));
            };
            return check
                .check(&t)
                .map(|c| Who::token(r, c, check.clone()))
                .map_err(|e| auth::refused(&e));
        }
        if self.door.valid(r.cookie(self.cookie)) {
            return Ok(Who::lan_password(r));
        }
        match &self.tokens {
            Some(check) if auth::is_upgrade(r) && check.available() => {
                Ok(Who::pending(r, check.clone()))
            }
            _ => Err(Response::json_err("401 Unauthorized", "not logged in")),
        }
    }

    /// Whether `r`'s session is still valid, asked later (a WebSocket's, while it runs).
    pub fn still_allowed(&self, r: &Request) -> StillAllowed {
        let (door, cookie) = (self.door.clone(), r.cookie(self.cookie).map(str::to_owned));
        Arc::new(move || door.valid(cookie.as_deref()))
    }

    /// What keeps `who`'s WebSocket going: its session, or its token (not expired, not
    /// withdrawn); one waiting for its token in its first message is ended by the channel.
    pub fn still_allowed_for(&self, r: &Request, who: &Who) -> StillAllowed {
        match who.via {
            Via::LanPassword => self.still_allowed(r),
            _ => {
                let who = who.clone();
                Arc::new(move || who.still_valid())
            }
        }
    }

    /// Answers `POST /api/v1/login` (`{"password": …}`) and `POST /api/v1/logout`;
    /// `None` for any other request. `log` hears logins and wrong passwords.
    pub fn handle(&self, r: &Request, log: &dyn Fn(&str)) -> Option<Response> {
        let err = Response::json_err;
        match (r.method.as_str(), r.path.as_str()) {
            ("POST", "/api/v1/login") => Some({
                if let Some(why) = r.change_refused(self.header) {
                    err("403 Forbidden", &why)
                } else if self.door.with_hash(|h| h.is_none()) {
                    // (Not a try: there is no password to guess.)
                    Response::json_refused(
                        "403 Forbidden",
                        Code::NotSignedIn,
                        "no password here: use a token from the Site Manager",
                    )
                } else {
                    let pw = serde_json::from_slice::<serde_json::Value>(&r.body)
                        .ok()
                        .and_then(|v| {
                            v.get("password")
                                .and_then(|p| p.as_str())
                                .map(str::to_owned)
                        })
                        .unwrap_or_default();
                    // Each try counts before its (slow) check, in the same step as the
                    // limit, so that tries at the same time can't all pass it (7
                    // overlapping wrong passwords were all let through); a right one
                    // takes its own back. Counted per name too, as the name "" (the one
                    // LAN password is one account): guesses spread over many addresses
                    // can't pass the name's limit. (A few Argon2 checks at a time: each
                    // takes ~19 MiB.)
                    let session: Result<String, LoginRefused> = self.logins.check_in_turn(
                        r.peer,
                        Some(""),
                        &self.checks,
                        || -> Option<String> {
                            // The password as it is when this one's turn comes.
                            let hash = self.door.with_hash(|h| h.map(str::to_owned))?;
                            verify_password(&hash, &pw).then(|| self.door.open(&hash))?
                        },
                    );
                    match session {
                        Err(LoginRefused::TooMany) => {
                            err("429 Too Many Requests", "too many tries; wait a minute")
                        }
                        Err(LoginRefused::Busy) => Response::login_busy(),
                        Ok(sid) => {
                            log(&format!("network login from {}", r.peer));
                            self.audit_login(r, None);
                            Response::json(r#"{"ok":true}"#).with(
                                "Set-Cookie",
                                &self.door.sessions.cookie(self.cookie, &sid, r.tls),
                            )
                        }
                        Err(LoginRefused::Wrong) => {
                            let why = "wrong password";
                            log(&format!("{why} from {}", r.peer));
                            self.audit_login(r, Some(why));
                            Response::json_refused("403 Forbidden", Code::NotSignedIn, why)
                        }
                    }
                }
            }),
            ("POST", "/api/v1/logout") if r.may_change(self.header) => {
                self.door.sessions.end(r.cookie(self.cookie));
                Some(Response::json(r#"{"ok":true}"#))
            }
            _ => None,
        }
    }
}

/// The fewest characters a new password may have: an engine's LAN password (the Node's,
/// the switcher's, the desk's), the Site Manager's site password and its users'. One
/// minimum for all (it was 6 in places, none in others).
/// Hashes already stored keep working: only a password being set is checked.
pub const MIN_PASSWORD: usize = 8;

/// Whether `password` may be set as a new password: at least [`MIN_PASSWORD`]
/// characters (counted as characters, not bytes). The error is a sentence for the user.
pub fn check_password_rules(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!(
            "the password needs {MIN_PASSWORD} characters or more"
        ));
    }
    Ok(())
}

/// The file in the site authority's folder that holds the IDN Site Manager's site
/// password's hash.
pub const SITE_PASSWORD_FILE: &str = "panel-password";

/// Sets the IDN Site Manager's site password in the authority's folder `dir` (as its
/// Argon2id hash): by the Site Manager, and by an IDN Node that runs it (written as the
/// account the Site Manager runs as). At least [`MIN_PASSWORD`] characters.
pub fn set_site_password(dir: &std::path::Path, password: &str) -> io::Result<()> {
    check_password_rules(password).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    idn_common::fsutil::write_private(
        &dir.join(SITE_PASSWORD_FILE),
        hash_password(password)?.as_bytes(),
    )
}

pub use idn_open_protocol::access::{hash_password, verify_password};

#[cfg(test)]
mod password_rule_tests {
    use super::*;

    #[test]
    fn one_minimum_for_new_passwords() {
        assert!(check_password_rules("").is_err());
        assert!(check_password_rules("seven77").is_err());
        assert!(check_password_rules("eight888").is_ok());
        // Characters, not bytes: 7 two-byte letters are still too few.
        assert!(check_password_rules("ééééééé").is_err());
        assert!(check_password_rules("éééééééé").is_ok());
        // The gate refuses a short one, takes a long one.
        let t = Duration::from_secs(60);
        let e = PasswordGate::new("door", t, "c", "X-C").err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(PasswordGate::new("eight888", t, "c", "X-C").is_ok());
        // The site password too; an old short password's hash still verifies.
        let d = std::env::temp_dir().join(format!(
            "idn-pw-rule-{}",
            idn_open_protocol::random::token_hex(6)
        ));
        std::fs::create_dir_all(&d).unwrap();
        assert!(set_site_password(&d, "six666").is_err());
        set_site_password(&d, "eight888").unwrap();
        let _ = std::fs::remove_dir_all(&d);
        let old = hash_password("door").unwrap();
        assert!(verify_password(&old, "door"));
    }
}

#[cfg(test)]
mod gate_limit_tests {
    use super::*;

    #[test]
    fn the_lan_password_is_limited_over_every_address() {
        let mut g = PasswordGate::new("open sesame", Duration::from_secs(60), "c", "X-T").unwrap();
        g.logins = Logins::new(LoginLimits {
            per_name: 2,
            ..LoginLimits::default()
        });
        let login = |peer: &str, pw: &str| {
            let mut r = Request {
                method: "POST".into(),
                path: "/api/v1/login".into(),
                query: String::new(),
                headers: std::collections::HashMap::new(),
                body: format!(r#"{{"password":"{pw}"}}"#).into_bytes(),
                peer: peer.parse().unwrap(),
                tls: true,
            };
            r.headers.insert("x-t".into(), "1".into());
            g.handle(&r, &|_| {}).unwrap().status
        };
        assert_eq!(login("10.0.0.1", "open sesame"), "200 OK");
        assert_eq!(login("10.0.0.2", "x"), "403 Forbidden");
        assert_eq!(login("10.0.0.3", "x"), "403 Forbidden");
        // A new address is refused, the right password too; one that logged in lately,
        // and this machine, still get in.
        assert_eq!(login("10.0.0.4", "open sesame"), "429 Too Many Requests");
        assert_eq!(login("10.0.0.1", "open sesame"), "200 OK");
        assert_eq!(login("::ffff:127.0.0.1", "open sesame"), "200 OK");
    }

    #[test]
    fn a_login_with_no_turn_in_time_is_busy_and_not_counted() {
        let mut g = PasswordGate::new("open sesame", Duration::from_secs(60), "c", "X-T").unwrap();
        g.checks = PasswordChecks::new(1).with_wait(Duration::from_millis(20));
        g.logins = Logins::new(LoginLimits {
            per_address: 1,
            ..LoginLimits::default()
        });
        let mut r = Request {
            method: "POST".into(),
            path: "/api/v1/login".into(),
            query: String::new(),
            headers: std::collections::HashMap::new(),
            body: br#"{"password":"open sesame"}"#.to_vec(),
            peer: "10.0.0.1".parse().unwrap(),
            tls: true,
        };
        r.headers.insert("x-t".into(), "1".into());
        // The one turn taken while two tries come: the second isn't held to the first.
        g.checks
            .run_blocking(|| {
                for _ in 0..2 {
                    let a = g.handle(&r, &|_| {}).unwrap();
                    assert_eq!(a.status, "503 Service Unavailable");
                    assert!(
                        a.headers
                            .iter()
                            .any(|(k, v)| k == "Retry-After" && v == "1")
                    );
                    let v: serde_json::Value = serde_json::from_slice(&a.body).unwrap();
                    assert_eq!(
                        v,
                        serde_json::json!({
                            "ok": false, "error": "busy: try again in a moment", "code": "busy"
                        })
                    );
                }
            })
            .unwrap();
        assert!(g.logins.allowed(r.peer), "not counted as a wrong password");
        assert_eq!(g.handle(&r, &|_| {}).unwrap().status, "200 OK");
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    /// A session past its time is refused and dropped at its lookup; the others past
    /// theirs go at the next login, not at each request.
    #[test]
    fn sessions_past_their_time_are_dropped() {
        let s = Sessions::new(Duration::from_millis(200));
        let (a, b) = (s.create_for("a"), s.create_for("b"));
        assert_eq!(s.user(Some(&a)).as_deref(), Some("a"));
        std::thread::sleep(Duration::from_millis(250));
        assert!(!s.valid(Some(&a)));
        assert_eq!(
            s.ids.lock_ok().len(),
            1,
            "a dropped, b left until the next login"
        );
        let c = s.create_for("c");
        assert!(s.valid(Some(&c)));
        assert_eq!(s.ids.lock_ok().len(), 1, "b dropped at the login");
        assert!(!s.valid(Some(&b)));
    }
}

/// A gate that follows a password which can change while it runs.
#[cfg(test)]
mod following_gate_tests {
    use super::*;

    type Now = Arc<Mutex<Option<String>>>;

    fn gate(password: Option<&str>) -> (PasswordGate, Now) {
        let now: Now = Arc::new(Mutex::new(password.map(|p| hash_password(p).unwrap())));
        let of = now.clone();
        let g = PasswordGate::following(
            move || of.lock_ok().clone(),
            Duration::from_secs(60),
            "t_cookie",
            "X-T",
        );
        (g, now)
    }

    fn request(method: &str, path: &str, body: &str, cookie: Option<&str>) -> Request {
        let mut headers = HashMap::from([("x-t".to_owned(), "1".to_owned())]);
        if let Some(c) = cookie {
            headers.insert("cookie".into(), c.into());
        }
        Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            headers,
            body: body.as_bytes().to_vec(),
            peer: "10.0.0.9".parse().unwrap(),
            tls: true,
        }
    }

    /// `POST /api/v1/login` with `password`: the answer, and the cookie it set.
    fn login(g: &PasswordGate, password: &str) -> (&'static str, Option<String>) {
        let body = serde_json::json!({ "password": password }).to_string();
        let r = request("POST", "/api/v1/login", &body, None);
        let a = g.handle(&r, &|_| {}).unwrap();
        let set = a.headers.iter().find(|(k, _)| k == "Set-Cookie");
        let cookie = set.map(|(_, v)| v.split(';').next().unwrap().to_owned());
        (a.status, cookie)
    }

    /// A changed password ends the sessions before it at their next request, an open
    /// channel's too; a login with the new one right after the change stays.
    #[test]
    fn a_changed_password_ends_the_sessions_before_it_and_no_other() {
        let (g, now) = gate(Some("the first one"));
        let old = login(&g, "the first one").1.unwrap();
        let of_old = request("GET", "/api/v1/status", "", Some(&old));
        assert!(g.allowed(&of_old));
        let open = g.still_allowed(&of_old);
        assert!(open());
        *now.lock_ok() = Some(hash_password("the second one").unwrap());
        // (No request came between the change and the login.)
        let (status, new) = login(&g, "the second one");
        assert_eq!(status, "200 OK");
        let of_new = request("GET", "/api/v1/status", "", new.as_deref());
        assert!(!g.allowed(&of_old));
        assert!(!open());
        assert!(g.allowed(&of_new) && g.allowed(&of_new));
        assert_eq!(login(&g, "the first one").0, "403 Forbidden");
        // Taken away: no session of it goes on, asked for by an open channel alone.
        let open = g.still_allowed(&of_new);
        assert!(open());
        *now.lock_ok() = None;
        assert!(!open());
        assert!(!g.allowed(&of_new));
    }

    /// A password changed while a login with the one before was being checked opens
    /// nothing.
    #[test]
    fn a_login_checked_against_the_password_before_opens_nothing() {
        let (g, now) = gate(Some("the first one"));
        let before = now.lock_ok().clone().unwrap();
        assert!(g.door.open(&before).is_some());
        *now.lock_ok() = Some("another hash".into());
        assert_eq!(g.door.open(&before), None);
    }

    /// With no password set a login is refused at once and isn't counted as a try.
    #[test]
    fn a_login_with_no_password_set_is_no_try() {
        let (g, now) = gate(None);
        for _ in 0..20 {
            let r = request("POST", "/api/v1/login", r#"{"password":"x"}"#, None);
            let a = g.handle(&r, &|_| {}).unwrap();
            assert_eq!(a.status, "403 Forbidden");
            assert!(refusal_of(&a).text.starts_with("no password here"));
        }
        *now.lock_ok() = Some(hash_password("set just now").unwrap());
        assert_eq!(login(&g, "set just now").0, "200 OK");
    }

    /// Logins and wrong passwords are written in the audit, never what was typed.
    #[test]
    fn logins_are_in_the_audit() {
        let (g, _) = gate(Some("the right one"));
        let audit = audit::Audit::new(None);
        let g = g.with_audit(audit.clone());
        assert_eq!(login(&g, "a wrong one").0, "403 Forbidden");
        assert_eq!(login(&g, "the right one").0, "200 OK");
        audit.flush();
        // Newest first.
        let lines = audit.newest(10);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0]["action"], "login");
        assert_eq!(lines[0]["user"], "lan-password");
        assert_eq!(lines[0]["ok"], true);
        assert_eq!(lines[1]["action"], "login");
        assert_eq!(lines[1]["user"], "");
        assert_eq!(lines[1]["error"], "wrong password");
        assert_eq!(lines[1]["peer"], "10.0.0.9");
        assert!(!format!("{lines:?}").contains("a wrong one"));
    }

    /// A login is answered whatever token came with it: the token isn't looked at first.
    #[test]
    fn a_login_goes_before_a_token() {
        let (g, _) = gate(Some("the right one"));
        let g = g.with_tokens(TokenCheck::builder("node").build());
        let body = r#"{"password":"the right one"}"#;
        let mut r = request("POST", "/api/v1/login", body, None);
        r.headers
            .insert("authorization".into(), "Bearer not-a-token".into());
        let a = crate::lan::front(Some(&g), r, &|_| {}, |_, _| Response::json("{}"));
        assert_eq!(a.status, "200 OK");
    }

    /// A push channel opened with no login waits for a token only where one can be
    /// checked; a token refused on it is in the log.
    #[test]
    fn a_channel_waits_for_a_token_only_where_one_can_be_checked() {
        let in_site = Arc::new(AtomicBool::new(false));
        let s = in_site.clone();
        let check = TokenCheck::builder("node")
            .keys(move || {
                s.load(Ordering::Relaxed).then(|| SiteKeys {
                    ca_public: [7; 32],
                    site: "site".into(),
                    machine: "machine".into(),
                    options: Arc::default(),
                })
            })
            .build();
        let g = gate(None).0.with_tokens(check);
        let mut r = request("GET", "/api/v1/events", "", None);
        r.headers.insert("upgrade".into(), "websocket".into());
        let refused = g.who(&r).unwrap_err();
        assert!(refused.status.starts_with("401"));
        in_site.store(true, Ordering::Relaxed);
        assert!(!g.who(&r).unwrap().ready(), "waits for its token");
        r.query = "token=not-a-token".into();
        let said = Mutex::new(Vec::new());
        let log = |l: &str| said.lock_ok().push(l.to_owned());
        let a = crate::lan::front(Some(&g), r, &log, |_, _| Response::json("{}"));
        assert!(a.status.starts_with("401"));
        let said = said.into_inner().unwrap();
        assert!(
            said[0].starts_with("token refused from 10.0.0.9"),
            "{said:?}"
        );
        assert!(!said[0].contains("not-a-token"));
    }
}
