//! The screens' TVs over HDMI-CEC (§D.8.11): the `tv` command (on, the input, standby),
//! and each TV's power as it says it, asked every [`TV_EVERY`] on a thread of its own (a
//! TV that doesn't answer holds its asker a second).

use super::*;
use crate::typed::TvPowerAsk;

/// How often each screen's TV is asked its power.
pub const TV_EVERY: Duration = Duration::from_secs(10);
/// How soon after a `tv` command its TV is asked again (one turning on says so).
const TV_AFTER_COMMAND: Duration = Duration::from_secs(2);
/// The answer where the machine has no HDMI-CEC.
pub const NO_CEC: &str = "no HDMI-CEC on this machine (Linux with a CEC adapter: the \
     graphics card's own, or a USB one)";

/// What a `tv` command asks of a TV.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TvAsk {
    /// On.
    On,
    /// On, and its input switched to this machine.
    Input,
    Standby,
}

/// A TV's power, as it says it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TvPower {
    On,
    Standby,
    TurningOn,
    TurningOff,
}

impl TvPower {
    fn words(self) -> &'static str {
        match self {
            TvPower::On => "on",
            TvPower::Standby => "in standby",
            TvPower::TurningOn => "turning on",
            TvPower::TurningOff => "going to standby",
        }
    }
}

/// The TV a driver is asked about: its screen, the screen's `cec` setting (empty: the
/// adapter on its connector), and whether it is the machine's only screen (a machine's
/// only adapter that can't say its connector is then this screen's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvAt {
    pub screen: String,
    pub cec: String,
    pub only_screen: bool,
}

/// A screen's TV in the state.
#[derive(Debug, Clone, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub struct TvView {
    /// As the TV last said it; null: it didn't answer.
    pub power: Option<TvPower>,
    /// Why it couldn't be asked, or didn't answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Service {
    /// The `tv` command: run outside the lock (a TV takes up to a second to answer).
    pub(super) fn tv_command(
        &self,
        screen: &ScreenRef,
        power: Option<TvPowerAsk>,
        input: Option<bool>,
    ) -> Result<Value, String> {
        let input = input == Some(true);
        let ask = match (power, input) {
            (None, false) => return Err("tv: power (on or standby), or input: true".into()),
            (Some(TvPowerAsk::Standby), true) => {
                return Err("tv: input turns the TV on: not with standby".into());
            }
            (Some(TvPowerAsk::Standby), false) => TvAsk::Standby,
            (_, true) => TvAsk::Input,
            (Some(TvPowerAsk::On), false) => TvAsk::On,
        };
        let at = {
            let g = self.inner.lock_ok();
            let name = self.resolve(&g, screen)?;
            g.tv_at(&name)
                .ok_or_else(|| format!("{name}: HDMI-CEC is off for this screen (its cec)"))?
        };
        match self.driver.tv(&at, ask) {
            None => return Err(NO_CEC.into()),
            Some(Err(e)) => return Err(format!("{}: {e}", at.screen)),
            Some(Ok(())) => {}
        }
        self.tv_soon.store(true, Ordering::Relaxed);
        let mut g = self.inner.lock_ok();
        self.event(&mut g, "tv_asked", &at.screen, json!({"ask": ask}));
        self.bump(&mut g);
        Ok(json!({"screen": at.screen, "asked": ask}))
    }

    /// Each listed screen's TV asked its power (outside the lock), the state moved where
    /// one changed; a `tv` event where a TV's power went from one known to another.
    pub fn poll_tv(&self) {
        let ats: Vec<TvAt> = {
            let g = self.inner.lock_ok();
            g.screens.iter().filter_map(|s| g.tv_at(&s.name)).collect()
        };
        let seen: Vec<(String, Option<TvView>)> = ats
            .iter()
            .map(|at| {
                let v = self.driver.tv_power(at).map(|r| match r {
                    Ok(p) => TvView {
                        power: Some(p),
                        error: None,
                    },
                    Err(e) => TvView {
                        power: None,
                        error: Some(e),
                    },
                });
                (at.screen.clone(), v)
            })
            .collect();
        let mut g = self.inner.lock_ok();
        let mut changed = false;
        for (name, v) in seen {
            let old = g.tv.get(&name).cloned();
            if old == v {
                continue;
            }
            changed = true;
            if let (Some(was), Some(now)) = (
                old.as_ref().and_then(|o| o.power),
                v.as_ref().and_then(|v| v.power),
            ) {
                self.event(&mut g, "tv", &name, json!({"power": now, "was": was}));
            }
            match v {
                Some(v) => g.tv.insert(name, v),
                None => g.tv.remove(&name),
            };
        }
        let before = g.tv.len();
        g.tv.retain(|k, _| ats.iter().any(|a| a.screen == *k));
        if changed || g.tv.len() != before {
            self.bump(&mut g);
        }
    }

    /// Asks the TVs every [`TV_EVERY`] (sooner after a `tv` command) until
    /// [`Service::stop`].
    pub(super) fn start_tv(self: &Arc<Self>) {
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("idn-display-tv".into())
            .spawn(move || {
                let mut last: Option<Instant> = None;
                while !me.stop.load(Ordering::Relaxed) {
                    let soon = me.tv_soon.load(Ordering::Relaxed);
                    let due = last.is_none_or(|t| {
                        t.elapsed() >= TV_EVERY || (soon && t.elapsed() >= TV_AFTER_COMMAND)
                    });
                    if due {
                        me.tv_soon.store(false, Ordering::Relaxed);
                        me.poll_tv();
                        last = Some(Instant::now());
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            });
    }
}

impl Inner {
    /// The TV of the screen `name`, as a driver is asked about it; `None`: its HDMI-CEC
    /// turned off.
    fn tv_at(&self, name: &str) -> Option<TvAt> {
        let cec = self
            .saved
            .get(name)
            .map(|s| s.settings.cec.clone())
            .unwrap_or_default();
        (cec != "off").then(|| TvAt {
            screen: name.to_owned(),
            cec,
            only_screen: self.screens.len() == 1,
        })
    }
}

/// A `tv` event's words.
pub(super) fn tv_words(screen: &str, f: &Value) -> String {
    let power: Option<TvPower> = serde_json::from_value(f["power"].clone()).ok();
    format!(
        "{screen}: the TV is {}",
        power.map_or("not answering", TvPower::words)
    )
}
