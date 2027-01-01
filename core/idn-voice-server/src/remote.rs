//! What Voice asks of the site ([`Host`]), in a program of its own: answered from what the
//! Site Manager last said, which a thread of its own asks anew every few seconds
//! ([`SiteSettings::refresh`]) and keeps on disk ([`FILE`]). So a Site Manager that restarts is
//! noticed by nobody signed in, and the Voice server itself can restart meanwhile.
//!
//! What is asked while Voice runs (who a session's cookie, key or token belongs to, the
//! users, their password stamps) never waits for the network. Two things do, on the thread of
//! the request that brings them, for a short while at most: a cookie or key never seen before,
//! asked about with the next look at the site, and a name and password, which only the Site
//! Manager can check.
//!
//! Whether the site answers is judged by those looks alone. A record it can't take, a login
//! that takes it too long: neither makes it away. What waits for the site is handed over on
//! another thread: a record it takes long over holds up no look, and so no sign-in.
//!
//! How long it is believed: [`SiteSettings::away`] after the last answer nothing is said of
//! the site's users any more ([`Host::vouches`]), and their sessions end. (Counted by a clock
//! that nobody sets; over a restart of the Voice server by the machine's own, the only one
//! there is then.) A token for a name
//! that is no site user's (a phone's) goes on: it holds until its own end, or until the site
//! withdraws it, which is known at the next answer.
//!
//! A key or cookie the site has once said whose it is holds for as long, however long ago it
//! was last used here and over a restart of the Voice server too (kept as its SHA-256):
//! nothing is dropped while the site is away. While it answers, one used since this program
//! started is confirmed at each look, a program's key for as long as the site knows it, a
//! person's cookie until a day after its last use; one known from the disk alone, which can't
//! be asked about, goes a day after the site last confirmed it. One the site says is nobody's
//! is nobody's at once. At most [`SiteSettings::known_most`] are kept.

use crate::Say;
use crate::here::Here;
use crate::queue::{Batch, Pushed, Queue};
use crate::token;
use crate::wire::{
    self, Credential, Forgot, LoginAsk, LoginNow, Record, Records, Refused, SiteNow, State, Taken,
    UserNow, What, Who, WhoAsk, WhoNow, Wire,
};
use axum::http::HeaderMap;
use idn_common::code::{Code, Refusal};
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_open_protocol::trust::token::{VOICE_APP, peek};
use idn_voice::hub::Hub;
use idn_voice::model::StartOptions;
use idn_voice::{Host, LoginRefused, User};
use idn_web::TrustedProxies;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// What was last known of the site, in Voice's folder: this account's alone (password stamps;
/// cookies and keys only as their SHA-256).
pub const FILE: &str = "host-site.json";

/// How the Voice server asks its Site Manager, and how long it believes the last answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteSettings {
    /// Between two looks at the site: how soon a user removed, a password changed or a token
    /// withdrawn counts here.
    pub refresh: Duration,
    /// How long after the last answer what it said of the site's users is believed; `None`:
    /// for ever.
    pub away: Option<Duration>,
    /// Away for longer than this it is a problem in the health (a restart isn't).
    pub away_told: Duration,
    /// The longest one call may take.
    pub answer: Duration,
    /// The longest a sign-in with a cookie or key never seen waits for the site to be asked.
    pub ask_wait: Duration,
    /// Sign-ins that wait so at once; one more is refused.
    pub asking_most: usize,
    /// Cookies and keys remembered at most.
    pub known_most: usize,
    /// Audit records and publications that wait for the site at most.
    pub audits_most: usize,
    pub events_most: usize,
    /// How often the site may fail to take one record, a look each time, before the one after it
    /// is tried in its place: taken, the first is left out, and that is logged. (While the site
    /// takes none at all nothing is counted, and none is left out.)
    pub record_tries: u32,
}

impl Default for SiteSettings {
    fn default() -> Self {
        SiteSettings {
            refresh: Duration::from_secs(5),
            away: Some(Duration::from_secs(600)),
            away_told: Duration::from_secs(30),
            answer: Duration::from_secs(10),
            ask_wait: Duration::from_secs(3),
            asking_most: 32,
            known_most: 1024,
            audits_most: 10_000,
            events_most: 2000,
            record_tries: 10,
        }
    }
}

/// The time now (Unix ms): the clock's, or a test's.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The two clocks the site is asked by.
#[derive(Clone)]
pub struct Clocks {
    /// The machine's: when something happened, whether a token holds, what is kept on disk.
    pub wall: Clock,
    /// One that nobody sets, for how long ago something was while this program runs.
    pub steady: Clock,
}

impl Clocks {
    /// The machine's clock, and one that goes on from its time now whatever it is set to.
    pub fn real() -> Clocks {
        let (began, start) = (Instant::now(), idn_common::epoch::millis());
        Clocks {
            wall: Arc::new(idn_common::epoch::millis),
            steady: Arc::new(move || start.saturating_add(ms_of(began.elapsed()))),
        }
    }

    /// `clock` for both.
    pub fn both(clock: Clock) -> Clocks {
        Clocks {
            wall: clock.clone(),
            steady: clock,
        }
    }
}

/// How Voice is now, to be told to the Site Manager.
pub struct Now {
    /// Where it is; `None`: it doesn't run.
    pub here: Option<Here>,
    /// How it does ([`State::refresh_s`] is filled in as it is told).
    pub state: State,
}

/// Says how Voice is, each time it is asked; `None`: it can't be told now.
pub type Teller = Box<dyn Fn() -> Option<Now> + Send>;

/// Gives the Voice that runs what the site starts it with
/// ([`idn_voice::Voice::start_options`]); `None`: none runs now.
pub type Starter = Box<dyn Fn(StartOptions) -> Option<Result<(), Refusal>> + Send>;

/// The longest cookie or key asked about.
const CREDENTIAL_MOST: usize = 4096;
/// Credentials asked about in one call.
const ASK_AT_ONCE: usize = 256;
/// One that is nobody's is remembered so this long after its last use (a session that began
/// with it is told by the next check).
const NOBODY_KEPT_MS: u64 = 60_000;
/// A person's (a program's key may be used once a month) this long after its last use, and
/// one known from the disk alone this long after the site last confirmed it.
const PERSON_KEPT_MS: u64 = 24 * 3600 * 1000;
/// Tokens seen, remembered at most.
const TOKENS_MOST: usize = 4096;
/// A look at the site no older than this is new enough for a token's first sign-in.
const FRESH_MS: u64 = 1000;
/// What is known is written at least this often while the site answers (the time of its last
/// answer: what [`SiteSettings::away`] counts from after a restart).
const SAVED_EVERY_MS: u64 = 60_000;
/// Records handed over in one call, and about their bytes.
const HAND_OVER: (usize, usize) = (200, 512 * 1024);

/// A record that waited this long says when it happened.
pub const WAITED_MS: u64 = 5000;

/// The site as Voice asks it, through its Site Manager's calls. Cheap to clone.
#[derive(Clone)]
pub struct Remote(Arc<Inner>);

struct Inner {
    wire: Box<dyn Wire>,
    set: SiteSettings,
    clocks: Clocks,
    say: Say,
    /// Voice's folder.
    dir: PathBuf,
    trust: TrustedProxies,
    /// Where the link is reached from outside, as set; empty: at the site's own names.
    link_public: Vec<String>,
    /// The link's own UDP port; 0: it has none.
    link_port: AtomicU16,
    st: Mutex<St>,
    /// Told when a thread has something to do.
    work: Condvar,
    /// Told when a look at the site has ended.
    looked: Condvar,
    /// One look at a time.
    looking: Mutex<()>,
    /// One hand-over at a time: it alone takes from the queue. (Never held for a look.)
    handing: Mutex<()>,
    queue: Mutex<Queue>,
    stuck: Mutex<Stuck>,
    hub: Mutex<Weak<Hub>>,
    teller: Mutex<Option<Teller>>,
    starter: Mutex<Option<Starter>>,
    on_answer: Mutex<Option<OnAnswer>>,
}

/// Done at the next look that is answered ([`Remote::on_answer`]).
type OnAnswer = Box<dyn FnOnce() + Send>;

/// What the site doesn't take though it answers.
#[derive(Default)]
struct Stuck {
    /// How many records still go one by one, until the one that isn't taken is the first.
    singly: usize,
    /// The last hand-over failed: the next one is a look's. (How often each record wasn't taken
    /// is the queue's to know.)
    failed: bool,
    /// Why the site wasn't told how Voice is at the last look.
    untold: Option<io::Error>,
    /// Looks in a row after which something was left to tell the site; said at the second.
    looks: u32,
}

/// What is known, and what is to be done. (Its times are the steady clock's, a credential's
/// the machine's.)
#[derive(Default)]
struct St {
    site: Option<SiteNow>,
    /// When the site last answered a whole look; from the disk too.
    reached_ms: Option<u64>,
    /// Since when it doesn't answer (its last answer's time); `None`: it does.
    away_ms: Option<u64>,
    /// Whose cookies and keys are, by their SHA-256.
    known: HashMap<String, Known>,
    /// Tokens that signed somebody in, by their SHA-256.
    tokens: HashSet<String>,
    /// The other origins Voice was last given from the site.
    origins: Option<Vec<String>>,
    /// The options the Voice that runs was last given ([`SiteNow::options`]), and whether it
    /// was said that they aren't kept.
    options: Option<StartOptions>,
    options_unkept: bool,
    /// Looks at the site begun and ended.
    begun: u64,
    ended: u64,
    /// Sign-ins waiting for one.
    waiting: usize,
    /// The threads run; `false` (before they start, in tests): a sign-in looks itself, and a
    /// look hands over itself.
    thread: bool,
    /// For the thread that looks: a look at the site, now.
    look: bool,
    /// For the one that hands over: records wait; a look has ended that the site answered.
    records: bool,
    round: bool,
    /// For both: an end.
    closed: bool,
    /// What was last written to disk, and when.
    saved: String,
    saved_ms: u64,
}

struct Known {
    /// The credential itself, to ask again; `None`: only its SHA-256 is known (from the disk).
    given: Option<Credential>,
    who: Who,
    /// The site was asked about it since this program started.
    asked: bool,
    used_ms: u64,
    /// When the site last said whose it is; 0: never.
    confirmed_ms: u64,
}

/// What [`FILE`] holds.
#[derive(Serialize, Deserialize)]
struct Saved {
    reached_ms: u64,
    site: SiteNow,
    /// Each with when the site last confirmed it.
    #[serde(default)]
    known: Vec<(String, Who, u64)>,
}

impl Remote {
    /// The site as last known in Voice's folder `dir`, asked over `wire`; nothing is asked
    /// yet. `link_public`: where Voice's link is reached from outside, as set.
    pub fn open(
        dir: &Path,
        wire: Box<dyn Wire>,
        set: SiteSettings,
        clocks: Clocks,
        say: Say,
        link_public: Vec<String>,
    ) -> Remote {
        let (now, steady) = ((clocks.wall)(), (clocks.steady)());
        let mut st = St {
            away_ms: Some(steady),
            ..St::default()
        };
        let path = dir.join(FILE);
        match idn_common::fsutil::load_json::<Saved>(&path) {
            Ok(Some(s)) => {
                // (By the machine's clock, no other outlasts a program; one set back
                // meanwhile: counted from now.)
                let reached = steady.saturating_sub(now.saturating_sub(s.reached_ms));
                st.reached_ms = Some(reached);
                st.away_ms = Some(reached);
                st.site = Some(s.site);
                st.known = s
                    .known
                    .into_iter()
                    .map(|(k, who, confirmed)| {
                        let confirmed = confirmed.min(now);
                        let known = Known {
                            given: None,
                            who,
                            asked: false,
                            used_ms: confirmed,
                            confirmed_ms: confirmed,
                        };
                        (k, known)
                    })
                    .collect();
            }
            Ok(None) => {}
            Err(e) => say(&format!("{e}; the site is asked anew")),
        }
        let queue = Queue::open(dir, set.audits_most, set.events_most, &*say);
        Remote(Arc::new(Inner {
            wire,
            set,
            clocks,
            say,
            dir: dir.to_owned(),
            trust: TrustedProxies::from_env(),
            link_public,
            link_port: AtomicU16::new(0),
            st: Mutex::new(st),
            work: Condvar::new(),
            looked: Condvar::new(),
            looking: Mutex::new(()),
            handing: Mutex::new(()),
            queue: Mutex::new(queue),
            stuck: Mutex::default(),
            hub: Mutex::new(Weak::new()),
            teller: Mutex::new(None),
            starter: Mutex::new(None),
            on_answer: Mutex::new(None),
        }))
    }

    /// Voice's link has UDP port `port`: it is told at the site's outside names with that one.
    pub fn set_link_port(&self, port: u16) {
        self.0.link_port.store(port, Ordering::Relaxed);
    }

    /// Starts the thread that asks the site and the one that hands over what waits for it.
    /// Both end with [`close`](Self::close); the one given back is the last to.
    pub fn start(&self) -> io::Result<std::thread::JoinHandle<()>> {
        let me = self.clone();
        let hands = std::thread::Builder::new()
            .name("idn-voice-queue".into())
            .spawn(move || me.hands())?;
        let me = self.clone();
        let looks = std::thread::Builder::new()
            .name("idn-voice-site".into())
            .spawn(move || {
                me.run();
                let _ = hands.join();
            });
        match looks {
            Ok(t) => {
                self.0.st.lock_ok().thread = true;
                Ok(t)
            }
            Err(e) => {
                self.close();
                Err(e)
            }
        }
    }

    /// The threads end: what waits is handed over a last time if the site answers. The first
    /// call that fails ends that, one under way too; the rest waits on disk.
    pub fn close(&self) {
        self.want(|st| st.closed = true);
        self.0.looked.notify_all();
    }

    /// The server name handsets send to Voice's link, once the site was ever asked: outer
    /// `None`, it never was, and Voice can't start yet.
    pub fn link_name(&self) -> Option<Option<String>> {
        let st = self.0.st.lock_ok();
        st.site.as_ref().map(|s| s.link_name.clone())
    }

    /// What the site's Voice is started with, once the site was ever asked.
    pub fn options(&self) -> Option<StartOptions> {
        let st = self.0.st.lock_ok();
        st.site.as_ref().map(|s| s.options)
    }

    /// How the Voice that runs is given options a Site Manager was started with since.
    pub fn on_options(&self, starter: Starter) {
        *self.0.starter.lock_ok() = Some(starter);
    }

    /// `f` is done once: when the site next answers a look, and what it said is known here.
    pub fn on_answer(&self, f: Box<dyn FnOnce() + Send>) {
        *self.0.on_answer.lock_ok() = Some(f);
    }

    /// Voice is made, nobody can reach it yet: the removed users the site last named are
    /// forgotten. Later ones are as each look names them.
    pub fn settle(&self, hub: &Arc<Hub>) -> io::Result<()> {
        // (Not beside a look's: what somebody new of the name said since would go too.)
        let _one = self.0.looking.lock_ok();
        *self.0.hub.lock_ok() = Arc::downgrade(hub);
        let names = {
            let st = self.0.st.lock_ok();
            st.site.as_ref().map(|s| s.forget.clone())
        };
        let names = names.unwrap_or_default();
        for name in &names {
            hub.forget_user(name).map_err(|e| {
                io::Error::other(format!(
                    "what Voice kept of removed user {name} can't be removed now: {e}"
                ))
            })?;
        }
        self.forgotten(&names);
        Ok(())
    }

    /// How Voice is from now on, told to the site when it isn't what the site has.
    pub fn tell(&self, teller: Option<Teller>) {
        *self.0.teller.lock_ok() = teller;
        self.want(|st| st.look = true);
    }

    /// Whether the site answered last time, since when it doesn't (seconds), and what waits
    /// for it: the health's `site`.
    pub fn state(&self) -> Value {
        let (audits, events) = self.0.queue.lock_ok().waiting();
        let away_ms = self.away_for_ms();
        let mut out = json!({
            "reached": away_ms.is_none(),
            "away_s": away_ms.unwrap_or(0) / 1000,
            "waiting_audit": audits,
            "waiting_events": events,
        });
        if let Some(p) = self.problem() {
            out["problem"] = json!(p);
        }
        out
    }

    /// `site_away`, once the site hasn't answered for longer than a restart takes.
    pub fn problem(&self) -> Option<&'static str> {
        self.away_for_ms()
            .is_some_and(|ms| ms >= ms_of(self.0.set.away_told))
            .then_some(Code::SiteAway.as_str())
    }

    /// Since when the site doesn't answer, in ms from now; `None`: it does.
    fn away_for_ms(&self) -> Option<u64> {
        let since = self.0.st.lock_ok().away_ms?;
        Some(self.steady().saturating_sub(since))
    }

    fn wall(&self) -> u64 {
        (self.0.clocks.wall)()
    }

    fn steady(&self) -> u64 {
        (self.0.clocks.steady)()
    }

    /// Whether the site answered last time.
    pub(crate) fn reached(&self) -> bool {
        self.0.st.lock_ok().away_ms.is_none()
    }

    /// The Site Manager is there, it has just said so: taken for away until now, it is asked,
    /// and waited for [`SiteSettings::ask_wait`] at most.
    pub(crate) fn awake(&self) {
        if !self.reached() {
            self.look_now(true);
        }
    }

    /// The Site Manager has just started: asked now, though it may never have been missed.
    pub(crate) fn started(&self) {
        self.look_now(true);
    }

    /// Something of Voice failed, or is over: into the site's event log.
    pub(crate) fn event(&self, level: &str, text: &str, fields: Value) {
        self.put(What::Event {
            level: level.to_owned(),
            text: text.to_owned(),
            fields,
        });
    }

    // ---- the threads

    /// The one that looks.
    fn run(&self) {
        let mut due = Instant::now();
        loop {
            let (look, closed) = {
                let st = self.0.st.lock_ok();
                let left = due.saturating_duration_since(Instant::now());
                let idle = |s: &mut St| !(s.look || s.closed);
                let mut st = self.0.work.wait_timeout_while_ok(st, left, idle).0;
                (std::mem::take(&mut st.look), st.closed)
            };
            if closed {
                self.save(true);
                return;
            }
            if look || Instant::now() >= due {
                self.look_only();
                due = Instant::now() + self.0.set.refresh;
            }
        }
    }

    /// The one that hands over: after each look, and between two as records come.
    fn hands(&self) {
        loop {
            let (round, reached, closed) = {
                let mut st = self.0.st.lock_ok();
                while !(st.round || st.records || st.closed) {
                    st = self.0.work.wait_ok(st);
                }
                st.records = false;
                (
                    std::mem::take(&mut st.round),
                    st.away_ms.is_none(),
                    st.closed,
                )
            };
            // (Away: what waits goes after the first look that is answered. At the end not again
            // when it just failed.)
            if reached && round && !closed {
                self.hand_over_round();
            } else if reached {
                self.hand_over_now();
            }
            if closed {
                return;
            }
        }
    }

    fn want(&self, what: impl FnOnce(&mut St)) {
        what(&mut self.0.st.lock_ok());
        self.0.work.notify_all();
    }

    /// One look at the site: what it says now, whose the cookies and keys are; told where Voice
    /// is; then what waits handed over, by its thread where that runs. Whether it answered what
    /// was asked of it: what it doesn't take then is tried again after the next look.
    pub fn look(&self) -> bool {
        let answered = self.look_only();
        if answered && !self.0.st.lock_ok().thread {
            self.hand_over_round();
        }
        answered
    }

    /// [`look`](Self::look), what waits left to the thread that hands over, running or not yet.
    pub(crate) fn look_only(&self) -> bool {
        let _one = self.0.looking.lock_ok();
        let (number, ask) = {
            let mut st = self.0.st.lock_ok();
            st.begun += 1;
            let ask: Vec<(String, Credential)> = st
                .known
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.given.clone()?)))
                .collect();
            (st.begun, ask)
        };
        let got = self.ask_site(&ask);
        let answered = got.is_ok();
        match got {
            Ok((site, who)) => self.learnt(number, site, who),
            Err(e) => self.no_answer(&e, number),
        }
        self.0.looked.notify_all();
        if !answered {
            self.save(false);
            return false;
        }
        let waits = self.0.on_answer.lock_ok().take();
        if let Some(f) = waits {
            f();
        }
        self.follow_origins();
        if let Some(options) = self.options() {
            self.start_with(options);
        }
        let untold = self.tell_now().err();
        self.0.stuck.lock_ok().untold = untold;
        self.save(false);
        self.want(|st| st.round = true);
        true
    }

    /// Said once: the site answers, and `why` it hasn't all that is for it; `None`: it has.
    /// (Not at the first look: it may just be stopping.)
    fn left_to_tell(&self, why: Option<io::Error>) {
        let before = {
            let mut s = self.0.stuck.lock_ok();
            let before = s.looks;
            s.looks = why.as_ref().map_or(0, |_| before.saturating_add(1));
            before
        };
        match why {
            Some(e) if before == 1 => (self.0.say)(&format!(
                "the Site Manager answers, but doesn't take all that is for it ({e}); tried \
                 again at each look"
            )),
            None if before > 1 => (self.0.say)("the Site Manager takes all that is for it again"),
            _ => {}
        }
    }

    fn ask_site(&self, ask: &[(String, Credential)]) -> io::Result<(SiteNow, Vec<(String, Who)>)> {
        let mut site: SiteNow = self.call::<(), _>("GET", wire::SITE, None)?;
        let mut who = Vec::with_capacity(ask.len());
        for part in ask.chunks(ASK_AT_ONCE) {
            let body = WhoAsk {
                ask: part.iter().map(|(_, c)| c.clone()).collect(),
            };
            let now: WhoNow = self.call("POST", wire::WHO, Some(&body))?;
            if now.who.len() != part.len() {
                return Err(idn_common::err::invalid_data(
                    "the Site Manager's answer has not one entry for each asked",
                ));
            }
            who.extend(part.iter().map(|(k, _)| k.clone()).zip(now.who));
        }
        // (Before anyone new of the name signs in by this answer.)
        site.forget = self.forget(std::mem::take(&mut site.forget))?;
        Ok((site, who))
    }

    /// The removed users `names` forgotten, and the site told; those that couldn't be.
    fn forget(&self, names: Vec<String>) -> io::Result<Vec<String>> {
        if names.is_empty() {
            return Ok(names);
        }
        let Some(hub) = self.0.hub.lock_ok().upgrade() else {
            // (Voice doesn't run yet: as it starts, `settle`.)
            return Ok(names);
        };
        let (mut done, mut left) = (Vec::new(), Vec::new());
        for name in names {
            match hub.forget_user(&name) {
                Ok(()) => done.push(name),
                Err(e) => {
                    (self.0.say)(&format!(
                        "what Voice kept of removed user {name} can't be removed now: {e}"
                    ));
                    left.push(name);
                }
            }
        }
        if !done.is_empty() {
            let _: Value = self.call("POST", wire::FORGOT, Some(&Forgot { names: done }))?;
        }
        Ok(left)
    }

    /// `names` were forgotten as Voice started: the site told, and not done again.
    fn forgotten(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        {
            let mut st = self.0.st.lock_ok();
            if let Some(s) = &mut st.site {
                s.forget.retain(|n| !names.contains(n));
            }
            if st.away_ms.is_some() {
                return;
            }
        }
        let body = Forgot {
            names: names.to_vec(),
        };
        // (Not told now: the next look names them again.)
        let _ = self.call::<_, Value>("POST", wire::FORGOT, Some(&body));
    }

    /// The site answered look `number`.
    fn learnt(&self, number: u64, site: SiteNow, who: Vec<(String, Who)>) {
        let (now, steady) = (self.wall(), self.steady());
        let mut st = self.0.st.lock_ok();
        st.ended = number;
        st.reached_ms = Some(steady);
        st.site = Some(site);
        for (k, w) in who {
            if let Some(known) = st.known.get_mut(&k) {
                known.who = w;
                known.asked = true;
                known.confirmed_ms = now;
            }
        }
        st.known.retain(|_, k| {
            // (Known from the disk alone it can't be asked about. One that came since this
            // look began is asked about at the next.)
            if k.given.is_none() {
                return now.saturating_sub(k.confirmed_ms) <= PERSON_KEPT_MS;
            }
            let kept = if k.who.is_nobody() {
                NOBODY_KEPT_MS
            } else {
                PERSON_KEPT_MS
            };
            !k.asked || k.who.program || now.saturating_sub(k.used_ms) <= kept
        });
        let over = st.known.len().saturating_sub(self.0.set.known_most);
        if over > 0 {
            // (Nobody's first, then those not used for longest: whoever comes with one is
            // asked about anew.)
            let mut all: Vec<(bool, u64, String)> = st
                .known
                .iter()
                .map(|(key, k)| (!k.who.is_nobody(), k.used_ms, key.clone()))
                .collect();
            all.sort_unstable();
            for (_, _, key) in all.into_iter().take(over) {
                st.known.remove(&key);
            }
        }
        if let Some(since) = st.away_ms.take() {
            drop(st);
            let s = steady.saturating_sub(since) / 1000;
            (self.0.say)(&format!("the Site Manager answers (after {s} s)"));
        }
    }

    /// The site didn't answer look `number`.
    fn no_answer(&self, e: &io::Error, number: u64) {
        let now = self.steady();
        let mut st = self.0.st.lock_ok();
        st.ended = number;
        if st.away_ms.is_none() {
            st.away_ms = Some(st.reached_ms.unwrap_or(now));
            // (Written at once: what counts after a restart.)
            st.saved_ms = 0;
            drop(st);
            (self.0.say)(&format!(
                "the Site Manager doesn't answer ({e}): Voice goes on with what it last said"
            ));
        }
    }

    /// One call to the Site Manager; an answer that isn't 200 is an error that says so.
    pub(crate) fn call<B: Serialize, A: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
    ) -> io::Result<A> {
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(io::Error::other)?;
        let (status, answer) = self
            .0
            .wire
            .ask(method, path, body.as_deref(), self.0.set.answer)?;
        if status != 200 {
            let v: Value = serde_json::from_slice(&answer).unwrap_or_default();
            let why = v["error"].as_str().unwrap_or("no reason given");
            // (One that says what we sent is wrong will say so again.)
            let kind = match status {
                400 => io::ErrorKind::InvalidInput,
                _ => io::ErrorKind::Other,
            };
            return Err(io::Error::new(kind, format!("{path}: {status}: {why}")));
        }
        serde_json::from_slice(&answer).map_err(|e| {
            idn_common::err::invalid_data(format!("{path}: an answer that can't be read: {e}"))
        })
    }

    /// What waits handed over after a look; said when that or the look left something untold.
    fn hand_over_round(&self) {
        let _one = self.0.handing.lock_ok();
        let given = self.hand_over().err();
        let untold = self.0.stuck.lock_ok().untold.take();
        self.left_to_tell(given.or(untold));
    }

    /// What waits handed over between two looks. It fails: the site is looked at, and what
    /// waits goes after that and the next looks until all is taken.
    fn hand_over_now(&self) {
        let _one = self.0.handing.lock_ok();
        if self.0.stuck.lock_ok().failed {
            return;
        }
        if self.hand_over().is_err() {
            self.want(|st| st.look = true);
        }
    }

    /// What waits handed over, in order. After a failure one by one, so that the record that
    /// can't be taken is known: past [`SiteSettings::record_tries`] the ones after it are tried
    /// in its place, and it is left out once one of them is taken. (Only one that was itself
    /// tried that often is: the queue changes while the site is asked. A try counts when the
    /// site takes records right after it ([`takes`](Self::takes)), and the first is tried once
    /// more before the one after it: what comes after it taken, it can't be sent any more.)
    fn hand_over(&self) -> io::Result<()> {
        loop {
            // (The queue let go while the site is asked: Voice goes on putting in.)
            let most = match self.0.stuck.lock_ok().singly {
                0 => HAND_OVER.0,
                _ => 1,
            };
            let batch = self.0.queue.lock_ok().batch(None, most, HAND_OVER.1);
            let Some(batch) = batch else {
                self.moved(usize::MAX);
                return Ok(());
            };
            let e = match self.hand(&batch) {
                Ok(()) => {
                    self.moved(batch.records.len());
                    continue;
                }
                Err(e) => e,
            };
            // (What it calls wrong it will call wrong again.)
            let wrong = e.kind() == io::ErrorKind::InvalidInput;
            if wrong && batch.records.len() == 1 {
                self.left_out(&batch.records, &e);
                self.0
                    .queue
                    .lock_ok()
                    .done(&batch.queue, batch.records[0].seq);
                self.moved(1);
                continue;
            }
            self.singly(batch.records.len(), !wrong);
            if wrong {
                continue;
            }
            // (Is it this one, or does the site take none?)
            if !self.not_taken(&batch) {
                return Err(e);
            }
            let tries = Some(self.0.set.record_tries.max(1));
            let (first, next) = {
                let q = self.0.queue.lock_ok();
                (
                    q.batch(None, 1, HAND_OVER.1),
                    q.batch(tries, 1, HAND_OVER.1),
                )
            };
            let next = next.filter(|n| !n.passed.is_empty());
            let (Some(first), Some(next)) = (first, next) else {
                return Err(e);
            };
            let e = match self.hand(&first) {
                Ok(()) => {
                    self.moved(1);
                    continue;
                }
                Err(e) => e,
            };
            if self.closed() {
                return Err(e);
            }
            if self.hand(&next).is_err() {
                self.not_taken(&next);
                return Err(e);
            }
            self.left_out(&next.passed, &e);
            self.moved(next.passed.len() + 1);
        }
    }

    /// `batch` handed over: taken at least in part.
    fn hand(&self, batch: &Batch) -> io::Result<()> {
        let ends = batch.records.first().zip(batch.records.last());
        let Some((first, last)) = ends.map(|(a, b)| (a.seq, b.seq)) else {
            return Ok(());
        };
        let body = Records {
            queue: batch.queue.clone(),
            records: batch.records.clone(),
        };
        let t: Taken = self.call("POST", wire::RECORDS, Some(&body))?;
        let taken = t.taken.min(last);
        if taken < first {
            return Err(io::Error::other(
                "the Site Manager took none of the records",
            ));
        }
        self.0.queue.lock_ok().done(&batch.queue, taken);
        Ok(())
    }

    /// `n` records are out of the way.
    fn moved(&self, n: usize) {
        let mut s = self.0.stuck.lock_ok();
        s.singly = s.singly.saturating_sub(n);
        s.failed = false;
    }

    /// `n` records weren't taken together: from now on one by one, at the next look when that
    /// `failed`.
    fn singly(&self, n: usize, failed: bool) {
        let mut s = self.0.stuck.lock_ok();
        s.singly = s.singly.max(n);
        s.failed = failed;
    }

    /// `batch` wasn't taken: counted as a try of its record when that was handed over by itself
    /// and the site takes records now. Whether to go on: it was, and this isn't
    /// [closed](Self::close) (then nothing more is asked).
    fn not_taken(&self, batch: &Batch) -> bool {
        let [one] = &batch.records[..] else {
            return false;
        };
        if self.closed() || !self.takes(&batch.queue) {
            return false;
        }
        self.0.queue.lock_ok().not_taken(&batch.queue, one.seq);
        !self.closed()
    }

    fn closed(&self) -> bool {
        self.0.st.lock_ok().closed
    }

    /// Whether the site takes records at all now: asked with none of `queue`.
    fn takes(&self, queue: &str) -> bool {
        let none = Records {
            queue: queue.to_owned(),
            records: Vec::new(),
        };
        self.call::<Records, Taken>("POST", wire::RECORDS, Some(&none))
            .is_ok()
    }

    /// `records` are left out: said, without what stands in them.
    fn left_out(&self, records: &[Record], why: &io::Error) {
        for r in records {
            let what = match &r.what {
                What::Audit { who, action, .. } => format!("an audit record ({who}: {action})"),
                What::Publish { topic, .. } => format!("a publication ({topic})"),
                What::Event { level, .. } => format!("an event ({level})"),
            };
            (self.0.say)(&format!(
                "{what} left out, the Site Manager can't take it: {why}"
            ));
        }
    }

    /// How Voice is, told to the site where it isn't what the site has.
    fn tell_now(&self) -> io::Result<()> {
        let now = self.0.teller.lock_ok().as_ref().and_then(|t| t());
        let Some(Now { here, mut state }) = now else {
            return Ok(());
        };
        state.refresh_s = self.0.set.refresh.as_secs();
        let (here_there, state_there) = {
            let st = self.0.st.lock_ok();
            let site = st.site.as_ref();
            (
                site.and_then(|s| s.here.clone()),
                site.and_then(|s| s.state.clone()),
            )
        };
        if let Some(here) = here {
            let tag = here.tag();
            if here_there.as_ref() != Some(&tag) {
                let _: Value = self.call("POST", wire::HERE, Some(&here))?;
                if let Some(s) = &mut self.0.st.lock_ok().site {
                    s.here = Some(tag);
                }
            }
        }
        let tag = state.tag();
        if state_there.as_ref() != Some(&tag) {
            let _: Value = self.call("POST", wire::STATE, Some(&state))?;
            if let Some(s) = &mut self.0.st.lock_ok().site {
                s.state = Some(tag);
            }
        }
        Ok(())
    }

    /// `options`, the site's now, given to the Voice that runs, once: each counts where it
    /// differs from the last start's, so that a switch changed since stays. (A Voice that
    /// doesn't run takes them as it starts.)
    pub(crate) fn start_with(&self, options: StartOptions) {
        if self.0.st.lock_ok().options == Some(options) {
            return;
        }
        let given = self.0.starter.lock_ok().as_ref().and_then(|s| s(options));
        let Some(given) = given else { return };
        let mut st = self.0.st.lock_ok();
        match given {
            Ok(()) => {
                st.options = Some(options);
                st.options_unkept = false;
            }
            // (Tried again at the next look.)
            Err(e) => {
                let said = std::mem::replace(&mut st.options_unkept, true);
                drop(st);
                if !said {
                    (self.0.say)(&format!(
                        "Voice runs with its switches as they were (what the Site Manager \
                         starts it with isn't kept: {e})"
                    ));
                }
            }
        }
    }

    /// The other origins the site has set since its Site Manager started, given to a Voice
    /// that hasn't them (this one started since).
    fn follow_origins(&self) {
        let Some(hub) = self.0.hub.lock_ok().upgrade() else {
            return;
        };
        let origins = {
            let mut st = self.0.st.lock_ok();
            let now = st.site.as_ref().and_then(|s| s.origins.clone());
            if now.is_none() || now == st.origins {
                return;
            }
            st.origins.clone_from(&now);
            now.unwrap_or_default()
        };
        if let Err(e) = hub.list_origins(&origins) {
            (self.0.say)(&format!("the site's origins aren't taken: {e}"));
        }
    }

    /// What is known written to disk when it changed, or now and then for the time of the last
    /// answer; `now`: whatever it is.
    fn save(&self, now: bool) {
        let (at, wall) = (self.steady(), self.wall());
        let text = {
            let mut st = self.0.st.lock_ok();
            let (Some(site), Some(reached_ms)) = (&st.site, st.reached_ms) else {
                return;
            };
            let mut known: Vec<(String, Who, u64)> = st
                .known
                .iter()
                .filter(|(_, k)| k.confirmed_ms > 0 && !k.who.is_nobody())
                .map(|(k, v)| (k.clone(), v.who.clone(), v.confirmed_ms))
                .collect();
            known.sort_by(|a, b| a.0.cmp(&b.0));
            // (Without the times, which change at each look.)
            let mut saved = Saved {
                reached_ms: 0,
                site: site.clone(),
                known: known
                    .iter()
                    .map(|(k, w, _)| (k.clone(), w.clone(), 0))
                    .collect(),
            };
            // (The Site Manager's own, asked at its start anew.)
            (saved.site.state, saved.site.origins) = (None, None);
            let what = serde_json::to_string(&saved).unwrap_or_default();
            if !now && what == st.saved && at.saturating_sub(st.saved_ms) < SAVED_EVERY_MS {
                return;
            }
            // (As the machine's clock has it now, set since or not.)
            saved.reached_ms = wall.saturating_sub(at.saturating_sub(reached_ms));
            saved.known = known;
            st.saved = what;
            st.saved_ms = at;
            serde_json::to_string(&saved).unwrap_or_default()
        };
        let path = self.0.dir.join(FILE);
        let written = idn_common::fsutil::write_private(&path, text.as_bytes());
        let why = written.err().map(|e| e.to_string());
        if idn_common::log::file_trouble(&path, why.as_deref())
            && let Some(e) = why
        {
            // (Tried again at the next look.)
            self.0.st.lock_ok().saved.clear();
            (self.0.say)(&format!(
                "{}: {e}; a restart while the Site Manager is away knows less",
                path.display()
            ));
        }
    }

    // ---- what is asked of it

    /// Whether what the site last said of its users is believed now.
    fn believed(&self, st: &St) -> bool {
        match (st.away_ms, self.0.set.away) {
            (Some(since), Some(most)) => self.steady().saturating_sub(since) <= ms_of(most),
            _ => true,
        }
    }

    /// Waits for a look at the site begun from now on, [`SiteSettings::ask_wait`] at most;
    /// not at all while the site is away or enough others wait.
    fn look_anew(&self) {
        self.look_now(false);
    }

    /// [`look_anew`](Self::look_anew); `away`: also while the site is away.
    fn look_now(&self, away: bool) {
        let mut st = self.0.st.lock_ok();
        if (st.away_ms.is_some() && !away) || st.waiting >= self.0.set.asking_most {
            return;
        }
        if !st.thread {
            drop(st);
            self.look();
            return;
        }
        let number = st.begun + 1;
        st.waiting += 1;
        st.look = true;
        self.0.work.notify_all();
        let most = self.0.set.ask_wait;
        let not_yet = |s: &mut St| s.ended < number && !s.closed;
        let mut st = self.0.looked.wait_timeout_while_ok(st, most, not_yet).0;
        st.waiting -= 1;
    }

    /// Whose the credential is; `None`: that can't be told now.
    fn whose(&self, c: Credential) -> Option<Who> {
        let now = self.wall();
        if !askable(&c) || is_past(&c, now) {
            return Some(Who::default());
        }
        let key = key_of(&c);
        {
            let mut st = self.0.st.lock_ok();
            let away = st.away_ms.is_some();
            if let Some(k) = st.known.get_mut(&key) {
                k.used_ms = now;
                k.given.get_or_insert_with(|| c.clone());
                if k.asked || away {
                    let who = k.told().then(|| k.who.clone());
                    return who.filter(|_| self.believed(&st));
                }
            } else {
                if away || st.waiting >= self.0.set.asking_most {
                    return nobody_s(&st, &c, now).then(Who::default);
                }
                let known = Known {
                    given: Some(c),
                    who: Who::default(),
                    asked: false,
                    used_ms: now,
                    confirmed_ms: 0,
                };
                st.known.insert(key.clone(), known);
            }
        }
        self.look_anew();
        let mut st = self.0.st.lock_ok();
        match st.known.get(&key) {
            // (Not asked in time, and known from before: as it was.)
            Some(k) if k.told() => Some(k.who.clone()),
            // (Whoever comes with it again asks anew.)
            _ => {
                st.known.remove(&key);
                None
            }
        }
    }

    /// The Bearer and the Site Manager's session cookie of a request, each asked about by
    /// itself: nobody's when there is none, `None` when it can't be told now.
    fn whose_are(&self, h: &HeaderMap) -> [Option<Who>; 2] {
        credentials(h).map(|c| c.map_or(Some(Who::default()), |c| self.whose(c)))
    }

    /// Whether what a request's Bearer `c` is was judged here, without the site.
    fn judged(&self, st: &St, c: &Credential) -> bool {
        let now = self.wall();
        if !askable(c) || is_past(c, now) || nobody_s(st, c, now) {
            return true;
        }
        let Credential::Bearer(t) = c else {
            return false;
        };
        // (A token for Voice is, but for a site user's while the list of users isn't believed.)
        checked_here(t)
            && (self.believed(st)
                || st
                    .site
                    .as_ref()
                    .and_then(|s| token::check(s, t, now / 1000))
                    .is_none_or(|signed| !signed.listed))
    }

    /// Whether Voice has still to forget an earlier user of `name`: nobody new comes in as
    /// one until it has.
    fn owed(&self, name: &str) -> bool {
        let st = self.0.st.lock_ok();
        st.site
            .as_ref()
            .is_some_and(|s| s.forget.iter().any(|n| n == name))
    }

    fn put(&self, what: What) {
        let at = self.wall();
        let Pushed { dropped, unkept } = self.0.queue.lock_ok().push(at, what);
        if let Some(What::Audit { who, action, .. }) = dropped.map(|r| r.what) {
            (self.0.say)(&format!(
                "an audit record ({who}: {action}) dropped: {} wait for the Site Manager",
                self.0.set.audits_most
            ));
        }
        if let Some(e) = unkept {
            (self.0.say)(&format!(
                "what waits for the Site Manager isn't on disk: {e}"
            ));
        }
        self.want(|st| st.records = true);
    }

    fn asked_to_log_in(
        &self,
        name: &str,
        password: &str,
        from: IpAddr,
    ) -> io::Result<Result<User, LoginRefused>> {
        let body = LoginAsk {
            name: name.to_owned(),
            password: password.to_owned(),
            from,
        };
        let got: LoginNow = self.call("POST", wire::LOGIN, Some(&body))?;
        let Some(now) = got.user else {
            return Ok(Err(match got.refused {
                Some(Refused::TooMany) => LoginRefused::TooMany,
                Some(Refused::Busy) => LoginRefused::Busy,
                Some(Refused::Wrong) | None => LoginRefused::Wrong,
            }));
        };
        // (Someone new under a removed user's name sees nothing of theirs.)
        if got.forget {
            self.look();
            if self.owed(&now.user.name) || self.0.st.lock_ok().away_ms.is_some() {
                return Ok(Err(LoginRefused::Busy));
            }
        }
        // Their password as it was just checked: older here, the login made now would end.
        if let Some(site) = &mut self.0.st.lock_ok().site {
            let same = |u: &UserNow| u.user.name == now.user.name;
            match site.users.iter_mut().find(|u| same(u)) {
                Some(u) => *u = now.clone(),
                None => site.users.push(now.clone()),
            }
        }
        Ok(Ok(now.user.into()))
    }
}

impl Known {
    /// Whose it is was once said by the site.
    fn told(&self) -> bool {
        self.asked || !self.who.is_nobody()
    }
}

/// The Bearer and the Site Manager's session cookie of a request.
fn credentials(h: &HeaderMap) -> [Option<Credential>; 2] {
    let cookie = idn_web::cookie(h, idn_web::guard::SITE.session());
    [
        idn_web::bearer(h).map(|t| Credential::Bearer(t.to_owned())),
        cookie.map(|t| Credential::Cookie(t.to_owned())),
    ]
}

/// Whether the site is ever asked about it: not empty, nor longer than any it gives.
fn askable(c: &Credential) -> bool {
    let (Credential::Cookie(text) | Credential::Bearer(text)) = c;
    !text.is_empty() && text.len() <= CREDENTIAL_MOST
}

/// Whether its own date says that its time is over (a token for Voice: [`checked_here`]).
fn is_past(c: &Credential, now_ms: u64) -> bool {
    matches!(c, Credential::Bearer(t) if !checked_here(t) && token::is_past(t, now_ms / 1000))
}

/// Whether it is nobody's whatever the site knows by now ([`token::nobody_s`]). (Not one the
/// site has said is somebody's. A cookie is a random number: the site's to know.)
fn nobody_s(st: &St, c: &Credential, now_ms: u64) -> bool {
    let Credential::Bearer(t) = c else {
        return false;
    };
    let known = st.known.get(&key_of(c));
    !checked_here(t)
        && known.is_none_or(|k| k.who.is_nobody())
        && token::nobody_s(st.site.as_ref(), t, now_ms / 1000)
}

/// Whether `bearer` is a site token for Voice, which is checked here ([`token::check`])
/// whether or not the site can be asked. (A named key has a token's form too, and is the
/// site's to know.)
fn checked_here(bearer: &str) -> bool {
    peek(bearer).is_ok_and(|c| c.engine == VOICE_APP && !c.key && !c.sub.starts_with("key:"))
}

/// The SHA-256 a credential is known by.
fn key_of(c: &Credential) -> String {
    let text = match c {
        Credential::Cookie(t) => format!("cookie\n{t}"),
        Credential::Bearer(t) => format!("bearer\n{t}"),
    };
    idn_open_protocol::hash::sha256_hex(text.as_bytes())
}

fn ms_of(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Host for Remote {
    fn session_user(&self, h: &HeaderMap) -> Option<User> {
        let user = self.whose_are(h).into_iter().flatten().find_map(|w| w.user);
        user.map(User::from).filter(|u| !self.owed(&u.name))
    }

    fn is_program(&self, h: &HeaderMap) -> bool {
        let [bearer, _] = credentials(h);
        bearer
            .and_then(|c| self.whose(c))
            .is_some_and(|w| w.program)
    }

    fn still_signed_in(&self, h: &HeaderMap) -> bool {
        let whose = self.whose_are(h);
        if whose.iter().flatten().any(|w| w.holds) {
            return true;
        }
        // (Not told now: as it was, for as long as the site's last word is believed.)
        whose.iter().any(Option::is_none) && self.vouches()
    }

    fn login(&self, name: &str, password: &str, from: IpAddr) -> Result<User, LoginRefused> {
        // (Said as `sign_in_closed` when the site is away; no try counted.)
        if self.0.st.lock_ok().away_ms.is_some() {
            return Err(LoginRefused::Busy);
        }
        self.asked_to_log_in(name, password, from)
            .unwrap_or_else(|e| {
                // (It may only take long over this one: whether the site is there a look says.)
                self.look_now(true);
                if self.reached() {
                    (self.0.say)(&format!("a name and password couldn't be checked: {e}"));
                }
                Err(LoginRefused::Busy)
            })
    }

    fn users(&self) -> Vec<User> {
        let st = self.0.st.lock_ok();
        let users = st.site.iter().flat_map(|s| &s.users);
        users.map(|u| u.user.clone().into()).collect()
    }

    fn password_stamp(&self, name: &str) -> Option<u64> {
        let st = self.0.st.lock_ok();
        let site = st.site.as_ref()?;
        site.users.iter().find(|u| u.user.name == name)?.stamp
    }

    fn site_token(&self, tok: &str) -> Option<User> {
        let key = idn_open_protocol::hash::sha256_hex(tok.as_bytes());
        let first = {
            let st = self.0.st.lock_ok();
            // (One that is no good by what is known asks nobody anything.)
            token::check(st.site.as_ref()?, tok, self.wall() / 1000)?;
            let old = st.reached_ms.map(|r| self.steady().saturating_sub(r));
            !st.tokens.contains(&key) && old.is_none_or(|ms| ms > FRESH_MS)
        };
        // A token that comes for the first time: confirmed with the site as it is now
        // (withdrawn a moment ago), when it is there.
        if first {
            self.look_anew();
        }
        let mut st = self.0.st.lock_ok();
        let signed = token::check(st.site.as_ref()?, tok, self.wall() / 1000);
        let Some(signed) = signed else {
            st.tokens.remove(&key);
            return None;
        };
        if st.tokens.len() >= TOKENS_MOST {
            st.tokens.clear();
        }
        st.tokens.insert(key);
        // (A name that is no site user's isn't the users' list's to vouch for.)
        let good = !signed.listed || self.believed(&st);
        drop(st);
        (good && !self.owed(&signed.user.name)).then_some(signed.user)
    }

    fn vouches(&self) -> bool {
        self.believed(&self.0.st.lock_ok())
    }

    fn sign_in_closed(&self) -> Option<Refusal> {
        self.0.st.lock_ok().away_ms.map(|_| {
            Code::SiteAway.why(
                "the site's Site Manager doesn't answer now, so a name and password can't be \
                 checked; try again in a moment",
            )
        })
    }

    fn unanswered(&self, h: &HeaderMap) -> Option<Refusal> {
        let [bearer, cookie] = credentials(h);
        {
            let st = self.0.st.lock_ok();
            // (What is refused here needs no asking, however long the site is away.)
            let bearer = bearer.filter(|c| !self.judged(&st, c));
            if bearer.is_none() && !h.contains_key(axum::http::header::COOKIE) {
                return None;
            }
            let told =
                |c: &Credential| !askable(c) || st.known.get(&key_of(c)).is_some_and(Known::told);
            if self.believed(&st) && [&bearer, &cookie].into_iter().flatten().all(told) {
                return None;
            }
        }
        // (Away; or there, and not asked in time, or too many wait for that.)
        self.sign_in_closed().or_else(|| {
            Some(
                Code::Busy
                    .why("whose sign-in this is couldn't be asked in time; try again in a moment"),
            )
        })
    }

    fn site_state(&self) -> Option<Value> {
        Some(self.state())
    }

    fn audit(&self, who: &str, action: &str, detail: Value) {
        self.put(What::Audit {
            who: who.to_owned(),
            action: action.to_owned(),
            detail,
        });
    }

    fn publish(&self, topic: &str, body: &Value, retain: bool) {
        self.put(What::Publish {
            topic: topic.to_owned(),
            body: body.clone(),
            retain,
        });
    }

    fn trusted_proxy(&self, peer: IpAddr) -> bool {
        self.0.trust.trusts(peer)
    }

    fn public_urls(&self) -> Vec<String> {
        let st = self.0.st.lock_ok();
        st.site
            .as_ref()
            .map(|s| s.public_urls.clone())
            .unwrap_or_default()
    }

    /// As set; else the site's outside names with the link's own port (forwarded as the same
    /// number).
    fn link_addrs(&self) -> Vec<String> {
        let port = self.0.link_port.load(Ordering::Relaxed);
        if !self.0.link_public.is_empty() || port == 0 {
            return self.0.link_public.clone();
        }
        let st = self.0.st.lock_ok();
        let hosts = st.site.iter().flat_map(|s| &s.link_hosts);
        hosts
            .map(|h| match h.contains(':') {
                true => format!("[{h}]:{port}"),
                false => format!("{h}:{port}"),
            })
            .collect()
    }
}
