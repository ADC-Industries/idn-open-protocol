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
    /// Too many tries lately, from the address or for the name: not checked (answered
    /// 429, so a right password isn't called wrong; bug run 2026-12-02).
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
    /// phone's wrong tries mustn't lock the whole LAN out (bug run S).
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

    /// A right one's try taken back from the counts it was made on only (bug run
    /// 2026-12-02: taking one back from a name it wasn't counted on removed another's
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
/// memory. One for a server's logins, or [`shared`](Self::shared) for the process.
pub struct PasswordChecks(Arc<tokio::sync::Semaphore>);

impl Default for PasswordChecks {
    fn default() -> Self {
        PasswordChecks::new(Self::DEFAULT)
    }
}

impl PasswordChecks {
    /// Checks at once unless said otherwise.
    pub const DEFAULT: usize = 4;

    /// At most `permits` (at least 1) checks at once.
    pub fn new(permits: usize) -> Self {
        PasswordChecks(Arc::new(tokio::sync::Semaphore::new(permits.max(1))))
    }

    /// The process's own ([`DEFAULT`](Self::DEFAULT) at once), for servers that keep none.
    pub fn shared() -> &'static PasswordChecks {
        static SHARED: std::sync::OnceLock<PasswordChecks> = std::sync::OnceLock::new();
        SHARED.get_or_init(PasswordChecks::default)
    }

    /// Runs `check` on a blocking thread once its turn comes, from async code: its
    /// answer, `None` if it panicked.
    pub async fn run<T: Send + 'static>(
        &self,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        // The turn goes into the blocking task: a caller that stops waiting (a client gone
        // mid-login) can't free it while the check still runs (bug run 2026-12).
        let turn = self.0.clone().acquire_owned().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            check()
        })
        .await
        .ok()
    }

    /// Runs `check` on this thread once its turn comes (a thread of its own: a web
    /// connection's; not an async task, which would hold its runtime's thread waiting).
    pub fn run_blocking<T>(&self, check: impl FnOnce() -> T) -> T {
        let _turn = wait_on(self.0.acquire());
        check()
    }
}

/// `f` waited for on this thread, the thread parked until it is woken (tokio's semaphore
/// needs no runtime).
fn wait_on<F: std::future::Future>(f: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut f = std::pin::pin!(f);
    loop {
        if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn five_failures_block_an_address_for_the_window() {
        let l = Logins::default();
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        for _ in 0..5 {
            assert!(l.allowed(ip));
            l.failed(ip);
        }
        assert!(!l.allowed(ip));
        assert!(!l.attempt(ip));
        assert!(l.allowed("192.168.1.6".parse().unwrap()));
        l.succeeded(ip);
        assert!(l.allowed(ip));
        // Counted before the check; over when the window has passed.
        let l = Logins::new(LoginLimits {
            per_address: 2,
            per_name: 10,
            window: Duration::from_millis(100),
            ..LoginLimits::default()
        });
        assert!(l.attempt(ip) && l.attempt(ip));
        assert!(!l.attempt(ip), "two tries still being checked count");
        std::thread::sleep(Duration::from_millis(150));
        assert!(l.attempt(ip));
    }

    #[test]
    fn a_name_is_counted_over_every_address() {
        let l = Logins::new(LoginLimits {
            per_address: 2,
            per_name: 3,
            window: Duration::from_secs(60),
            ..LoginLimits::default()
        });
        let a = |n: u8| IpAddr::from([10, 0, 0, n]);
        assert!(l.attempt_as(a(1), "Admin"));
        assert!(l.attempt_as(a(2), "admin "));
        assert!(l.attempt_as(a(3), "ADMIN"));
        assert!(
            !l.attempt_as(a(4), "admin"),
            "the name's limit, from a fresh address"
        );
        assert!(l.attempt_as(a(4), "sam"), "another name");
        assert!(
            l.attempt(a(4)),
            "the refused try wasn't counted against the address"
        );
        assert!(!l.attempt_as(a(4), "lee"), "the address's limit");
        // The right password takes back its own try; its address then passes the name's
        // limit (others using up the name's count don't keep its owner out).
        l.succeeded_as(a(1), "admin");
        assert!(
            l.attempt_as(a(5), "admin"),
            "its try taken back: one more for others"
        );
        assert!(!l.attempt_as(a(6), "admin"), "the name's limit for others");
        assert!(
            l.attempt_as(a(1), "admin"),
            "its owner's address still gets through"
        );
    }

    #[test]
    fn a_login_takes_back_its_own_try_only() {
        let l = Logins::new(LoginLimits {
            per_address: 3,
            ..LoginLimits::default()
        });
        let ip = IpAddr::from([10, 0, 0, 9]);
        // Two wrong guesses at other names, then a valid account's login: the guesses stay.
        assert!(l.attempt_as(ip, "alice") && l.attempt_as(ip, "bob"));
        assert!(l.attempt_as(ip, "viewer"));
        l.succeeded_as(ip, "viewer");
        assert!(l.attempt_as(ip, "carol"));
        assert!(
            !l.attempt_as(ip, "dave"),
            "two guesses + carol: the address's limit"
        );
    }

    #[test]
    fn a_login_whole_counts_checks_and_takes_back() {
        let l = Logins::new(LoginLimits {
            per_address: 2,
            per_name: 3,
            ..LoginLimits::default()
        });
        let a = |n: u8| IpAddr::from([10, 0, 1, n]);
        // Wrong: counted; right: its own try taken back.
        assert_eq!(l.check(a(1), || false), Err(LoginRefused::Wrong));
        assert_eq!(l.check(a(1), || Some(7)), Ok(7));
        assert_eq!(l.check(a(1), || None::<()>), Err(LoginRefused::Wrong));
        // Over the limit: refused, and not checked.
        assert_eq!(
            l.check(a(1), || -> bool { panic!("checked while over the limit") }),
            Err(LoginRefused::TooMany)
        );
        // Per name too: three wrong for "admin" from three addresses, then refused from a
        // fourth; the check's own refusal passed through (its try not counted: no
        // password was checked).
        for n in 2..5 {
            assert_eq!(
                l.check_as(a(n), "admin", || false),
                Err(LoginRefused::Wrong)
            );
        }
        assert_eq!(
            l.check_as(a(5), "Admin", || true),
            Err(LoginRefused::TooMany)
        );
        assert_eq!(
            l.check_as(a(6), "sam", || Err::<(), _>(LoginRefused::TooMany)),
            Err(LoginRefused::TooMany)
        );
        assert_eq!(l.check_as(a(6), "sam", || true), Ok(()));
        // A known address's right login takes back only its own count, not someone
        // else's failure on the name (bug run 2026-12-02).
        let k = Logins::new(LoginLimits {
            per_name: 2,
            ..LoginLimits::default()
        });
        assert_eq!(k.check_as(a(1), "boss", || true), Ok(()));
        for n in 2..4 {
            assert_eq!(k.check_as(a(n), "boss", || false), Err(LoginRefused::Wrong));
        }
        assert_eq!(k.check_as(a(1), "boss", || true), Ok(()));
        assert_eq!(
            k.check_as(a(4), "boss", || true),
            Err(LoginRefused::TooMany)
        );
        // The check's own refusal doesn't make the address known for the name: the
        // name's limit still applies to it.
        let t = Logins::new(LoginLimits {
            per_name: 1,
            ..LoginLimits::default()
        });
        assert_eq!(
            t.check_as(a(9), "kit", || Err::<(), _>(LoginRefused::TooMany)),
            Err(LoginRefused::TooMany)
        );
        assert_eq!(t.check_as(a(8), "kit", || false), Err(LoginRefused::Wrong));
        assert_eq!(t.check_as(a(9), "kit", || true), Err(LoginRefused::TooMany));
        // From async code: the same.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let l = Logins::new(LoginLimits {
            per_address: 1,
            ..LoginLimits::default()
        });
        rt.block_on(async {
            assert_eq!(l.check_async(a(7), async { Some(1) }).await, Ok(1));
            assert_eq!(
                l.check_as_async(a(7), "lee", async { false }).await,
                Err(LoginRefused::Wrong)
            );
            assert_eq!(
                l.check_as_async(a(7), "lee", async { true }).await,
                Err(LoginRefused::TooMany)
            );
        });
    }

    #[test]
    fn ipv6_is_counted_by_address_and_by_its_64_and_mapped_ipv4_as_ipv4() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(address_key(ip("192.168.1.5")), ip("192.168.1.5"));
        assert_eq!(address_key(ip("::ffff:192.168.1.5")), ip("192.168.1.5"));
        assert_eq!(
            address_key(ip("2001:db8:1:2:aaaa:bbbb:cccc:dddd")),
            ip("2001:db8:1:2::")
        );
        let l = Logins::new(LoginLimits {
            per_address: 2,
            per_name: 4,
            ..LoginLimits::default()
        });
        // One address: its own limit.
        assert_eq!(
            l.check(ip("2001:db8:1:2::1"), || false),
            Err(LoginRefused::Wrong)
        );
        assert_eq!(
            l.check(ip("2001:db8:1:2::1"), || false),
            Err(LoginRefused::Wrong)
        );
        assert_eq!(
            l.check(ip("2001:db8:1:2::1"), || -> bool {
                panic!("checked over the limit")
            }),
            Err(LoginRefused::TooMany)
        );
        // Its neighbours on the LAN's /64 aren't locked out by it...
        assert!(l.allowed(ip("2001:db8:1:2::2")), "a neighbour in the /64");
        // ...but one host taking a new address in its /64 for each try meets the /64's
        // (the name's) limit.
        assert_eq!(
            l.check(ip("2001:db8:1:2::2"), || false),
            Err(LoginRefused::Wrong)
        );
        assert_eq!(
            l.check(ip("2001:db8:1:2::3"), || false),
            Err(LoginRefused::Wrong)
        );
        assert_eq!(
            l.check(ip("2001:db8:1:2::4"), || -> bool {
                panic!("checked over the limit")
            }),
            Err(LoginRefused::TooMany)
        );
        assert!(!l.allowed(ip("2001:db8:1:2:ffff::9")));
        assert!(l.allowed(ip("2001:db8:1:3::1")), "another /64");
        // The same IPv4 address written both ways is one address.
        assert_eq!(l.check(ip("10.0.0.1"), || false), Err(LoginRefused::Wrong));
        assert_eq!(
            l.check(ip("::ffff:10.0.0.1"), || false),
            Err(LoginRefused::Wrong)
        );
        assert!(!l.allowed(ip("10.0.0.1")));
        // Known per address: a login from one address of a /64 doesn't pass the name's
        // limit for the others.
        let k = Logins::new(LoginLimits {
            per_name: 1,
            ..LoginLimits::default()
        });
        assert_eq!(k.check_as(ip("2001:db8::1"), "", || true), Ok(()));
        assert_eq!(
            k.check_as(ip("10.0.2.1"), "", || false),
            Err(LoginRefused::Wrong)
        );
        assert_eq!(
            k.check_as(ip("10.0.2.2"), "", || true),
            Err(LoginRefused::TooMany)
        );
        assert_eq!(k.check_as(ip("2001:db8::1"), "", || true), Ok(()));
        assert_eq!(
            k.check_as(ip("2001:db8::77"), "", || true),
            Err(LoginRefused::TooMany)
        );
    }

    #[test]
    fn a_password_without_a_name_is_limited_over_every_address() {
        let l = Logins::new(LoginLimits {
            per_name: 3,
            ..LoginLimits::default()
        });
        let a = |n: u8| IpAddr::from([10, 0, 3, n]);
        // An address that logged in with the LAN password before the guessing.
        assert_eq!(l.check_as(a(1), "", || true), Ok(()));
        for n in 2..5 {
            assert_eq!(l.check_as(a(n), "", || false), Err(LoginRefused::Wrong));
        }
        // A new address is refused, unchecked; one known lately still gets in.
        assert_eq!(
            l.check_as(a(5), "", || -> bool {
                panic!("checked over the name's limit")
            }),
            Err(LoginRefused::TooMany)
        );
        assert_eq!(l.check_as(a(1), "", || true), Ok(()));
        // This machine is never refused for the name's count, written either way, but
        // still for its own address's count.
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let six: IpAddr = "::1".parse().unwrap();
        assert_eq!(l.check_as(mapped, "", || true), Ok(()));
        assert_eq!(l.check_as(six, "", || true), Ok(()));
        for _ in 0..5 {
            assert_eq!(l.check_as(local, "", || false), Err(LoginRefused::Wrong));
        }
        assert_eq!(l.check_as(mapped, "", || true), Err(LoginRefused::TooMany));
        // Its wrong tries don't add to the name's count either.
        let f = Logins::new(LoginLimits {
            per_name: 3,
            ..LoginLimits::default()
        });
        for _ in 0..5 {
            assert_eq!(f.check_as(local, "", || false), Err(LoginRefused::Wrong));
        }
        for n in 6..9 {
            assert_eq!(f.check_as(a(n), "", || false), Err(LoginRefused::Wrong));
        }
        assert_eq!(f.check_as(a(9), "", || true), Err(LoginRefused::TooMany));
    }

    #[test]
    fn a_pin_locks_after_its_tries_and_unlocks_after_the_wait() {
        let p = PinLock::new(3, Duration::from_millis(100));
        assert_eq!(p.check(|| false), Err("wrong PIN".into()));
        assert_eq!(p.check(|| false), Err("wrong PIN".into()));
        // The right one clears the count.
        assert_eq!(p.check(|| true), Ok(()));
        for _ in 0..3 {
            assert_eq!(p.check(|| false), Err("wrong PIN".into()));
        }
        // Locked: even the right one is refused, without being checked.
        let e = p.check(|| panic!("checked while locked")).unwrap_err();
        assert!(e.contains("wait"), "{e}");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(p.check(|| true), Ok(()));
        // Counted before the check: tries at once can't pass the limit.
        let p = Arc::new(PinLock::new(5, Duration::from_secs(60)));
        let checked = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (p, checked) = (p.clone(), checked.clone());
                std::thread::spawn(move || {
                    p.check(|| {
                        checked.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(50));
                        false
                    })
                })
            })
            .collect();
        for t in threads {
            assert!(t.join().unwrap().is_err());
        }
        assert_eq!(checked.load(Ordering::Relaxed), 5);
        assert_eq!(wait_text(Duration::from_secs(60)), "a minute");
        assert_eq!(wait_text(Duration::from_secs(300)), "5 minutes");
        assert_eq!(wait_text(Duration::from_secs(90)), "90 seconds");
    }

    #[test]
    fn password_checks_run_so_many_at_once() {
        let checks = Arc::new(PasswordChecks::new(2));
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let threads: Vec<_> = (0..6)
            .map(|i| {
                let (c, now, most) = (checks.clone(), now.clone(), most.clone());
                std::thread::spawn(move || {
                    c.run_blocking(|| {
                        let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(n, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(30));
                        now.fetch_sub(1, Ordering::SeqCst);
                        i
                    })
                })
            })
            .collect();
        let got: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert_eq!(got, 15);
        assert!(most.load(Ordering::SeqCst) <= 2, "at most two at once");
        // From async code: on a blocking thread, the same cap.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let checks = Arc::new(PasswordChecks::new(1));
        let ok = rt.block_on(async {
            let a = checks.run(|| 1);
            let b = checks.run(|| 2);
            let (a, b) = tokio::join!(a, b);
            a.unwrap() + b.unwrap()
        });
        assert_eq!(ok, 3);
        assert!(std::ptr::eq(
            PasswordChecks::shared(),
            PasswordChecks::shared()
        ));
    }

    #[test]
    fn password_check_keeps_its_turn_when_the_caller_stops_waiting() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let checks = PasswordChecks::new(1);
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        rt.block_on(async {
            let mut run = Box::pin(checks.run(move || {
                started_tx.send(()).unwrap();
                go_rx.recv().ok();
            }));
            // Wait until the check runs, then drop the caller (a client gone mid-login).
            let started = tokio::task::spawn_blocking(move || started_rx.recv());
            tokio::select! {
                _ = &mut run => panic!("the check ended before it was let go"),
                _ = started => {}
            }
            drop(run);
        });
        // The check still runs: its turn is still taken.
        assert_eq!(checks.0.available_permits(), 0, "turn freed while the check runs");
        go_tx.send(()).unwrap();
        // Given back once the check itself ends.
        while checks.0.available_permits() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
