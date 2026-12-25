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
}

impl Default for LoginLimits {
    /// 5 an address and 20 a name in a minute; an address that logged in as a name
    /// passes that name's limit for a day.
    fn default() -> Self {
        LoginLimits {
            per_address: 5,
            per_name: 20,
            window: Duration::from_secs(60),
            known_for: Duration::from_secs(24 * 3600),
        }
    }
}

/// Why [`Logins::check`] (and its kin) refused a login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginRefused {
    /// No such user, or the wrong password (the try stays counted).
    Wrong,
    /// Too many tries lately, from the address or for the name, or no check could be made
    /// ([`NoCheck`]): not checked (answered 429, so a right password isn't called wrong).
    TooMany,
}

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
/// Where many clients on one address log in at once (a machine's programs to the MQTT
/// broker), take a [`PasswordChecks`] turn first and [`attempt`](Self::attempt) in it:
/// the tries still being checked are then at most the turns, and the right password isn't
/// refused for tries of its own still running. Elsewhere attempt first, so a refused try
/// doesn't wait for a turn.
pub struct Logins {
    limits: LoginLimits,
    failures: Mutex<HashMap<Key, VecDeque<Instant>>>,
    /// (address, name) that logged in, and when.
    known: Mutex<HashMap<(IpAddr, String), Instant>>,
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
    fn forget_old(&self, f: &mut HashMap<Key, VecDeque<Instant>>) {
        let window = self.limits.window;
        f.retain(|_, q| {
            while q.front().is_some_and(|t| t.elapsed() > window) {
                q.pop_front();
            }
            !q.is_empty()
        });
    }

    /// Whether `ip` may try now (nothing counted: see [`attempt`](Self::attempt)).
    pub fn allowed(&self, ip: IpAddr) -> bool {
        let mut f = self.failures.lock_ok();
        self.forget_old(&mut f);
        addrs(ip)
            .iter()
            .all(|k| f.get(k).is_none_or(|q| q.len() < self.limit(k)))
    }

    /// Counts a try against every key, if each is under its limit: whether it may go on.
    fn count(&self, keys: &[Key]) -> bool {
        let mut f = self.failures.lock_ok();
        self.forget_old(&mut f);
        if keys
            .iter()
            .any(|k| f.get(k).is_some_and(|q| q.len() >= self.limit(k)))
        {
            return false;
        }
        let now = Instant::now();
        for k in keys {
            f.entry(k.clone()).or_default().push_back(now);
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
        self.count_as(ip, name).is_some()
    }

    /// [`attempt_as`](Self::attempt_as), saying whether the name was counted too (not
    /// when this address logged in as it lately, nor from this machine: then the
    /// address's own limit only); `None` when refused. One decision, so a login known in
    /// between can't make the take-back differ from the count.
    fn count_as(&self, ip: IpAddr, name: &str) -> Option<bool> {
        if is_local(ip) || self.knows(ip, name) {
            return self.count(&addrs(ip)).then_some(false);
        }
        let mut keys = addrs(ip);
        keys.push(Self::name_key(name));
        self.count(&keys).then_some(true)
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
    fn take_back(f: &mut HashMap<Key, VecDeque<Instant>>, key: &Key) {
        if let Some(q) = f.get_mut(key) {
            q.pop_back();
            if q.is_empty() {
                f.remove(key);
            }
        }
    }

    /// A failure counted afterwards (for a check not made through
    /// [`attempt`](Self::attempt)).
    pub fn failed(&self, ip: IpAddr) {
        let mut f = self.failures.lock_ok();
        for k in addrs(ip) {
            f.entry(k).or_default().push_back(Instant::now());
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
/// and a right one's try taken back. Every password login goes through one of these, so a
/// new login path can't forget the limiter (each had "attempt, verify, succeeded" wired
/// by hand; refactor 2026-12-02). `name`: counted per name too ([`attempt_as`](
/// Self::attempt_as)); `None`: per address only.
impl Logins {
    /// The try counted; whether its name was counted too (not when this address logged in
    /// as it lately: then only the address is).
    fn begin(&self, ip: IpAddr, name: Option<&str>) -> Result<bool, LoginRefused> {
        match name {
            Some(n) => self.count_as(ip, n),
            None => self.attempt(ip).then_some(false),
        }
        .ok_or(LoginRefused::TooMany)
    }

    /// A right one's try taken back from the counts it was made on only (
    /// taking one back from a name it wasn't counted on removed another's
    /// failure); a try the check refused unchecked (`TooMany` from within) taken back
    /// too: no password was checked. Only a right one makes the address known for the
    /// name.
    fn end<T>(
        &self,
        ip: IpAddr,
        name: Option<&str>,
        named: bool,
        r: Result<T, LoginRefused>,
    ) -> Result<T, LoginRefused> {
        if matches!(r, Ok(_) | Err(LoginRefused::TooMany)) {
            let mut f = self.failures.lock_ok();
            for k in addrs(ip) {
                Self::take_back(&mut f, &k);
            }
            if let Some(n) = name.filter(|_| named) {
                Self::take_back(&mut f, &Self::name_key(n));
            }
        }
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

    /// A password login from `ip` (per address only): `verify` (the slow check) only when
    /// under the limit. A password without a user name (a LAN password) is
    /// [`check_as`](Self::check_as) with the name "", so it has the name's limit too.
    pub fn check<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        verify: impl FnOnce() -> V,
    ) -> Result<T, LoginRefused> {
        let named = self.begin(ip, None)?;
        self.end(ip, None, named, verify().verdict())
    }

    /// [`check`](Self::check) as user `name` (per address and per name).
    pub fn check_as<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        name: &str,
        verify: impl FnOnce() -> V,
    ) -> Result<T, LoginRefused> {
        let named = self.begin(ip, Some(name))?;
        self.end(ip, Some(name), named, verify().verdict())
    }

    /// [`check`](Self::check) from async code: `verify` awaited only when under the limit
    /// (the try counted before it waits for a [`PasswordChecks`] turn, so a refused try
    /// doesn't wait for one).
    pub async fn check_async<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        verify: impl std::future::Future<Output = V>,
    ) -> Result<T, LoginRefused> {
        let named = self.begin(ip, None)?;
        self.end(ip, None, named, verify.await.verdict())
    }

    /// [`check_as`](Self::check_as) from async code (as [`check_async`](Self::check_async)).
    pub async fn check_as_async<T, V: LoginVerdict<T>>(
        &self,
        ip: IpAddr,
        name: &str,
        verify: impl std::future::Future<Output = V>,
    ) -> Result<T, LoginRefused> {
        let named = self.begin(ip, Some(name))?;
        self.end(ip, Some(name), named, verify.await.verdict())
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
/// [`TooMany`](LoginRefused::TooMany) (its try taken back: no password was found wrong).
impl<T, V: LoginVerdict<T>> LoginVerdict<T> for Result<V, NoCheck> {
    fn verdict(self) -> Result<T, LoginRefused> {
        match self {
            Ok(v) => v.verdict(),
            Err(NoCheck::Busy | NoCheck::Failed) => Err(LoginRefused::TooMany),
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
        // The turn goes into the blocking task: a caller that stops waiting (a client gone
        // mid-login) can't free it while the check still runs.
        let turn = match tokio::time::timeout(self.wait, self.turns.clone().acquire_owned()).await {
            Ok(Ok(turn)) => turn,
            // (The turns are never closed.)
            Ok(Err(_)) | Err(_) => return Err(NoCheck::Busy),
        };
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
        let Some(Ok(_turn)) = wait_on(self.turns.acquire(), self.wait) else {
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
