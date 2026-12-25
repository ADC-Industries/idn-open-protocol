//! What keeps a password or PIN from being guessed, one copy for every IDN server: failed
//! logins per address and per name ([`Logins`]), a PIN's wrong tries in a row
//! ([`PinLock`]), and how many password checks run at once ([`PasswordChecks`]). Each
//! counts a try before its slow check, in the same step as the limit, so tries sent at
//! the same time can't all slip under it (seven overlapping wrong passwords were all let
//! through once, and a PIN's 5 a minute became ~32).

use idn_common::sync::LockOk as _;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How many failed logins [`Logins`] lets through, and for how long it counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginLimits {
    /// Failed tries (and tries still being checked) one address may have in `window`.
    pub per_address: usize,
    /// Failed tries one user name may have in `window` from all addresses together (a
    /// guess spread over many addresses; a password without a user name, as a LAN
    /// password, is the name ""). Higher than `per_address`: anyone can use up a name's
    /// count, and its owner is then kept out too (not on an address it logged in from
    /// lately, nor on this machine).
    pub per_name: usize,
    /// The time the tries are counted over.
    pub window: Duration,
    /// How long an address that logged in as a name stays past that name's limit: someone
    /// using up a name's count (tries from many addresses) doesn't keep its owner out on
    /// the address they use.
    pub known_for: Duration,
    /// How many tries from one address (an IPv6 one's /64) may wait at once for others of
    /// theirs to be checked ([`Logins::check_in_turn`]), and eight times as many from all
    /// addresses together: one more is refused as [`LoginRefused::Busy`].
    pub waiting: usize,
}

impl Default for LoginLimits {
    /// 5 an address and 20 a name in a minute; an address that logged in as a name
    /// passes that name's limit for a day. 32 tries of an address wait at once.
    fn default() -> Self {
        LoginLimits {
            per_address: 5,
            per_name: 20,
            window: Duration::from_secs(60),
            known_for: Duration::from_secs(24 * 3600),
            waiting: 32,
        }
    }
}

/// Why [`Logins::check`] (and its kin) refused a login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginRefused {
    /// No such user, or the wrong password (the try stays counted).
    Wrong,
    /// Too many wrong tries lately, from the address or for the name: not checked
    /// (answered 429, so a right password isn't called wrong).
    TooMany,
    /// No check could be made now: no turn in time, too many waiting, or the check failed
    /// to run ([`NoCheck`]). Not the caller's fault, and not counted (answered 503 with
    /// [`LOGIN_BUSY`]).
    Busy,
}

/// What a person is told of a login refused as [`LoginRefused::Busy`].
pub const LOGIN_BUSY: &str = "busy: try again in a moment";

/// What a login's check says: `Some`/`true` right, `None`/`false` wrong, or (a check
/// with its own limits, as Voice's host) a [`LoginRefused`] of its own.
pub trait LoginVerdict<T> {
    /// The check's answer as right (`Ok`) or refused.
    fn verdict(self) -> Result<T, LoginRefused>;
}

impl<T> LoginVerdict<T> for Option<T> {
    fn verdict(self) -> Result<T, LoginRefused> {
        self.ok_or(LoginRefused::Wrong)
    }
}

impl LoginVerdict<()> for bool {
    fn verdict(self) -> Result<(), LoginRefused> {
        self.then_some(()).ok_or(LoginRefused::Wrong)
    }
}

impl<T> LoginVerdict<T> for Result<T, LoginRefused> {
    fn verdict(self) -> Result<T, LoginRefused> {
        self
    }
}

/// What a failure is counted against.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    /// One address (an IPv4-mapped one as its IPv4 address), at the address's limit.
    Addr(IpAddr),
    /// An IPv6 address's /64 ([`address_key`]), at the name's (higher) limit: one host can
    /// take any number of addresses in its /64, yet a LAN's clients share one, so one
    /// phone's wrong tries mustn't lock the whole LAN out.
    Net(IpAddr),
    Name(String),
}

/// An address as the login limits count it: an IPv4 address (an IPv4-mapped IPv6 one as
/// that IPv4 address) itself, an IPv6 address by its /64 (one host can take any number of
/// addresses in its /64, so counting each alone would let it pass the limit).
pub fn address_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(a) => IpAddr::V4(a),
        IpAddr::V6(a) => {
            let s = a.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// Connections held at once, in all and from one address ([`address_key`]): a server
/// takes a [`ConnSlot`] for each and refuses one when none is left. Cheap to clone (one
/// count shared).
#[derive(Clone)]
pub struct ConnSlots {
    held: Arc<Mutex<(usize, HashMap<IpAddr, usize>)>>,
    total: usize,
    each: usize,
}

/// One connection counted by [`ConnSlots`] until dropped.
pub struct ConnSlot {
    held: Arc<Mutex<(usize, HashMap<IpAddr, usize>)>>,
    key: IpAddr,
}

/// Why [`ConnSlots::take_with`] refused a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Full {
    /// The connections in all are at their cap.
    All,
    /// Those from its address are.
    Address,
}

impl ConnSlots {
    /// At most `total` connections at once, `each` from one address.
    pub fn new(total: usize, each: usize) -> Self {
        ConnSlots {
            held: Arc::default(),
            total,
            each,
        }
    }

    /// A slot for a connection from `ip`; `None`: full, refuse it.
    pub fn take(&self, ip: IpAddr) -> Option<ConnSlot> {
        self.take_with(ip, self.total, self.each).ok()
    }

    /// [`take`](Self::take) with caps of the caller's for this connection: at most `total`
    /// in all (a server keeping some for this machine's own gives others less) and `each`
    /// from its address, each at most this set's own (`usize::MAX`: this set's).
    pub fn take_with(&self, ip: IpAddr, total: usize, each: usize) -> Result<ConnSlot, Full> {
        let key = address_key(ip);
        let mut h = self.held.lock_ok();
        let mine = h.1.get(&key).copied().unwrap_or(0);
        if h.0 >= total.min(self.total) {
            return Err(Full::All);
        }
        if mine >= each.min(self.each) {
            return Err(Full::Address);
        }
        h.0 += 1;
        h.1.insert(key, mine + 1);
        Ok(ConnSlot {
            held: self.held.clone(),
            key,
        })
    }

    /// Connections held now.
    pub fn held(&self) -> usize {
        self.held.lock_ok().0
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        let mut h = self.held.lock_ok();
        h.0 -= 1;
        if let Some(n) = h.1.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                h.1.remove(&self.key);
            }
        }
    }
}

/// Whether a login comes from this machine (loopback, an IPv4-mapped one too): never
/// refused for a name's count, so a guess from the network can't lock the local panel or
/// tray out.
fn is_local(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// What a try from `ip` is counted against: the address, and an IPv6 address's /64 too.
fn addrs(ip: IpAddr) -> Vec<Key> {
    let ip = ip.to_canonical();
    match ip {
        IpAddr::V4(_) => vec![Key::Addr(ip)],
        IpAddr::V6(_) => vec![Key::Addr(ip), Key::Net(address_key(ip))],
    }
}

/// Failed logins per address and per user name: past the [`LoginLimits`] within its
/// window, that address (or name) is refused until its oldest failure is out of the
/// window. A right password takes back its own try (not the address's other failures: a
/// valid account's login between guesses at other names would wipe them), and lets that
/// address past the name's limit for [`LoginLimits::known_for`]. Each address is counted
/// at the address's limit, and an IPv6 address's /64 at the name's; this machine's own
/// logins are never held to a name's limit.
///
/// The tries being checked and the failures together never pass a limit, so tries sent at
/// once can't slip under it. One that finds the limit filled by tries still being checked
/// waits for one of them to end ([`check_in_turn`](Self::check_in_turn)): many right
/// logins at once from one address all get in. Only failures refuse as
/// [`LoginRefused::TooMany`].
pub struct Logins {
    limits: LoginLimits,
    failures: Mutex<HashMap<Key, Tries>>,
    /// Told each time a try's check ends.
    ended: tokio::sync::Notify,
    /// The tries waiting for another's check to end.
    line: ConnSlots,
    /// (address, name) that logged in, and when.
    known: Mutex<HashMap<(IpAddr, String), Instant>>,
}

/// What is counted against one [`Key`].
#[derive(Default)]
struct Tries {
    /// When each failure was.
    failed: VecDeque<Instant>,
    /// Tries whose check hasn't ended.
    checking: usize,
}

impl Tries {
    fn all(&self) -> usize {
        self.failed.len() + self.checking
    }
}

/// A try being checked, counted against its keys until dropped; then a failure if it was
/// `tried` (also when its check panicked or its caller stopped waiting for it), else
/// nothing.
struct Try<'a> {
    logins: &'a Logins,
    keys: Vec<Key>,
    tried: bool,
}

impl Drop for Try<'_> {
    fn drop(&mut self) {
        {
            let mut f = self.logins.failures.lock_ok();
            for k in &self.keys {
                let Some(t) = f.get_mut(k) else { continue };
                t.checking = t.checking.saturating_sub(1);
                if self.tried {
                    t.failed.push_back(Instant::now());
                }
                if t.all() == 0 {
                    f.remove(k);
                }
            }
        }
        self.logins.ended.notify_waiters();
    }
}

/// Whether a try may be checked now.
enum Room<'a> {
    Taken(Try<'a>),
    /// Not until another try's check ends.
    Later,
    /// The failures alone fill a limit.
    Full,
}

impl Default for Logins {
    fn default() -> Self {
        Logins::new(LoginLimits::default())
    }
}

impl Logins {
    /// Logins counted with `limits`.
    pub fn new(limits: LoginLimits) -> Self {
        Logins {
            limits,
            failures: Mutex::default(),
            ended: tokio::sync::Notify::new(),
            line: ConnSlots::new(limits.waiting.saturating_mul(8), limits.waiting),
            known: Mutex::default(),
        }
    }

    /// A name as it is counted: trimmed, any case the same ("" for a password without a
    /// user name, which is one account too).
    fn name_key(name: &str) -> Key {
        Key::Name(name.trim().to_lowercase())
    }

    fn limit(&self, k: &Key) -> usize {
        match k {
            Key::Addr(_) => self.limits.per_address,
            Key::Net(_) | Key::Name(_) => self.limits.per_name,
        }
    }

    /// Drops failures older than the window, and keys left with none (else addresses that
    /// stopped trying are kept for ever).
    fn forget_old(&self, f: &mut HashMap<Key, Tries>) {
        let window = self.limits.window;
        f.retain(|_, t| {
            while t.failed.front().is_some_and(|at| at.elapsed() > window) {
                t.failed.pop_front();
            }
            t.all() > 0
        });
    }

    /// Whether `ip` may try now (nothing counted: see [`attempt`](Self::attempt)).
    pub fn allowed(&self, ip: IpAddr) -> bool {
        let mut f = self.failures.lock_ok();
        self.forget_old(&mut f);
        addrs(ip)
            .iter()
            .all(|k| f.get(k).is_none_or(|t| t.all() < self.limit(k)))
    }

    /// Counts a try against every key, if each is under its limit: whether it may go on.
    fn count(&self, keys: &[Key]) -> bool {
        let mut f = self.failures.lock_ok();
        self.forget_old(&mut f);
        if keys
            .iter()
            .any(|k| f.get(k).is_some_and(|t| t.all() >= self.limit(k)))
        {
            return false;
        }
        let now = Instant::now();
        for k in keys {
            f.entry(k.clone()).or_default().failed.push_back(now);
        }
        true
    }

    /// Whether `ip` may try now, counting this try as a failure until
    /// [`succeeded`](Self::succeeded) says otherwise: the check and the count in one step.
    pub fn attempt(&self, ip: IpAddr) -> bool {
        self.count(&addrs(ip))
    }

    /// [`attempt`](Self::attempt) for user `name` too: refused when either the address or
    /// the name is over its limit (then neither is counted). An address that logged in as
    /// the name lately, and this machine, are held to the address's limit only.
    pub fn attempt_as(&self, ip: IpAddr, name: &str) -> bool {
        self.count(&self.keys(ip, Some(name)))
    }

    /// What a try from `ip` as `name` counts against: the name too, unless this address
    /// logged in as it lately or is this machine (then the address's own limit only).
    fn keys(&self, ip: IpAddr, name: Option<&str>) -> Vec<Key> {
        let mut keys = addrs(ip);
        if let Some(n) = name
            && !is_local(ip)
            && !self.knows(ip, n)
        {
            keys.push(Self::name_key(n));
        }
        keys
    }

    fn knows(&self, ip: IpAddr, name: &str) -> bool {
        let Key::Name(n) = Self::name_key(name) else {
            return false;
        };
        let mut k = self.known.lock_ok();
        k.retain(|_, at| at.elapsed() <= self.limits.known_for);
        k.contains_key(&(ip.to_canonical(), n))
    }

    /// Takes back the newest try counted against `key` (this one's).
    fn take_back(f: &mut HashMap<Key, Tries>, key: &Key) {
        if let Some(t) = f.get_mut(key) {
            t.failed.pop_back();
            if t.all() == 0 {
                f.remove(key);
            }
        }
    }

    /// A failure counted afterwards (for a check not made through
    /// [`attempt`](Self::attempt)).
    pub fn failed(&self, ip: IpAddr) {
        let mut f = self.failures.lock_ok();
        for k in addrs(ip) {
            f.entry(k).or_default().failed.push_back(Instant::now());
        }
    }

    /// The right password from `ip`: its own try taken back.
    pub fn succeeded(&self, ip: IpAddr) {
        let mut f = self.failures.lock_ok();
        for k in addrs(ip) {
            Self::take_back(&mut f, &k);
        }
    }

    /// The right password for `name` from `ip`: its own try taken back from both counts,
    /// and the address known for the name.
    pub fn succeeded_as(&self, ip: IpAddr, name: &str) {
        let key = Self::name_key(name);
        {
            let mut f = self.failures.lock_ok();
            for k in addrs(ip) {
                Self::take_back(&mut f, &k);
            }
            Self::take_back(&mut f, &key);
        }
        if let Key::Name(n) = key {
            self.known
                .lock_ok()
                .insert((ip.to_canonical(), n), Instant::now());
        }
    }
}

/// A login whole: the try counted (refused, unchecked, when over a limit), the check,
/// and a try not found wrong taken back. Every password login goes through one of these, so a
/// new login path can't forget the limiter (each had "attempt, verify, succeeded" wired
/// by hand; refactor 2026-12-02). `name`: counted per name too ([`attempt_as`](
/// Self::attempt_as)); `None`: per address only.
impl Logins {
    /// The try counted, if there is room for it: the look and the count in one step.
    fn take(&self, ip: IpAddr, name: Option<&str>) -> Room<'_> {
        let keys = self.keys(ip, name);
        let mut f = self.failures.lock_ok();
        self.forget_old(&mut f);
        let over =
            |n: fn(&Tries) -> usize| keys.iter().any(|k| f.get(k).map_or(0, n) >= self.limit(k));
        if over(|t| t.failed.len()) {
            return Room::Full;
        }
        if over(Tries::all) {
            return Room::Later;
        }
        for k in &keys {
            f.entry(k.clone()).or_default().checking += 1;
        }
        Room::Taken(Try {
            logins: self,
            keys,
            tried: false,
        })
    }

    /// [`take`](Self::take), waiting while only tries still being checked are in the way
    /// (for ever: the caller sets the time). Refused as `TooMany` once failures fill a
    /// limit, and as `Busy` when the address has too many waiting already.
    async fn take_waiting(&self, ip: IpAddr, name: Option<&str>) -> Result<Try<'_>, LoginRefused> {
        let mut in_line = None;
        loop {
            // (Made before the look: a try that ends in between wakes it too.)
            let ended = self.ended.notified();
            match self.take(ip, name) {
                Room::Taken(t) => return Ok(t),
                Room::Full => return Err(LoginRefused::TooMany),
                Room::Later => {}
            }
            if in_line.is_none() {
                in_line = Some(self.line.take(ip).ok_or(LoginRefused::Busy)?);
            }
            ended.await;
        }
    }

    /// The end of try `t` with what its check said: only a wrong password stays counted,
    /// and only a right one makes the address known for the name.
    fn end<T>(
        &self,
        ip: IpAddr,
        name: Option<&str>,
        mut t: Try<'_>,
        r: Result<T, LoginRefused>,
    ) -> Result<T, LoginRefused> {
        t.tried = matches!(r, Err(LoginRefused::Wrong));
        if r.is_ok()
            && let Some(n) = name
            && let Key::Name(k) = Self::name_key(n)
        {
            self.known
                .lock_ok()
                .insert((ip.to_canonical(), k), Instant::now());
        }
        r
    }

    /// A try checked on this thread at once: `Busy` where it would have to wait for
    /// another's check.
    fn check_now<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        name: Option<&str>,
        verify: impl FnOnce() -> V,
    ) -> Result<T, LoginRefused> {
        let mut t = match self.take(ip, name) {
            Room::Taken(t) => t,
            Room::Later => return Err(LoginRefused::Busy),
            Room::Full => return Err(LoginRefused::TooMany),
        };
        // (Counted if `verify` panics.)
        t.tried = true;
        let r = verify().verdict();
        self.end(ip, name, t, r)
    }

    /// A password login from `ip` (per address only): `verify` (the slow check) only when
    /// under the limit. A password without a user name (a LAN password) is
    /// [`check_as`](Self::check_as) with the name "", so it has the name's limit too.
    /// Never waits for another try's check (refused as [`LoginRefused::Busy`] instead):
    /// for a check made within a turn of another part's, which a wait would hold.
    pub fn check<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        verify: impl FnOnce() -> V,
    ) -> Result<T, LoginRefused> {
        self.check_now(ip, None, verify)
    }

    /// [`check`](Self::check) as user `name` (per address and per name).
    pub fn check_as<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        name: &str,
        verify: impl FnOnce() -> V,
    ) -> Result<T, LoginRefused> {
        self.check_now(ip, Some(name), verify)
    }

    /// A password login from `ip` (as user `name`: per name too) on this thread (one of its
    /// own, as [`PasswordChecks::run_blocking`]'s): the try counted, then `verify` (the slow
    /// check) in a turn of `checks`. While other tries still being checked fill a limit it
    /// waits for them, then for its turn, no longer than the longest wait of `checks` in
    /// all: past that it is [`LoginRefused::Busy`]. A try over a limit is refused at once,
    /// and never waits for a turn.
    pub fn check_in_turn<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        name: Option<&str>,
        checks: &PasswordChecks,
        verify: impl FnOnce() -> V,
    ) -> Result<T, LoginRefused> {
        let since = Instant::now();
        let t =
            wait_on(self.take_waiting(ip, name), checks.wait).unwrap_or(Err(LoginRefused::Busy))?;
        let left = checks.wait.saturating_sub(since.elapsed());
        let r = checks.run_blocking_within(left, verify).verdict();
        self.end(ip, name, t, r)
    }

    /// [`check_in_turn`](Self::check_in_turn) from async code, `verify` on a blocking thread
    /// (as [`PasswordChecks::run`]). A caller that stops waiting before its turn leaves
    /// nothing counted; during its check, a failure.
    pub async fn check_in_turn_async<T, V: LoginVerdict<T> + Send + 'static>(
        &self,
        ip: IpAddr,
        name: Option<&str>,
        checks: &PasswordChecks,
        verify: impl FnOnce() -> V + Send + 'static,
    ) -> Result<T, LoginRefused> {
        let since = Instant::now();
        let mut t = tokio::time::timeout(checks.wait, self.take_waiting(ip, name))
            .await
            .unwrap_or(Err(LoginRefused::Busy))?;
        let left = checks.wait.saturating_sub(since.elapsed());
        let Ok(turn) = checks.turn(left).await else {
            return Err(LoginRefused::Busy);
        };
        t.tried = true;
        let r = PasswordChecks::run_in(turn, verify).await.verdict();
        self.end(ip, name, t, r)
    }
}

/// A PIN's wrong tries in a row (simple mode's, §N.20; the Node's panel PIN): `tries`
/// wrong in a row and every try is refused for `wait`, the right one too; the right one
/// before that clears the count. Each try is counted before its (slow) check, and the
/// check made outside the lock.
pub struct PinLock {
    tries: u32,
    wait: Duration,
    /// Tries in a row not yet found right, and since when all are refused.
    state: Mutex<(u32, Option<Instant>)>,
}

impl Default for PinLock {
    /// 5 wrong in a row: a minute's wait.
    fn default() -> Self {
        PinLock::new(5, Duration::from_secs(60))
    }
}

impl PinLock {
    /// `tries` (at least 1) wrong in a row lock it for `wait`.
    pub fn new(tries: u32, wait: Duration) -> Self {
        PinLock {
            tries: tries.max(1),
            wait,
            state: Mutex::default(),
        }
    }

    /// Counts a try, as wrong until [`succeeded`](Self::succeeded): `Err` with why while
    /// locked. The try that reaches the limit locks it, and is still checked.
    pub fn attempt(&self) -> Result<(), String> {
        let mut s = self.state.lock_ok();
        if let Some(t) = s.1 {
            if t.elapsed() < self.wait {
                return Err(format!(
                    "too many wrong PINs: wait {}",
                    wait_text(self.wait)
                ));
            }
            *s = (0, None);
        }
        s.0 += 1;
        if s.0 >= self.tries {
            *s = (0, Some(Instant::now()));
        }
        Ok(())
    }

    /// The right PIN: the count cleared, and the lock its last try set.
    pub fn succeeded(&self) {
        *self.state.lock_ok() = (0, None);
    }

    /// A try: [`attempt`](Self::attempt), then `right` (the slow check), then the count
    /// cleared or `Err("wrong PIN")`.
    pub fn check(&self, right: impl FnOnce() -> bool) -> Result<(), String> {
        self.attempt()?;
        if right() {
            self.succeeded();
            Ok(())
        } else {
            Err("wrong PIN".into())
        }
    }
}

/// A wait as said to a person: "a minute", "5 minutes", "30 seconds".
fn wait_text(d: Duration) -> String {
    match d.as_secs() {
        60 => "a minute".into(),
        s if s >= 120 && s % 60 == 0 => format!("{} minutes", s / 60),
        1 => "a second".into(),
        s => format!("{} seconds", s.max(1)),
    }
}

/// How many password checks (Argon2id: tens of milliseconds of a core and ~19 MiB each)
/// run at once: more wait their turn, so logins sent together can't take the machine's
/// memory. A turn is waited for [`LONGEST_WAIT`](Self::LONGEST_WAIT) at most. Each part
/// that checks passwords keeps its own, made and dropped with it. (One for the whole
/// process let a flood of logins at one part hold up the logins at every other.)
pub struct PasswordChecks {
    turns: Arc<tokio::sync::Semaphore>,
    /// How long a check waits for its turn before it is refused.
    wait: Duration,
}

/// Why [`PasswordChecks`] has no answer from a check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoCheck {
    /// No turn came in time: nothing was checked.
    Busy,
    /// The check panicked: whether the password is right isn't known.
    Failed,
}

/// Runs `check`, a panic in it caught ([`NoCheck::Failed`]): for a check made outside
/// [`PasswordChecks`], or within its turn but inside a [`Logins`] of its own.
pub fn caught<T>(check: impl FnOnce() -> T) -> Result<T, NoCheck> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(check)).map_err(|_| NoCheck::Failed)
}

/// A check that ran says what it says; one that got no turn, or panicked, is
/// [`Busy`](LoginRefused::Busy) (its try taken back: no password was found wrong).
impl<T, V: LoginVerdict<T>> LoginVerdict<T> for Result<V, NoCheck> {
    fn verdict(self) -> Result<T, LoginRefused> {
        match self {
            Ok(v) => v.verdict(),
            Err(NoCheck::Busy | NoCheck::Failed) => Err(LoginRefused::Busy),
        }
    }
}

impl Default for PasswordChecks {
    fn default() -> Self {
        PasswordChecks::new(Self::DEFAULT)
    }
}

impl PasswordChecks {
    /// Checks at once unless said otherwise.
    pub const DEFAULT: usize = 4;

    /// How long a check waits for its turn unless said otherwise.
    pub const LONGEST_WAIT: Duration = Duration::from_secs(10);

    /// At most `permits` (at least 1) checks at once.
    pub fn new(permits: usize) -> Self {
        PasswordChecks {
            turns: Arc::new(tokio::sync::Semaphore::new(permits.max(1))),
            wait: Self::LONGEST_WAIT,
        }
    }

    /// These with `wait` as the longest wait for a turn.
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Runs `check` on a blocking thread once its turn comes, from async code (on a runtime
    /// with its timer on): its answer, or why there is none.
    pub async fn run<T: Send + 'static>(
        &self,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, NoCheck> {
        let turn = self.turn(self.wait).await?;
        Self::run_in(turn, check).await
    }

    /// A turn, waited for `wait` at most.
    async fn turn(&self, wait: Duration) -> Result<tokio::sync::OwnedSemaphorePermit, NoCheck> {
        match tokio::time::timeout(wait, self.turns.clone().acquire_owned()).await {
            Ok(Ok(turn)) => Ok(turn),
            // (The turns are never closed.)
            Ok(Err(_)) | Err(_) => Err(NoCheck::Busy),
        }
    }

    /// `check` on a blocking thread, in `turn`. The turn goes into the blocking task: a
    /// caller that stops waiting (a client gone mid-login) can't free it while the check
    /// still runs.
    async fn run_in<T: Send + 'static>(
        turn: tokio::sync::OwnedSemaphorePermit,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, NoCheck> {
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            check()
        })
        .await
        .map_err(|_| NoCheck::Failed)
    }

    /// Runs `check` on this thread once its turn comes (a thread of its own: a web
    /// connection's; not an async task, which would hold its runtime's thread waiting);
    /// [`NoCheck::Busy`] when none came in time, [`NoCheck::Failed`] when it panicked. (The
    /// panic ended the connection's thread, and the try stayed counted.)
    pub fn run_blocking<T>(&self, check: impl FnOnce() -> T) -> Result<T, NoCheck> {
        self.run_blocking_within(self.wait, check)
    }

    /// [`run_blocking`](Self::run_blocking) with `wait` as the longest wait.
    fn run_blocking_within<T>(
        &self,
        wait: Duration,
        check: impl FnOnce() -> T,
    ) -> Result<T, NoCheck> {
        let Some(Ok(_turn)) = wait_on(self.turns.acquire(), wait) else {
            return Err(NoCheck::Busy);
        };
        caught(check)
    }
}

/// `f` waited for on this thread, `most` at the longest (then `None`), the thread parked
/// until it is woken (tokio's semaphore needs no runtime).
fn wait_on<F: std::future::Future>(f: F, most: Duration) -> Option<F::Output> {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    let since = Instant::now();
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return Some(v);
        }
        let left = most.saturating_sub(since.elapsed());
        if left.is_zero() {
            return None;
        }
        std::thread::park_timeout(left);
    }
}

#[cfg(test)]
mod tests;
