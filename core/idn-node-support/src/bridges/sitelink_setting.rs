//! The site link's settings (R.18).

use super::*;

impl SiteLinkMode {
    /// As `mode` is written: `remote`; `None` for [`SiteLinkMode::Off`], the default (not
    /// written).
    pub fn name(self) -> Option<&'static str> {
        match self {
            SiteLinkMode::Off => None,
            SiteLinkMode::Remote => Some("remote"),
        }
    }
}

impl SiteLinkSetting {
    /// The limit as `limit` is written (Mbit/s); `None`: unset (not written).
    pub fn limit_text(&self) -> Option<String> {
        self.limit.map(|l| l.to_string())
    }

    /// `<sitelink mode=… limit=… groups=… sound=… direct=…/>`, with the set ones
    /// only.
    pub fn to_element(&self) -> Element {
        let mut e = Element::new("sitelink");
        if let Some(m) = self.mode.name() {
            e = e.with_attr("mode", m);
        }
        if let Some(l) = self.limit_text() {
            e = e.with_attr("limit", &l);
        }
        if let Some(g) = &self.groups {
            e = e.with_attr("groups", g);
        }
        if let Some(v) = &self.sound {
            e = e.with_attr("sound", v);
        }
        if let Some(v) = &self.direct {
            e = e.with_attr("direct", v);
        }
        e
    }

    /// The setting of a `<sitelink>` element (bad values are left unset).
    pub fn from_element(e: &Element) -> SiteLinkSetting {
        let mut b = SiteLinkSetting::default();
        for k in SITELINK_KEYS {
            if let Some(v) = e.attr(k) {
                let _ = b.set(k, v);
            }
        }
        b
    }

    /// Changes one by its name (`mode`: off or remote; `limit`, `groups`, `sound`,
    /// `direct`) from
    /// text; empty text: the default.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let v = value.trim();
        match key {
            "mode" => {
                self.mode = match v {
                    "" | "off" => SiteLinkMode::Off,
                    "remote" => SiteLinkMode::Remote,
                    _ => return Err(format!("sitelink.mode {v:?}: off or remote")),
                }
            }
            "limit" => {
                self.limit = if v.is_empty() {
                    None
                } else {
                    Some(
                        v.parse::<u32>()
                            .ok()
                            .filter(|l| (1..=10_000).contains(l))
                            .ok_or(format!("sitelink.limit {v:?}: Mbit/s, 1-10000"))?,
                    )
                }
            }
            "groups" => {
                // (Nor one that reads as an option after `--groups`; bug run 2026-12.)
                if v.contains(['"', '\0']) || option_like(v) {
                    return Err("sitelink.groups: names separated by commas".into());
                }
                self.groups = Some(v.to_owned()).filter(|v| !v.is_empty());
            }
            "sound" => {
                self.sound = match v {
                    "" | "auto" => None,
                    "pcm" | "opus" => Some(v.to_owned()),
                    _ => return Err(format!("sitelink.sound {v:?}: auto, pcm or opus")),
                }
            }
            "direct" => {
                self.direct = match v {
                    "" => None,
                    "off" => Some(v.to_owned()),
                    _ => Some(
                        v.parse::<u32>()
                            .ok()
                            .filter(|m| (1..=100_000).contains(m))
                            .map(|m| m.to_string())
                            .ok_or(format!("sitelink.direct {v:?}: Mbit/s, or off"))?,
                    ),
                }
            }
            _ => return Err(format!("no site link setting {key:?}")),
        }
        Ok(())
    }

    /// The `idn link …` command, if the link is on (it reaches the Node's relay by the
    /// Node's `IDN_SITE_LINK_RELAY`).
    pub fn command(&self) -> Option<Vec<String>> {
        let mut c: Vec<String> = match self.mode {
            SiteLinkMode::Remote => vec!["link".into(), "connect".into()],
            SiteLinkMode::Off => return None,
        };
        if let Some(l) = self.limit {
            c.extend(["--limit".into(), l.to_string()]);
        }
        if let Some(g) = &self.groups {
            c.extend(["--groups".into(), g.clone()]);
        }
        if let Some(v) = &self.sound {
            c.extend(["--sound".into(), v.clone()]);
        }
        if let Some(v) = &self.direct {
            c.extend(["--direct".into(), v.clone()]);
        }
        Some(c)
    }
}
