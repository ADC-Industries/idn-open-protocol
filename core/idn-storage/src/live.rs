//! Transfers paused or slowed while the site is live ([`Live`]): one order for all the
//! transfers of a [`crate::Storage`], whatever location they go to. Each follows its own:
//! a Site Manager and a Node in one program are two, as they are in two programs, and each
//! may have an order of its own. (One order was the whole program's: the last one given
//! held for both, and a Node that left its site let the Site Manager's transfers go on.)
//!
//! *Paused*, a transfer stays where it is with what it has done, and its connection is kept:
//! the limiter it asks how long to wait ([`crate::Limiter`]) answers with a long wait each
//! time, rclone is given a limit that is next to nothing. *Slowed*, each location takes at
//! most the order's limit, or its own when that is lower.
//!
//! Every order lifts by itself after a time ([`LIFT_AFTER`] when none is said): whoever gave
//! it may be gone, and copies mustn't stay paused for ever.

use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// How long an order holds when it doesn't say.
pub const LIFT_AFTER: Duration = Duration::from_secs(6 * 3600);
/// The shortest and the longest an order may hold.
pub const LIFT_LEAST: Duration = Duration::from_secs(60);
pub const LIFT_MOST: Duration = Duration::from_secs(7 * 86_400);
/// How often the time is looked at while an order holds.
const LOOK: Duration = Duration::from_millis(500);

/// What transfers do while the site is live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveMode {
    /// They wait where they are.
    Pause,
    /// Each location takes at most this limit (as rclone writes one: `2M`, `1M:off`).
    Slow(String),
}

/// An order to pause or slow transfers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRule {
    pub mode: LiveMode,
    /// It lifts by itself after this.
    pub lift_after: Duration,
}

impl LiveRule {
    /// From a call's fields: `mode` `pause`, `slow` (with `limit`) or `resume` (`None`), and
    /// `lift_after_s` (left out: [`LIFT_AFTER`]). The error says what is wrong.
    pub fn from_json(v: &Value) -> Result<Option<LiveRule>, String> {
        let mode = match v["mode"].as_str().unwrap_or("") {
            "resume" => return Ok(None),
            "pause" => LiveMode::Pause,
            "slow" => LiveMode::Slow(v["limit"].as_str().unwrap_or("").trim().to_owned()),
            _ => return Err("mode: pause, slow or resume".into()),
        };
        let lift_after = match &v["lift_after_s"] {
            Value::Null => LIFT_AFTER,
            s => Duration::from_secs(s.as_u64().ok_or("lift_after_s: seconds")?),
        };
        let r = LiveRule { mode, lift_after };
        r.check().map_err(|e| e.to_string())?;
        Ok(Some(r))
    }

    /// As [`LiveRule::from_json`] reads it.
    pub fn to_json(&self) -> Value {
        let mut v = mode_json(&self.mode);
        v["lift_after_s"] = json!(self.lift_after.as_secs());
        v
    }

    /// Whether it can be followed.
    pub fn check(&self) -> io::Result<()> {
        if let LiveMode::Slow(l) = &self.mode
            && (!idn_rclone::rc::limit_ok(l) || crate::limit::rates(l) == (0, 0))
        {
            return Err(idn_common::err::invalid_input(
                "limit: needed to slow (5M, 500k, 1M:off)",
            ));
        }
        if !(LIFT_LEAST..=LIFT_MOST).contains(&self.lift_after) {
            return Err(idn_common::err::invalid_input(format!(
                "lift_after_s: {} to {}",
                LIFT_LEAST.as_secs(),
                LIFT_MOST.as_secs()
            )));
        }
        Ok(())
    }
}

fn mode_json(m: &LiveMode) -> Value {
    match m {
        LiveMode::Pause => json!({"mode": "pause"}),
        LiveMode::Slow(l) => json!({"mode": "slow", "limit": l}),
    }
}

/// An order that holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveNow {
    pub mode: LiveMode,
    /// When it was given, and when it lifts by itself (Unix seconds).
    pub since: u64,
    pub lifts_at: u64,
}

impl LiveNow {
    /// `{"mode": "pause" | "slow", "limit"?, "since", "lifts_at"}`.
    pub fn to_json(&self) -> Value {
        let mut v = mode_json(&self.mode);
        v["since"] = json!(self.since);
        v["lifts_at"] = json!(self.lifts_at);
        v
    }
}

/// An order as it is kept and passed on: with an id, so a machine told again acts once, and
/// the time it lifts, the same however late it arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    pub id: String,
    /// `None`: transfers go on, whatever an order for more than this machine says.
    pub mode: Option<LiveMode>,
    /// Unix seconds.
    pub lifts_at: u64,
}

impl Order {
    /// `rule`, given now.
    pub fn new(rule: &LiveRule) -> Order {
        Order {
            id: new_id(),
            mode: Some(rule.mode.clone()),
            lifts_at: idn_common::epoch::secs() + rule.lift_after.as_secs(),
        }
    }

    /// Transfers go on until `lifts_at`, when what it is an exception to lifts.
    pub fn go_on(lifts_at: u64) -> Order {
        Order {
            id: new_id(),
            mode: None,
            lifts_at,
        }
    }

    /// Whether it still holds.
    pub fn holds(&self) -> bool {
        self.lifts_at > idn_common::epoch::secs()
    }

    /// What is left of it as a rule for transfers here; `None`: they go on.
    pub fn rule(&self) -> Option<LiveRule> {
        let left = self.lifts_at.saturating_sub(idn_common::epoch::secs());
        Some(LiveRule {
            mode: self.mode.clone().filter(|_| left > 0)?,
            lift_after: Duration::from_secs(left).clamp(LIFT_LEAST, LIFT_MOST),
        })
    }

    /// As kept: `{"id", "mode": "pause" | "slow" | "resume", "limit"?, "lifts_at"}`.
    pub fn to_json(&self) -> Value {
        let mut v = match &self.mode {
            Some(m) => mode_json(m),
            None => json!({"mode": "resume"}),
        };
        v["id"] = json!(self.id);
        v["lifts_at"] = json!(self.lifts_at);
        v
    }

    /// As sent to a machine, whose clock may differ: [`Order::to_json`] with
    /// `lift_after_s`, what is left, for `lifts_at`.
    pub fn to_item(&self) -> Value {
        let mut v = self.to_json();
        let left = self.lifts_at.saturating_sub(idn_common::epoch::secs());
        if let Some(m) = v.as_object_mut() {
            m.remove("lifts_at");
        }
        v["lift_after_s"] = json!(left.max(LIFT_LEAST.as_secs()));
        v
    }

    /// From either form.
    pub fn from_json(v: &Value) -> Result<Order, String> {
        let id = v["id"]
            .as_str()
            .filter(|i| !i.is_empty())
            .ok_or("id: needed")?;
        let rule = LiveRule::from_json(v)?;
        let lifts_at = v["lifts_at"].as_u64().unwrap_or_else(|| {
            let after = rule.as_ref().map_or(LIFT_AFTER, |r| r.lift_after);
            idn_common::epoch::secs() + after.as_secs()
        });
        Ok(Order {
            id: id.to_owned(),
            mode: rule.map(|r| r.mode),
            lifts_at,
        })
    }
}

fn new_id() -> String {
    idn_open_protocol::random::token_hex(16)
}

/// What is told when an order comes, changes or lifts.
pub(crate) trait Told: Send + Sync {
    fn live_changed(self: Arc<Self>);
}

#[derive(Default)]
struct State {
    now: Option<LiveNow>,
    /// Counts the orders: a clock that waits for one that was replaced ends.
    order: u64,
    told: Vec<Weak<dyn Told>>,
}

/// Whether transfers are paused or slowed now, and whom to tell.
#[derive(Default)]
pub struct Live {
    state: Mutex<State>,
}

impl Live {
    /// One with no order yet; every [`crate::Speed`] made with it follows it.
    pub fn new() -> Arc<Live> {
        Arc::new(Live::default())
    }

    /// `rule` holds from now on in the place of any before it; `None`: transfers go on as
    /// their locations say.
    pub fn set(self: &Arc<Self>, rule: Option<LiveRule>) -> io::Result<()> {
        let Some(rule) = rule else {
            self.lift(None);
            return Ok(());
        };
        rule.check()?;
        let since = idn_common::epoch::secs();
        let now = LiveNow {
            mode: rule.mode,
            since,
            lifts_at: since + rule.lift_after.as_secs(),
        };
        let (lifts_at, end) = (now.lifts_at, Instant::now() + rule.lift_after);
        let (order, before) = {
            let mut st = self.state.lock_ok();
            st.order += 1;
            (st.order, st.now.replace(now))
        };
        // (By both clocks, whichever is first: one stands while the machine sleeps, the
        // other may be set back.)
        let me = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("idn-storage-live".into())
            .spawn(move || {
                loop {
                    let Some(live) = me.upgrade() else { return };
                    if live.state.lock_ok().order != order {
                        return;
                    }
                    if Instant::now() >= end || idn_common::epoch::secs() >= lifts_at {
                        live.lift(Some(order));
                        return;
                    }
                    drop(live);
                    std::thread::sleep(LOOK);
                }
            });
        if let Err(e) = spawned {
            // (Nothing would lift it.)
            self.state.lock_ok().now = before;
            return Err(e);
        }
        self.tell();
        Ok(())
    }

    /// No order any more (only when it is still `order`, if that is given).
    fn lift(&self, order: Option<u64>) {
        {
            let mut st = self.state.lock_ok();
            if order.is_some_and(|o| o != st.order) {
                return;
            }
            st.order += 1;
            if st.now.take().is_none() {
                return;
            }
        }
        self.tell();
    }

    /// The order that holds now.
    pub fn now(&self) -> Option<LiveNow> {
        self.state.lock_ok().now.clone()
    }

    /// [`Live::now`] as JSON (`null`: none).
    pub fn to_json(&self) -> Value {
        self.now().map_or(Value::Null, |n| n.to_json())
    }

    /// `t` told of every change from now on, while it lives.
    pub(crate) fn follow(&self, t: Weak<dyn Told>) {
        let mut st = self.state.lock_ok();
        st.told.retain(|t| t.strong_count() > 0);
        st.told.push(t);
    }

    fn tell(&self) {
        let told: Vec<Arc<dyn Told>> = {
            let mut st = self.state.lock_ok();
            st.told.retain(|t| t.strong_count() > 0);
            st.told.iter().filter_map(Weak::upgrade).collect()
        };
        for t in told {
            t.live_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_order_as_a_call_gives_it() {
        let read = |v: Value| LiveRule::from_json(&v);
        assert_eq!(read(json!({"mode": "resume"})), Ok(None));
        let p = read(json!({"mode": "pause"})).unwrap().unwrap();
        assert_eq!(p.lift_after, LIFT_AFTER);
        let s = read(json!({"mode": "slow", "limit": "2M", "lift_after_s": 600}))
            .unwrap()
            .unwrap();
        assert_eq!(s.mode, LiveMode::Slow("2M".into()));
        assert_eq!(read(s.to_json()), Ok(Some(s)));
        for bad in [
            json!({}),
            json!({"mode": "stop"}),
            json!({"mode": "slow"}),
            json!({"mode": "slow", "limit": "off"}),
            json!({"mode": "slow", "limit": "fast"}),
            json!({"mode": "pause", "lift_after_s": 1}),
            json!({"mode": "pause", "lift_after_s": "soon"}),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_order_kept_and_passed_on() {
        let rule = LiveRule {
            mode: LiveMode::Slow("1M".into()),
            lift_after: Duration::from_secs(600),
        };
        let o = Order::new(&rule);
        assert!(o.holds());
        assert_eq!(Order::from_json(&o.to_json()), Ok(o.clone()));
        let sent = Order::from_json(&o.to_item()).unwrap();
        assert_eq!((&sent.id, &sent.mode), (&o.id, &o.mode));
        assert!(sent.lifts_at.abs_diff(o.lifts_at) <= 2);
        assert_eq!(o.rule().unwrap().mode, rule.mode);
        let go_on = Order::go_on(o.lifts_at);
        assert_eq!(Order::from_json(&go_on.to_json()), Ok(go_on.clone()));
        assert!(go_on.holds() && go_on.rule().is_none());
        let over = Order { lifts_at: 5, ..o };
        assert!(!over.holds() && over.rule().is_none());
    }

    #[test]
    fn it_lifts_by_itself_and_an_older_order_never_lifts_a_newer_one() {
        let live = Live::new();
        assert_eq!(live.to_json(), Value::Null);
        let rule = |mode| LiveRule {
            mode,
            lift_after: LIFT_LEAST,
        };
        live.set(Some(rule(LiveMode::Pause))).unwrap();
        let first = live.state.lock_ok().order;
        let n = live.now().unwrap();
        assert_eq!(n.lifts_at, n.since + 60);
        assert_eq!(live.to_json()["mode"], "pause");
        live.set(Some(rule(LiveMode::Slow("1M".into())))).unwrap();
        live.lift(Some(first));
        assert_eq!(live.to_json()["limit"], "1M");
        let second = live.state.lock_ok().order;
        live.lift(Some(second));
        assert!(live.now().is_none());
        live.set(Some(rule(LiveMode::Pause))).unwrap();
        live.set(None).unwrap();
        assert!(live.now().is_none());
    }
}
