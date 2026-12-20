//! A machine link's bandwidth at the Site Manager (idn-link.md §L.4.9): the figures each
//! link's sampler keeps in its `online` (the round trip by the Site Manager's own ping,
//! the traffic each way and the loss each way over the last sample), the link test an
//! application asks for (a bounded burst each way, answered at once, its result in the
//! same `online` and a `site_link_tested` event), what the site needs of a link
//! ([`LinkNeed`]), and `site_link_slow` as the link falls below it and comes back.
//!
//! Up and down are the machine's: up what it sends to the Site Manager, down what it
//! receives from it.

use super::*;
use crate::site_api::ApiError;
use idn_link::bandwidth::{self as bw, Ask, Dir, Leg};

/// How often a link is sampled by default ([`LinkLimits::sample`]).
pub const SAMPLE_DEFAULT: Duration = Duration::from_secs(10);
/// The most one way of a link test sends by default, MiB ([`LinkLimits::test_mb`]).
pub const TEST_MB_DEFAULT: u64 = 16;
/// The longest one way of a link test sends by default, ms ([`LinkLimits::test_time`]).
pub const TEST_MS_DEFAULT: u64 = 5000;
/// The traffic either way over which a link test is refused by default, kbit/s
/// ([`LinkLimits::test_busy_kbps`]).
pub const TEST_BUSY_KBPS_DEFAULT: u64 = 2000;
/// Link tests running at once on the site at most.
pub const TESTS_AT_ONCE: usize = 2;
/// Samples in a row over a limit before the link counts as slow for it.
const SLOW_AFTER: u32 = 2;
/// How long the Site Manager waits for its ping's answer.
const PING_WAIT: Duration = Duration::from_secs(15);
/// A test's states.
const RUNNING: &str = "running";
const DONE: &str = "done";
const FAILED: &str = "failed";

/// A machine link's bandwidth figures, in its `online` (idn-link.md §L.4.9).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Bandwidth {
    /// What the machine sent over the link in the last sample, kbit/s (traffic carried,
    /// not what the link could carry: the link test says that).
    pub up_kbps: Option<u64>,
    /// What the machine received over the link in the last sample, kbit/s.
    pub down_kbps: Option<u64>,
    /// The share of the machine's packets lost in the last sample, % (QUIC only; none
    /// with fewer than 20 packets sent).
    pub up_loss_pct: Option<f64>,
    /// The share of the Site Manager's packets to the machine lost, %, as `up_loss_pct`.
    pub down_loss_pct: Option<f64>,
    /// The last sample's length, ms, and when it was taken (ms since 1970); 0: none yet.
    pub sample_ms: u64,
    pub at_ms: i64,
    /// Why the link counts as slow now: `rtt`, `loss` (over the site's limit two samples
    /// in a row), `test_up`, `test_down` (its last test under what was needed); empty: it
    /// doesn't.
    pub slow: Vec<String>,
    /// Since when it has (ms since 1970).
    pub slow_since_ms: Option<i64>,
    /// The last link test on this link, running or ended.
    pub test: Option<LinkTest>,
    /// Samples in a row over the round-trip and loss limits.
    #[serde(skip)]
    rtt_over: u32,
    #[serde(skip)]
    loss_over: u32,
    /// Bumped as a test starts and ends: a sample that overlaps one is dropped.
    #[serde(skip)]
    test_changes: u64,
}

impl Bandwidth {
    fn testing(&self) -> bool {
        self.test.as_ref().is_some_and(|t| t.state == RUNNING)
    }
}

/// A link test (idn-link.md §L.4.9): asked, running, then its result.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LinkTest {
    /// `running`, `done` or `failed`.
    pub state: String,
    /// When it started and ended (ms since 1970).
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    /// Its limits each way: bytes, ms.
    pub max_bytes: u64,
    pub max_ms: u64,
    /// What the service needs, kbit/s (0: not judged).
    pub need_up_kbps: u64,
    pub need_down_kbps: u64,
    /// Each way as measured where it arrived (`kbps`, `bytes`, `ms`, `limited_by`).
    pub up: Option<Leg>,
    pub down: Option<Leg>,
    /// Both ways at least what is needed; none with nothing needed, or failed.
    pub enough: Option<bool>,
    /// Why it failed.
    pub error: Option<String>,
}

/// What the site needs of a machine's link (idn-link.md §L.4.9), a site setting: under
/// it the link counts as slow (`site_link_slow`). 0: not checked.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkNeed {
    /// The bitrate a service needs up and down, kbit/s: a link test under either is slow
    /// (and the default of a test that names none).
    pub up_kbps: u64,
    pub down_kbps: u64,
    /// A round trip over this, ms, two samples in a row (or no answer to the ping).
    pub rtt_ms: u64,
    /// A loss either way over this, %, two samples in a row.
    pub loss_pct: f64,
}

impl Default for LinkNeed {
    /// No bitrate; 500 ms; 5 %.
    fn default() -> LinkNeed {
        LinkNeed {
            up_kbps: 0,
            down_kbps: 0,
            rtt_ms: 500,
            loss_pct: 5.0,
        }
    }
}

/// A change to [`LinkNeed`]: those given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
pub struct LinkNeedChange {
    #[serde(default)]
    pub up_kbps: Option<u64>,
    #[serde(default)]
    pub down_kbps: Option<u64>,
    #[serde(default)]
    pub rtt_ms: Option<u64>,
    #[serde(default)]
    pub loss_pct: Option<f64>,
}

/// The most a bitrate setting may be, kbit/s (100 Gbit/s).
const MAX_KBPS: u64 = 100_000_000;

impl LinkNeedChange {
    /// `need` with these changes, checked.
    pub fn applied(&self, mut need: LinkNeed) -> io::Result<LinkNeed> {
        let bad = |m: &str| Err(idn_common::err::invalid_input(m));
        if let Some(v) = self.up_kbps {
            if v > MAX_KBPS {
                return bad("up_kbps: 0 to 100000000 kbit/s");
            }
            need.up_kbps = v;
        }
        if let Some(v) = self.down_kbps {
            if v > MAX_KBPS {
                return bad("down_kbps: 0 to 100000000 kbit/s");
            }
            need.down_kbps = v;
        }
        if let Some(v) = self.rtt_ms {
            if v > 60_000 {
                return bad("rtt_ms: 0 to 60000 ms");
            }
            need.rtt_ms = v;
        }
        if let Some(v) = self.loss_pct {
            if !(0.0..=100.0).contains(&v) {
                return bad("loss_pct: 0 to 100 %");
            }
            need.loss_pct = v;
        }
        Ok(need)
    }
}

/// Why a link test didn't start ([`SiteManager::link_test`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestRefused {
    /// No such machine (404).
    NoSuchMachine,
    /// The machine isn't connected on the link (503).
    NotLinked,
    /// A test of this machine runs already, the site's limit runs, or the link is busy
    /// (409): why.
    Busy(String),
    /// What was asked is wrong (400): why.
    Bad(String),
}

impl std::fmt::Display for TestRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TestRefused::NoSuchMachine => f.write_str("no such machine"),
            TestRefused::NotLinked => f.write_str("the machine isn't connected on the link"),
            TestRefused::Busy(why) | TestRefused::Bad(why) => f.write_str(why),
        }
    }
}

impl From<TestRefused> for ApiError {
    fn from(r: TestRefused) -> ApiError {
        let m = r.to_string();
        match r {
            TestRefused::NoSuchMachine => ApiError::NotFound(m),
            TestRefused::NotLinked => ApiError::Unavailable(m),
            TestRefused::Busy(_) => ApiError::Conflict(m),
            TestRefused::Bad(_) => ApiError::BadRequest(m),
        }
    }
}

/// Whether a way of a test is under what is needed (0: not judged). One too short to give
/// a rate counts as nothing.
fn under(leg: Option<&Leg>, need: u64) -> bool {
    need > 0 && leg.is_some_and(|l| l.kbps.unwrap_or(0) < need)
}

/// Whether a test that ended met what was needed; none with nothing needed or failed.
pub(crate) fn enough(t: &LinkTest) -> Option<bool> {
    if t.state != DONE || (t.need_up_kbps == 0 && t.need_down_kbps == 0) {
        return None;
    }
    Some(!under(t.up.as_ref(), t.need_up_kbps) && !under(t.down.as_ref(), t.need_down_kbps))
}

/// Why a link counts as slow, from its samples over the limits in a row and its last test.
pub(crate) fn slow_reasons(rtt_over: u32, loss_over: u32, test: Option<&LinkTest>) -> Vec<String> {
    let mut out = Vec::new();
    if rtt_over >= SLOW_AFTER {
        out.push("rtt".to_owned());
    }
    if loss_over >= SLOW_AFTER {
        out.push("loss".to_owned());
    }
    if let Some(t) = test.filter(|t| t.state == DONE) {
        if under(t.up.as_ref(), t.need_up_kbps) {
            out.push("test_up".to_owned());
        }
        if under(t.down.as_ref(), t.need_down_kbps) {
            out.push("test_down".to_owned());
        }
    }
    out
}

/// A sample's round trip over the limit: no answer, or longer than `rtt_ms` (0: never).
pub(crate) fn rtt_over(answered: bool, rtt_ms: f64, need: &LinkNeed) -> bool {
    need.rtt_ms > 0 && (!answered || rtt_ms > need.rtt_ms as f64)
}

/// A sample's loss over the limit either way (0: never); a way with no figure isn't.
pub(crate) fn loss_over(up: Option<f64>, down: Option<f64>, need: &LinkNeed) -> bool {
    need.loss_pct > 0.0 && [up, down].into_iter().flatten().any(|l| l > need.loss_pct)
}

/// A link's slow state starting or ending.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SlowChange {
    /// It counts as slow now, for these reasons.
    Started(Vec<String>),
    /// It no longer does, after this many seconds.
    Ended(u64),
}

/// `b`'s reasons judged again at `now_ms`: its `slow` set, and the change to tell.
pub(crate) fn judge(b: &mut Bandwidth, now_ms: i64) -> Option<SlowChange> {
    let reasons = slow_reasons(b.rtt_over, b.loss_over, b.test.as_ref());
    let was = !b.slow.is_empty();
    let is = !reasons.is_empty();
    b.slow = reasons.clone();
    match (was, is) {
        (false, true) => {
            b.slow_since_ms = Some(now_ms);
            Some(SlowChange::Started(reasons))
        }
        (true, false) => {
            let since = b.slow_since_ms.take().unwrap_or(now_ms);
            Some(SlowChange::Ended(((now_ms - since).max(0) / 1000) as u64))
        }
        _ => None,
    }
}

/// "12 s", "3 min", "2 h".
fn lasted(secs: u64) -> String {
    if secs < 120 {
        format!("{secs} s")
    } else if secs < 2 * 3600 {
        format!("{} min", secs / 60)
    } else {
        format!("{} h", secs / 3600)
    }
}

/// The figure of a way, for the events' text.
fn rate_text(leg: Option<&Leg>) -> String {
    match leg.and_then(|l| l.kbps) {
        Some(k) => format!("{k} kbit/s"),
        None => "too little to say".to_owned(),
    }
}

/// The machine's packet counts in its answer to the Site Manager's ping (QUIC only).
fn machine_packets(answer: &[u8]) -> Option<(u64, u64)> {
    let v: serde_json::Value = serde_json::from_slice(answer).ok()?;
    Some((v["sent_packets"].as_u64()?, v["lost_packets"].as_u64()?))
}

/// The Site Manager's own ping on `link`: the machine's answer.
async fn ping(link: &Link) -> io::Result<Vec<u8>> {
    tokio::time::timeout(PING_WAIT, async {
        let (mut s, mut r) = link.open().await?;
        wire::write_item(&mut s, &Item::new(wire::OP_PING, "idn.ping", Vec::new())).await?;
        tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
        wire::read_answer(&mut r).await.map(|(_, p)| p)
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer to the ping"))?
}

impl SiteManager {
    /// What the site needs of a machine's link now (idn-link.md §L.4.9).
    pub fn link_need(&self) -> LinkNeed {
        self.saved_settings().link_need.unwrap_or_default()
    }

    /// Changes what the site needs of a machine's link (those given), kept in the site's
    /// store; returns it as it now is. A commit: not on the runtime's workers.
    pub fn set_link_need(&self, change: &LinkNeedChange) -> io::Result<LinkNeed> {
        let need = change.applied(self.link_need())?;
        self.update_settings(|s| s.link_need = Some(need))?;
        Ok(need)
    }

    /// A machine's name in the events about it: the machine list's one rule
    /// (`crate::machines::name_now`); its fingerprint's start when it has none.
    fn event_name(&self, fp: &str) -> String {
        let a = &self.0.authority;
        let reported = a
            .node_reports()
            .into_iter()
            .find(|r| r.fingerprint == fp)
            .and_then(|r| r.report.attr("name").map(str::to_owned));
        let enrolled = a
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == fp)
            .map(|d| d.name)
            .unwrap_or_default();
        let record = self.machine(fp).map(|m| m.name);
        let name = crate::machines::name_now(reported.as_deref(), record.as_deref(), &enrolled);
        if name.is_empty() {
            fp.get(..16).unwrap_or(fp).to_owned()
        } else {
            name.to_owned()
        }
    }

    /// A typed event about machine `fp` into the journal, off the runtime's workers: `text`
    /// made from the machine's name, which goes into the fields as `machine`.
    fn tell(
        &self,
        fp: &str,
        name: &'static str,
        level: &'static str,
        text: impl FnOnce(&str) -> String + std::marker::Send + 'static,
        mut fields: serde_json::Value,
    ) {
        let (me, fp) = (self.clone(), fp.to_owned());
        self.0.rt.spawn_blocking(move || {
            let who = me.event_name(&fp);
            fields["fingerprint"] = fp.as_str().into();
            fields["machine"] = who.as_str().into();
            me.0.journal.emit(name, level, &text(&who), fields);
        });
    }

    /// `site_link_slow` starting or ending for machine `fp`, its figures `b`, `rtt_ms` and
    /// the site's limits `need` as they were.
    fn tell_slow(
        &self,
        fp: &str,
        change: SlowChange,
        b: &Bandwidth,
        rtt_ms: Option<f64>,
        need: &LinkNeed,
    ) {
        match change {
            SlowChange::Started(reasons) => {
                let t = b.test.as_ref();
                let said: Vec<String> = reasons
                    .iter()
                    .map(|r| match r.as_str() {
                        "rtt" => match rtt_ms {
                            Some(ms) => format!("round trip {ms:.0} ms, over {} ms", need.rtt_ms),
                            None => "no answer to its ping".to_owned(),
                        },
                        "loss" => format!(
                            "{:.1} % lost up, {:.1} % down, over {} %",
                            b.up_loss_pct.unwrap_or(0.0),
                            b.down_loss_pct.unwrap_or(0.0),
                            need.loss_pct
                        ),
                        "test_up" => format!(
                            "{} up, under the {} kbit/s needed",
                            rate_text(t.and_then(|t| t.up.as_ref())),
                            t.map_or(0, |t| t.need_up_kbps)
                        ),
                        "test_down" => format!(
                            "{} down, under the {} kbit/s needed",
                            rate_text(t.and_then(|t| t.down.as_ref())),
                            t.map_or(0, |t| t.need_down_kbps)
                        ),
                        other => other.to_owned(),
                    })
                    .collect();
                let fields = serde_json::json!({
                    "reasons": reasons,
                    "rtt_ms": rtt_ms,
                    "bandwidth": b,
                });
                let said = said.join("; ");
                self.tell(
                    fp,
                    "site_link_slow",
                    "warning",
                    move |who| format!("{who}: the link to the Site Manager is slow ({said})"),
                    fields,
                );
            }
            SlowChange::Ended(secs) => self.tell(
                fp,
                "site_link_slow",
                "ok",
                move |who| {
                    format!(
                        "{who}: the link to the Site Manager is no longer slow after {}",
                        lasted(secs)
                    )
                },
                serde_json::json!({"over": true}),
            ),
        }
    }

    /// Samples machine `fp`'s link every [`LinkLimits::sample`] while it is the machine's
    /// (number `id`): the round trip by a ping of the Site Manager's own (answered by the
    /// machine at once, with its packet counts on QUIC), the traffic and loss each way
    /// since the last sample, and the slow state judged again. A sample a link test
    /// overlaps is dropped (its traffic is the test's), and so is the first (the ping's
    /// own span).
    pub(super) async fn measure_link(self, fp: String, link: Link, id: u64) {
        let every = self.0.cfg.link.sample;
        let mut base = (std::time::Instant::now(), link.stats(), None);
        let mut seen_changes = 0u64;
        // The first round's span is the ping alone: its round trip, no rates.
        let mut first = true;
        loop {
            let t0 = std::time::Instant::now();
            let answer = ping(&link).await;
            let rtt = (t0.elapsed().as_secs_f64() * 1e4).round() / 10.0;
            let theirs = answer.as_deref().ok().and_then(machine_packets);
            let now = (std::time::Instant::now(), link.stats(), theirs);
            let mine = bw::rates(&base.1, &now.1, now.0.duration_since(base.0));
            let up_loss = bw::packets_loss(base.2, now.2);
            let span = now.0.duration_since(base.0);
            base = now;
            let need = self.link_need();
            let told = {
                let mut on = self.0.online.lock_ok();
                let o = match on.get_mut(&fp) {
                    Some((_, o, me)) if *me == id => o,
                    // Replaced or gone: done.
                    _ => return,
                };
                if answer.is_ok() {
                    o.rtt_ms = Some(rtt);
                }
                let rtt_ms = o.rtt_ms;
                let b = &mut o.bandwidth;
                if std::mem::take(&mut first) || b.testing() || b.test_changes != seen_changes {
                    seen_changes = b.test_changes;
                    None
                } else {
                    b.up_kbps = mine.received_kbps;
                    b.down_kbps = mine.sent_kbps;
                    b.up_loss_pct = up_loss;
                    b.down_loss_pct = mine.loss_pct;
                    b.sample_ms = span.as_millis() as u64;
                    b.at_ms = wire::now_ms();
                    b.rtt_over = if rtt_over(answer.is_ok(), rtt, &need) {
                        b.rtt_over + 1
                    } else {
                        0
                    };
                    b.loss_over = if loss_over(b.up_loss_pct, b.down_loss_pct, &need) {
                        b.loss_over + 1
                    } else {
                        0
                    };
                    let change = judge(b, wire::now_ms());
                    change.map(|c| (c, b.clone(), rtt_ms))
                }
            };
            if let Some((change, b, rtt_ms)) = told {
                self.tell_slow(&fp, change, &b, rtt_ms, &need);
            }
            tokio::select! {
                _ = link.closed() => return,
                _ = tokio::time::sleep(every) => {}
            }
        }
    }

    /// Starts a link test of machine `fp` (idn-link.md §L.4.9), answered at once: `{ok,
    /// started_ms, max_bytes, max_ms, need_up_kbps, need_down_kbps}`. `ask` may carry
    /// `need_up_kbps` / `need_down_kbps` (none: the site's [`LinkNeed`]). Refused (409)
    /// while one of this machine runs, while [`TESTS_AT_ONCE`] run on the site, and while
    /// the link carries more than [`LinkLimits::test_busy_kbps`] either way; 503 when
    /// the machine isn't on the link, 404 for no such machine. The result goes into its
    /// `online.bandwidth.test` and a `site_link_tested` event.
    pub fn link_test(
        &self,
        fp: &str,
        ask: &serde_json::Value,
    ) -> Result<serde_json::Value, TestRefused> {
        let need_of = |k: &str, site: u64| -> Result<u64, TestRefused> {
            match &ask[k] {
                serde_json::Value::Null => Ok(site),
                v => v
                    .as_u64()
                    .filter(|n| *n <= MAX_KBPS)
                    .ok_or_else(|| TestRefused::Bad(format!("{k}: 0 to {MAX_KBPS} kbit/s"))),
            }
        };
        let site = self.link_need();
        let need_up = need_of("need_up_kbps", site.up_kbps)?;
        let need_down = need_of("need_down_kbps", site.down_kbps)?;
        let cfg = &self.0.cfg;
        let max_bytes = cfg
            .link
            .test_mb
            .saturating_mul(1 << 20)
            .clamp(1, bw::MAX_BYTES);
        let max_ms =
            (cfg.link.test_time.as_millis() as u64).clamp(1, bw::MAX_TIME.as_millis() as u64);
        let test = LinkTest {
            state: RUNNING.to_owned(),
            started_ms: wire::now_ms(),
            ended_ms: None,
            max_bytes,
            max_ms,
            need_up_kbps: need_up,
            need_down_kbps: need_down,
            up: None,
            down: None,
            enough: None,
            error: None,
        };
        let started = {
            let mut on = self.0.online.lock_ok();
            let running = on
                .values()
                .filter(|(_, o, _)| o.bandwidth.testing())
                .count();
            on.get_mut(fp)
                .map(|(link, o, id)| self.test_starts(link, o, *id, running, &test))
        };
        let (link, id) = match started {
            Some(r) => r?,
            None if self.machine(fp).is_some() => return Err(TestRefused::NotLinked),
            None => return Err(TestRefused::NoSuchMachine),
        };
        self.0
            .rt
            .spawn(self.clone().run_test(fp.to_owned(), link, id, test.clone()));
        Ok(serde_json::json!({
            "ok": true,
            "started_ms": test.started_ms,
            "max_bytes": max_bytes,
            "max_ms": max_ms,
            "need_up_kbps": need_up,
            "need_down_kbps": need_down,
        }))
    }

    /// A test `test` starting on a machine's link `link` (number `id`, its `online` `o`),
    /// `running` running on the site now: refused, or marked running.
    fn test_starts(
        &self,
        link: &Link,
        o: &mut Online,
        id: u64,
        running: usize,
        test: &LinkTest,
    ) -> Result<(Link, u64), TestRefused> {
        if o.bandwidth.testing() {
            return Err(TestRefused::Busy(
                "a link test of this machine runs already".into(),
            ));
        }
        if running >= TESTS_AT_ONCE {
            return Err(TestRefused::Busy(format!(
                "{running} link tests run on the site already; try again when one ends"
            )));
        }
        let busy = self.0.cfg.link.test_busy_kbps;
        let carried = o
            .bandwidth
            .up_kbps
            .unwrap_or(0)
            .max(o.bandwidth.down_kbps.unwrap_or(0));
        if busy > 0 && carried > busy {
            return Err(TestRefused::Busy(format!(
                "the link carries {carried} kbit/s now, over the {busy} kbit/s a test may start at"
            )));
        }
        o.bandwidth.test = Some(test.clone());
        o.bandwidth.test_changes += 1;
        Ok((link.clone(), id))
    }

    /// Runs the test `test` on machine `fp`'s link (number `id`): down, then up, one way at
    /// a time; its result kept and told.
    async fn run_test(self, fp: String, link: Link, id: u64, mut test: LinkTest) {
        for dir in [Dir::Down, Dir::Up] {
            let ask = Ask {
                dir,
                bytes: test.max_bytes,
                ms: test.max_ms,
            };
            match bw::ask(&link, ask).await {
                Ok(leg) if dir == Dir::Down => test.down = Some(leg),
                Ok(leg) => test.up = Some(leg),
                Err(e) => {
                    let way = if dir == Dir::Down { "down" } else { "up" };
                    test.error = Some(format!("{way}: {e}"));
                    break;
                }
            }
        }
        test.state = if test.error.is_some() { FAILED } else { DONE }.to_owned();
        test.ended_ms = Some(wire::now_ms());
        test.enough = enough(&test);
        let need = self.link_need();
        let slow = {
            let mut on = self.0.online.lock_ok();
            match on.get_mut(&fp) {
                Some((_, o, me)) if *me == id => {
                    let rtt_ms = o.rtt_ms;
                    let b = &mut o.bandwidth;
                    b.test = Some(test.clone());
                    b.test_changes += 1;
                    let change = judge(b, wire::now_ms());
                    change.map(|c| (c, b.clone(), rtt_ms))
                }
                // The link it ran on is gone: its result is told all the same.
                _ => None,
            }
        };
        let level = match (&test.error, test.enough) {
            (Some(_), _) => "error",
            (None, Some(false)) => "warning",
            _ => "info",
        };
        let t = test.clone();
        let text = move |who: &str| match &t.error {
            Some(e) => format!("{who}: the link test failed: {e}"),
            None => {
                let mut s = format!(
                    "{who}: link test: {} up, {} down",
                    rate_text(t.up.as_ref()),
                    rate_text(t.down.as_ref())
                );
                let mut short = Vec::new();
                if under(t.up.as_ref(), t.need_up_kbps) {
                    short.push(format!("{} kbit/s needed up", t.need_up_kbps));
                }
                if under(t.down.as_ref(), t.need_down_kbps) {
                    short.push(format!("{} kbit/s needed down", t.need_down_kbps));
                }
                if !short.is_empty() {
                    s.push_str(&format!(", under the {}", short.join(" and the ")));
                }
                s
            }
        };
        self.tell(
            &fp,
            "site_link_tested",
            level,
            text,
            serde_json::json!({"transport": link.transport, "test": test}),
        );
        if let Some((change, b, rtt_ms)) = slow {
            self.tell_slow(&fp, change, &b, rtt_ms, &need);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg(kbps: Option<u64>) -> Leg {
        Leg {
            kbps,
            bytes: 1000,
            ms: 100,
            limited_by: "time".into(),
        }
    }

    fn done(up: Option<u64>, down: Option<u64>, need: (u64, u64)) -> LinkTest {
        LinkTest {
            state: DONE.into(),
            started_ms: 1,
            ended_ms: Some(2),
            max_bytes: 1,
            max_ms: 1,
            need_up_kbps: need.0,
            need_down_kbps: need.1,
            up: Some(leg(up)),
            down: Some(leg(down)),
            enough: None,
            error: None,
        }
    }

    #[test]
    fn a_test_against_what_is_needed() {
        assert_eq!(
            enough(&done(Some(900), Some(5000), (0, 0))),
            None,
            "nothing needed"
        );
        assert_eq!(
            enough(&done(Some(900), Some(5000), (800, 4000))),
            Some(true)
        );
        assert_eq!(
            enough(&done(Some(700), Some(5000), (800, 4000))),
            Some(false)
        );
        assert_eq!(
            enough(&done(Some(900), None, (0, 4000))),
            Some(false),
            "too little: nothing"
        );
        let mut failed = done(None, None, (800, 0));
        failed.state = FAILED.into();
        assert_eq!(enough(&failed), None);
        assert_eq!(
            slow_reasons(0, 0, Some(&done(Some(700), Some(3000), (800, 4000)))),
            ["test_up", "test_down"]
        );
        assert!(
            slow_reasons(0, 0, Some(&failed)).is_empty(),
            "a failed test says nothing"
        );
    }

    #[test]
    fn slow_after_two_samples_over_a_limit() {
        let need = LinkNeed::default();
        assert!(rtt_over(true, 501.0, &need));
        assert!(!rtt_over(true, 500.0, &need));
        assert!(rtt_over(false, 0.0, &need), "no answer");
        let off = LinkNeed {
            rtt_ms: 0,
            loss_pct: 0.0,
            ..need
        };
        assert!(!rtt_over(false, 9000.0, &off), "not checked");
        assert!(loss_over(Some(6.0), None, &need));
        assert!(loss_over(None, Some(5.5), &need));
        assert!(!loss_over(Some(5.0), None, &need));
        assert!(!loss_over(None, None, &need), "no figure: not over");
        assert!(!loss_over(Some(50.0), None, &off));
        assert!(
            slow_reasons(1, 1, None).is_empty(),
            "one sample is a hiccup"
        );
        assert_eq!(slow_reasons(2, 0, None), ["rtt"]);
        assert_eq!(slow_reasons(3, 2, None), ["rtt", "loss"]);
    }

    #[test]
    fn slow_starts_once_and_ends_once() {
        let mut b = Bandwidth::default();
        assert_eq!(judge(&mut b, 1_000), None);
        b.rtt_over = 2;
        assert_eq!(
            judge(&mut b, 2_000),
            Some(SlowChange::Started(vec!["rtt".into()]))
        );
        assert_eq!(b.slow_since_ms, Some(2_000));
        b.loss_over = 2;
        assert_eq!(judge(&mut b, 3_000), None, "still slow: no new event");
        assert_eq!(b.slow, ["rtt", "loss"]);
        b.rtt_over = 0;
        b.loss_over = 0;
        assert_eq!(judge(&mut b, 65_000), Some(SlowChange::Ended(63)));
        assert!(b.slow.is_empty() && b.slow_since_ms.is_none());
        assert_eq!(lasted(63), "63 s");
        assert_eq!(lasted(600), "10 min");
        assert_eq!(lasted(7200), "2 h");
    }

    #[test]
    fn what_the_site_needs_changes_as_given() {
        let need = LinkNeed::default();
        assert_eq!((need.up_kbps, need.rtt_ms, need.loss_pct), (0, 500, 5.0));
        let c: LinkNeedChange =
            serde_json::from_str(r#"{"up_kbps": 8000, "loss_pct": 2.5}"#).unwrap();
        let n = c.applied(need).unwrap();
        assert_eq!(
            (n.up_kbps, n.down_kbps, n.rtt_ms, n.loss_pct),
            (8000, 0, 500, 2.5)
        );
        let bad: LinkNeedChange = serde_json::from_str(r#"{"loss_pct": 101}"#).unwrap();
        assert_eq!(
            bad.applied(need).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // Kept as a whole, read back with the defaults for what is missing.
        let kept: LinkNeed = serde_json::from_str(r#"{"down_kbps": 20000}"#).unwrap();
        assert_eq!((kept.down_kbps, kept.rtt_ms), (20000, 500));
        assert_eq!(
            machine_packets(br#"{"sent_packets": 40, "lost_packets": 2}"#),
            Some((40, 2))
        );
        assert_eq!(machine_packets(b""), None, "the WebSocket: none");
    }

    /// The figures as the machine list carries them: units in the names, the test inside.
    #[test]
    fn the_figures_as_listed() {
        let b = Bandwidth {
            up_kbps: Some(1200),
            down_kbps: Some(800),
            up_loss_pct: Some(0.5),
            down_loss_pct: None,
            sample_ms: 10_000,
            at_ms: 5,
            slow: vec!["test_up".into()],
            slow_since_ms: Some(5),
            test: Some(done(Some(700), Some(9000), (800, 0))),
            ..Default::default()
        };
        let v = serde_json::to_value(&b).unwrap();
        let keys: std::collections::BTreeSet<&str> =
            v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "at_ms",
                "down_kbps",
                "down_loss_pct",
                "sample_ms",
                "slow",
                "slow_since_ms",
                "test",
                "up_kbps",
                "up_loss_pct"
            ]
            .into()
        );
        assert_eq!(v["test"]["up"]["kbps"], 700);
        assert_eq!(v["test"]["up"]["limited_by"], "time");
    }
}
