//! The screens' TVs over HDMI-CEC (§D.8.11, §D.8.12): the `tv` command (on, the input,
//! standby, the volume, mute), and each TV's power and sound as it says them, asked every
//! [`TV_EVERY`] on a thread of its own (a TV that doesn't answer holds its asker a second).

use super::*;
use crate::typed::{TvMuteAsk, TvPowerAsk, TvVolumeAsk};

/// How often each screen's TV is asked its power and sound.
pub const TV_EVERY: Duration = Duration::from_secs(10);
/// How soon after a `tv` command its TV is asked again (one turning on says so).
const TV_AFTER_COMMAND: Duration = Duration::from_secs(2);
/// The `tv` commands whose TVs are still to be asked after them: when the first and the
/// last of them ended. (A poll that comes sooner doesn't count: the TV still says what it
/// was.)
#[derive(Debug, Default)]
pub(super) struct TvSoon(Option<(Instant, Instant)>);

impl TvSoon {
    /// A command ended at `now`.
    pub(super) fn command(&mut self, now: Instant) {
        self.0 = Some((self.0.map_or(now, |(first, _)| first), now));
    }

    /// Whether the TVs are to be asked at `now`: [`TV_AFTER_COMMAND`] after a command. A
    /// command later than that first one has its own ask still to come.
    pub(super) fn due(&mut self, now: Instant) -> bool {
        let after = |t: Instant| now.saturating_duration_since(t) >= TV_AFTER_COMMAND;
        match self.0 {
            Some((first, last)) if after(first) => {
                self.0 = (!after(last)).then_some((last, last));
                true
            }
            _ => false,
        }
    }
}

/// The answer where the machine has no HDMI-CEC.
pub use idn_cec::NO_CEC;
/// The most volume steps one `tv` command takes.
pub use idn_cec::STEPS_MOST as TV_STEPS_MOST;

/// What a `tv` command asks of a TV's power.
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

/// A TV's sound, as it says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TvAudio {
    /// 0–100; `None`: it says its mute only.
    pub volume: Option<u8>,
    pub muted: bool,
}

/// A screen's TV as a driver found it at one ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvSeen {
    /// Its power, or why it couldn't be asked or didn't answer.
    pub power: Result<TvPower, String>,
    /// Its sound, where it says it (many TVs answer only while their own speakers play,
    /// some never: no error).
    pub audio: Option<TvAudio>,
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
    /// Its volume, 0–100, where the TV says it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    /// Whether it is muted, where the TV says it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    /// Why it couldn't be asked, or didn't answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Service {
    /// The `tv` command: run outside the lock (a TV takes up to a second to answer). Its
    /// power and input first, then its volume, then its mute; the first the TV didn't take
    /// ends it.
    pub(super) fn tv_command(
        &self,
        screen: &ScreenRef,
        power: Option<TvPowerAsk>,
        input: Option<bool>,
        volume: Option<TvVolumeAsk>,
        steps: Option<u32>,
        mute: Option<TvMuteAsk>,
    ) -> Result<Value, String> {
        let input = input == Some(true);
        let ask = match (power, input) {
            (Some(TvPowerAsk::Standby), true) => {
                return Err("tv: input turns the TV on: not with standby".into());
            }
            (Some(TvPowerAsk::Standby), false) => Some(TvAsk::Standby),
            (_, true) => Some(TvAsk::Input),
            (Some(TvPowerAsk::On), false) => Some(TvAsk::On),
            (None, false) => None,
        };
        if steps.is_some() && volume.is_none() {
            return Err("tv: steps go with volume (up or down)".into());
        }
        if ask.is_none() && volume.is_none() && mute.is_none() {
            return Err(
                "tv: power (on or standby), input: true, volume (up or down) or mute".into(),
            );
        }
        if ask == Some(TvAsk::Standby) && (volume.is_some() || mute.is_some()) {
            return Err(
                "tv: a TV in standby takes no keys: volume and mute not with standby".into(),
            );
        }
        let steps = steps.unwrap_or(1);
        if !(1..=TV_STEPS_MOST).contains(&steps) {
            return Err(format!("tv: steps: 1 to {TV_STEPS_MOST}"));
        }
        let at = {
            let g = self.inner.lock_ok();
            let name = self.resolve(&g, screen)?;
            g.tv_at(&name)
                .ok_or_else(|| format!("{name}: HDMI-CEC is off for this screen (its cec)"))?
        };
        let took = |r: Option<Result<(), String>>| match r {
            None => Err(NO_CEC.to_owned()),
            Some(Err(e)) => Err(format!("{}: {e}", at.screen)),
            Some(Ok(())) => Ok(()),
        };
        let done = ask
            .map_or(Ok(()), |a| took(self.driver.tv(&at, a)))
            .and_then(|()| {
                volume.map_or(Ok(()), |v| {
                    took(self.driver.tv_volume(&at, v == TvVolumeAsk::Up, steps))
                })
            })
            .and_then(|()| mute.map_or(Ok(()), |m| took(self.driver.tv_mute(&at, m.muted()))));
        // (Asked again soon even after a failure: what went before it may have changed it.)
        self.tv_soon.lock_ok().command(Instant::now());
        done?;
        let mut asked = serde_json::Map::new();
        if let Some(a) = ask {
            asked.insert("ask".into(), json!(a));
        }
        if let Some(v) = volume {
            asked.insert("volume".into(), json!(v));
            asked.insert("steps".into(), json!(steps));
        }
        if let Some(m) = mute {
            asked.insert("mute".into(), json!(m));
        }
        let mut g = self.inner.lock_ok();
        self.event(&mut g, "tv_asked", &at.screen, Value::Object(asked.clone()));
        self.bump(&mut g);
        // (The answer names the power's ask `asked`.)
        let mut answer = serde_json::Map::new();
        answer.insert("screen".into(), json!(at.screen));
        for (k, v) in asked {
            answer.insert(if k == "ask" { "asked".into() } else { k }, v);
        }
        Ok(Value::Object(answer))
    }

    /// Each listed screen's TV asked its power and sound (outside the lock), the state
    /// moved where one changed; a `tv` event where a TV's power, volume or mute went from
    /// one known to another.
    pub fn poll_tv(&self) {
        let ats: Vec<TvAt> = {
            let g = self.inner.lock_ok();
            g.screens.iter().filter_map(|s| g.tv_at(&s.name)).collect()
        };
        let seen: Vec<(String, Option<TvView>)> = ats
            .iter()
            .map(|at| {
                let v = self.driver.tv_seen(at).map(|s| {
                    let (volume, muted) =
                        s.audio.map_or((None, None), |a| (a.volume, Some(a.muted)));
                    let (power, error) = match s.power {
                        Ok(p) => (Some(p), None),
                        Err(e) => (None, Some(e)),
                    };
                    TvView {
                        power,
                        volume,
                        muted,
                        error,
                    }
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
            if let (Some(old), Some(now)) = (&old, &v) {
                let mut f = serde_json::Map::new();
                if let (Some(was), Some(p)) = (old.power, now.power)
                    && was != p
                {
                    f.insert("power".into(), json!(p));
                    f.insert("was".into(), json!(was));
                }
                if let (Some(was), Some(vol)) = (old.volume, now.volume)
                    && was != vol
                {
                    f.insert("volume".into(), json!(vol));
                }
                if let (Some(was), Some(m)) = (old.muted, now.muted)
                    && was != m
                {
                    f.insert("muted".into(), json!(m));
                }
                if !f.is_empty() {
                    self.event(&mut g, "tv", &name, Value::Object(f));
                }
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
                    let soon = me.tv_soon.lock_ok().due(Instant::now());
                    if soon || last.is_none_or(|t| t.elapsed() >= TV_EVERY) {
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

/// A `tv` event's words: what changed (its power, volume, mute).
pub(super) fn tv_words(screen: &str, f: &Value) -> String {
    let mut said: Vec<String> = Vec::new();
    if f.get("power").is_some() || (f.get("volume").is_none() && f.get("muted").is_none()) {
        let power: Option<TvPower> = serde_json::from_value(f["power"].clone()).ok();
        said.push(format!(
            "the TV is {}",
            power.map_or("not answering", TvPower::words)
        ));
    }
    if let Some(v) = f["volume"].as_u64() {
        said.push(if said.is_empty() {
            format!("the TV's volume is {v}")
        } else {
            format!("its volume is {v}")
        });
    }
    if let Some(m) = f["muted"].as_bool() {
        let m = if m { "muted" } else { "unmuted" };
        said.push(if said.is_empty() {
            format!("the TV is {m}")
        } else {
            format!("it is {m}")
        });
    }
    format!("{screen}: {}", said.join(", "))
}

/// A `tv_asked` event's words: what the command asked, in its order.
pub(super) fn tv_asked_words(screen: &str, f: &Value) -> String {
    let mut said: Vec<String> = Vec::new();
    match f["ask"].as_str() {
        Some("input") => said.push("on, to this input".into()),
        Some("standby") => said.push("to standby".into()),
        Some(_) => said.push("on".into()),
        None => {}
    }
    if let Some(v) = f["volume"].as_str() {
        let n = f["steps"].as_u64().unwrap_or(1);
        said.push(format!(
            "its volume {v} {n} step{}",
            if n == 1 { "" } else { "s" }
        ));
    }
    match &f["mute"] {
        Value::Bool(true) => said.push("to mute".into()),
        Value::Bool(false) => said.push("to unmute".into()),
        Value::String(_) => said.push("its mute changed over".into()),
        _ => {}
    }
    format!("{screen}: the TV asked {}", said.join(", then "))
}
