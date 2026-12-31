//! How a route's sound is played (by its samples' numbers, on the sound engine): its delay,
//! what its path needs, and every fault counted.

use crate::xml::Element;

/// How a receiver chooses the delay its sound is played at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DelayMode {
    /// What the path needs, and a margin on top so that breaks almost never happen.
    #[default]
    Auto,
    /// What the path needs and no more: the lowest delay, at the price of a break now and
    /// then.
    Lowest,
    /// This many milliseconds, set by hand: kept exactly. What comes too late for it is
    /// missing, covered and counted.
    Set(u32),
}

impl DelayMode {
    /// `auto`, `lowest` or `set`.
    pub fn name(self) -> &'static str {
        match self {
            DelayMode::Auto => "auto",
            DelayMode::Lowest => "lowest",
            DelayMode::Set(_) => "set",
        }
    }

    /// The delay set by hand, in ms.
    pub fn set_ms(self) -> Option<u32> {
        match self {
            DelayMode::Set(ms) => Some(ms),
            DelayMode::Auto | DelayMode::Lowest => None,
        }
    }
}

/// How a transmitter's sound is played by its numbers, and what went wrong so far. The
/// counts begin when the receiver's sound card was opened. Times are from the moment the
/// sound was taken at its source to the moment it is heard.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RoutePlayout {
    /// How the delay is chosen.
    pub mode: DelayMode,
    /// The delay played, in ms.
    pub delay_ms: f64,
    /// The delay the path needs by itself, in ms (no margin, no wait for others).
    pub needs_ms: f64,
    /// Samples that were not there when their time came. (Of a source that stopped, only
    /// the first moments.)
    pub missing_samples: u64,
    /// Gaps in the sound, each covered as far as it can be.
    pub concealed: u64,
    /// The length of all of them, in ms.
    pub concealed_ms: f64,
    /// Those among them that were too long to cover and reached silence.
    pub faded_out: u64,
    /// How often the delay had to rise at once.
    pub rises: u64,
    /// Faults the receiver's sound card told of.
    pub card_errors: u64,
}

impl RoutePlayout {
    /// The delay set by hand is less than the path needs: sound will be missing.
    pub fn too_short(&self) -> bool {
        self.mode
            .set_ms()
            .is_some_and(|ms| self.needs_ms > f64::from(ms))
    }

    /// From its JSON ([`RoutePlayout::json`]); `None` where a figure is missing or isn't one.
    pub fn from_json(v: &serde_json::Value) -> Option<RoutePlayout> {
        let n = |k: &str| v[k].as_u64();
        let ms = |k: &str| v[k].as_f64();
        Some(RoutePlayout {
            mode: match v["mode"].as_str()? {
                "auto" => DelayMode::Auto,
                "lowest" => DelayMode::Lowest,
                "set" => DelayMode::Set(u32::try_from(n("set_ms")?).ok()?),
                _ => return None,
            },
            delay_ms: ms("delay_ms")?,
            needs_ms: ms("needs_ms")?,
            missing_samples: n("missing_samples")?,
            concealed: n("concealed")?,
            concealed_ms: ms("concealed_ms")?,
            faded_out: n("faded_out")?,
            rises: n("rises")?,
            card_errors: n("card_errors")?,
        })
    }

    /// As JSON, for a status.
    pub fn json(&self) -> serde_json::Value {
        // (To a hundredth: more says nothing.)
        let ms = |v: f64| (v * 100.0).round() / 100.0;
        serde_json::json!({
            "mode": self.mode.name(),
            "set_ms": self.mode.set_ms(),
            "delay_ms": ms(self.delay_ms),
            "needs_ms": ms(self.needs_ms),
            "too_short": self.too_short(),
            "missing_samples": self.missing_samples,
            "concealed": self.concealed,
            "concealed_ms": ms(self.concealed_ms),
            "faded_out": self.faded_out,
            "rises": self.rises,
            "card_errors": self.card_errors,
        })
    }
}

/// `e` with a route's playout (a `route_state` `ch`, a status `route`): `playout`, its
/// figures in one attribute, comma-separated: the mode (`auto`, `lowest`, or the ms set by
/// hand), `delay_ms`, `needs_ms`, `missing_samples`, `concealed`, `concealed_ms`,
/// `faded_out`, `rises`, `card_errors`.
pub fn with_playout(e: Element, p: &RoutePlayout) -> Element {
    let mode = match p.mode {
        DelayMode::Set(ms) => ms.to_string(),
        other => other.name().to_owned(),
    };
    e.with_attr(
        "playout",
        &format!(
            "{mode},{:.2},{:.2},{},{},{:.2},{},{},{}",
            p.delay_ms,
            p.needs_ms,
            p.missing_samples,
            p.concealed,
            p.concealed_ms,
            p.faded_out,
            p.rises,
            p.card_errors
        ),
    )
}

/// A route's playout from its attribute ([`with_playout`]); `None` when not said, not 9
/// figures, or one of them not what it should be (a time: from 0 to under 10¹² ms, so what
/// is said again stays short).
pub fn playout_from(e: &Element) -> Option<RoutePlayout> {
    let v: Vec<&str> = e.attr("playout")?.split(',').map(str::trim).collect();
    if v.len() != 9 {
        return None;
    }
    let n = |i: usize| v[i].parse::<u64>().ok();
    let f = |i: usize| v[i].parse::<f64>().ok().filter(|x| (0.0..1e12).contains(x));
    Some(RoutePlayout {
        mode: match v[0] {
            "auto" => DelayMode::Auto,
            "lowest" => DelayMode::Lowest,
            ms => DelayMode::Set(ms.parse().ok()?),
        },
        delay_ms: f(1)?,
        needs_ms: f(2)?,
        missing_samples: n(3)?,
        concealed: n(4)?,
        concealed_ms: f(5)?,
        faded_out: n(6)?,
        rises: n(7)?,
        card_errors: n(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::super::route_json;
    use super::*;

    fn route() -> Element {
        Element::new("route")
            .with_attr("ch", "0")
            .with_attr("tx", "A (B)")
    }

    /// A route's playout goes to the Node as one attribute and comes back the same in each
    /// mode, and its JSON says whether a delay set by hand is too short.
    #[test]
    fn a_routes_playout_goes_as_an_attribute_and_reads_back() {
        let playout = RoutePlayout {
            mode: DelayMode::Set(8),
            delay_ms: 8.0,
            needs_ms: 9.25,
            missing_samples: 960,
            concealed: 4,
            concealed_ms: 20.0,
            faded_out: 1,
            rises: 2,
            card_errors: 3,
        };
        let j = route_json(&with_playout(route(), &playout));
        assert_eq!(j["playout"], playout.json());
        assert_eq!(j["playout"]["mode"], "set");
        assert_eq!(j["playout"]["set_ms"], 8);
        assert_eq!(j["playout"]["too_short"], true);
        for mode in [DelayMode::Auto, DelayMode::Lowest, DelayMode::Set(10)] {
            let p = RoutePlayout { mode, ..playout };
            assert_eq!(playout_from(&with_playout(route(), &p)), Some(p));
            assert_eq!(RoutePlayout::from_json(&p.json()), Some(p));
            assert!(!p.too_short(), "{mode:?}");
        }
    }

    /// A route without a playout, or with a bad one, has none.
    #[test]
    fn a_bad_playout_is_none() {
        assert!(route_json(&route())["playout"].is_null());
        assert_eq!(RoutePlayout::from_json(&serde_json::Value::Null), None);
        let mut no_figure = RoutePlayout::default().json();
        no_figure["mode"] = "set".into();
        assert_eq!(RoutePlayout::from_json(&no_figure), None);
        for bad in [
            "",
            "auto,1,2,3",
            "fast,1,2,3,4,5,6,7,8",
            "auto,NaN,2,3,4,5,6,7,8",
            "auto,1,-2,3,4,5,6,7,8",
            "auto,1,2,3.5,4,5,6,7,8",
            "-3,1,2,3,4,5,6,7,8",
        ] {
            assert_eq!(
                playout_from(&route().with_attr("playout", bad)),
                None,
                "{bad}"
            );
        }
    }
}
