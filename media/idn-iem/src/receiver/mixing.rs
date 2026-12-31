//! The mix (idn-iem.md §I.8.3): the flow's channels, the musician's levels, pans, mutes,
//! solos and master, and the arithmetic that makes stereo of them, as the desk's own
//! (an equal-power pan, −3 dB each side at the centre; a linked pair's sides hard left
//! and right with `pan` their balance).

use crate::levels::{gain, level, pan_law};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A linked pair's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    L,
    R,
}

/// A channel of the flow (`GET /api/v1/iem`'s `channels`).
#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    /// The desk channel's number (from 1): what mixes and packets name it by.
    pub id: u16,
    pub name: String,
    /// `#rrggbb` or empty.
    pub color: String,
    /// A linked pair's other side, and this one's side.
    pub pair: Option<u16>,
    pub side: Option<Side>,
    /// The desk's talkback microphone (idn-iem.md §I.8.3): while the mix's [`Mix::talkback`]
    /// is on, played at its level over the musician's own mix.
    pub talkback: bool,
}

impl Channel {
    pub fn from_json(v: &Value) -> Option<Channel> {
        Some(Channel {
            id: u16::try_from(v["id"].as_u64()?).ok()?,
            name: v["name"].as_str().unwrap_or_default().to_owned(),
            color: v["color"].as_str().unwrap_or_default().to_owned(),
            pair: v["pair"].as_u64().and_then(|p| u16::try_from(p).ok()),
            side: match v["side"].as_str() {
                Some("L") => Some(Side::L),
                Some("R") => Some(Side::R),
                _ => None,
            },
            talkback: v["talkback"].as_bool().unwrap_or(false),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "name": self.name, "color": self.color, "pair": self.pair,
               "side": self.side.map(|s| if s == Side::L { "L" } else { "R" }),
               "talkback": self.talkback})
    }

    /// The channel whose mix entry it uses: a pair's left side.
    pub fn lead(&self) -> u16 {
        match (self.side, self.pair) {
            (Some(Side::R), Some(p)) => p,
            _ => self.id,
        }
    }
}

/// The flow's channels from a JSON list.
pub(crate) fn channels_of(v: &Value) -> Vec<Channel> {
    v.as_array()
        .map(|l| l.iter().filter_map(Channel::from_json).collect())
        .unwrap_or_default()
}

/// One channel in a mix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelMix {
    /// dB, −144 (off) to +10.
    pub level_db: f32,
    /// −1 (left) … +1 (right); a linked pair's balance.
    pub pan: f32,
    pub mute: bool,
    /// While any channel of the mix is soloed, only the soloed are heard.
    pub solo: bool,
}

impl Default for ChannelMix {
    fn default() -> Self {
        ChannelMix {
            level_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
        }
    }
}

/// The desk's talkback as a mix's phones play it while it reaches them (idn-mixer.md
/// §M.28): the talkback channel at `level_db` over the mix, the rest of it `dim_db` down.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Talkback {
    pub level_db: f32,
    pub dim_db: f32,
}

/// A musician's mix, as saved on the desk (idn-mixer.md §M.26).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mix {
    pub id: String,
    pub name: String,
    pub master_db: f32,
    /// By channel id: the channels in the mix (a pair by its left side's id); a channel
    /// not listed is not heard.
    pub channels: BTreeMap<u16, ChannelMix>,
    /// The desk's talkback while it reaches this mix (none: not, or a desk that doesn't
    /// say).
    pub talkback: Option<Talkback>,
}

impl Mix {
    /// A mix as the desk sends it, its levels held to the desk's own range (a faulty desk's
    /// 100 dB was played: a full-scale square wave in the ear).
    pub fn from_json(v: &Value) -> Option<Mix> {
        let mut channels = BTreeMap::new();
        for (k, e) in v["channels"].as_object()? {
            let Ok(id) = k.parse::<u16>() else { continue };
            let d = ChannelMix::default();
            channels.insert(
                id,
                ChannelMix {
                    level_db: e["level_db"]
                        .as_f64()
                        .map_or(d.level_db, |x| level(x as f32)),
                    pan: e["pan"].as_f64().map_or(d.pan, |x| x as f32),
                    mute: e["mute"].as_bool().unwrap_or(false),
                    solo: e["solo"].as_bool().unwrap_or(false),
                },
            );
        }
        let t = &v["talkback"];
        let talkback = (t["on"] == true).then(|| Talkback {
            level_db: level(t["level_db"].as_f64().unwrap_or(0.0) as f32),
            dim_db: level(t["dim_db"].as_f64().unwrap_or(0.0) as f32),
        });
        Some(Mix {
            id: v["id"].as_str()?.to_owned(),
            name: v["name"].as_str().unwrap_or_default().to_owned(),
            master_db: level(v["master_db"].as_f64().unwrap_or(0.0) as f32),
            channels,
            talkback,
        })
    }

    pub fn to_json(&self) -> Value {
        let ch: serde_json::Map<String, Value> = self
            .channels
            .iter()
            .map(|(id, e)| {
                (
                    id.to_string(),
                    json!({"level_db": e.level_db, "pan": e.pan, "mute": e.mute, "solo": e.solo}),
                )
            })
            .collect();
        let talkback = match self.talkback {
            Some(t) => json!({"on": true, "level_db": t.level_db, "dim_db": t.dim_db}),
            None => json!({"on": false}),
        };
        json!({"id": self.id, "name": self.name, "master_db": self.master_db, "channels": ch,
               "talkback": talkback})
    }
}

/// The mix as gains: each channel to decode, its left and right gain.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Compiled {
    pub chans: Vec<(u16, f32, f32)>,
}

/// `mix` over `channels` (in the flow's order). Every channel in the mix is decoded, a
/// muted one too (unmuted, it comes back without a click). While talkback reaches the
/// mix, the talkback channel is decoded and played at talkback's level in the middle,
/// whatever the mix says of it (its level, mute, solos, master), and the rest of the mix
/// is dimmed.
pub(crate) fn compile(mix: Option<&Mix>, channels: &[Channel]) -> Compiled {
    let Some(mix) = mix else {
        return Compiled::default();
    };
    let any_solo = mix.channels.values().any(|e| e.solo);
    let master = gain(mix.master_db);
    let dim = mix.talkback.map_or(1.0, |t| gain(t.dim_db.min(0.0)));
    let chans = channels
        .iter()
        .filter_map(|c| {
            if c.talkback
                && let Some(t) = mix.talkback
            {
                let g = gain(t.level_db);
                let (l, r) = pan_law(0.0);
                return Some((c.id, g * l, g * r));
            }
            let e = mix.channels.get(&c.lead())?;
            let mut g = gain(e.level_db) * master * dim;
            if e.mute || (any_solo && !e.solo) {
                g = 0.0;
            }
            let p = if e.pan.is_finite() {
                e.pan.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let (l, r) = match (c.side, c.pair) {
                (Some(Side::L), Some(_)) => ((1.0 - p).min(1.0), 0.0),
                (Some(Side::R), Some(_)) => (0.0, (1.0 + p).min(1.0)),
                _ => pan_law(p),
            };
            Some((c.id, g * l, g * r))
        })
        .collect();
    Compiled { chans }
}

/// The output meter's ballistics, as the desk's meters for the phones.
pub(super) const OUTPUT_METER_S: f32 = crate::levels::METER_TIME_S;

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(id: u16, pair: Option<u16>, side: Option<Side>) -> Channel {
        Channel {
            id,
            name: format!("Ch {id}"),
            color: String::new(),
            pair,
            side,
            talkback: false,
        }
    }

    #[test]
    fn talkback_is_played_over_the_mix_and_dims_the_rest() {
        let mut tb = ch(9, None, None);
        tb.talkback = true;
        let chans = [ch(1, None, None), tb];
        let mut m = Mix {
            id: "bass".into(),
            master_db: -144.0,
            ..Default::default()
        };
        m.channels.insert(1, ChannelMix::default());
        // The musician has the talkback channel muted and soloed something else.
        m.channels.insert(
            9,
            ChannelMix {
                mute: true,
                ..Default::default()
            },
        );
        m.channels.get_mut(&1).unwrap().solo = true;
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
        // Talkback off: as the mix says (master off: nothing).
        let c = compile(Some(&m), &chans);
        assert!(c.chans.iter().all(|x| x.1 == 0.0 && x.2 == 0.0), "{c:?}");
        // On: the talkback channel at its level in the middle, whatever the mix says.
        m.talkback = Some(Talkback {
            level_db: -6.0,
            dim_db: -10.0,
        });
        let c = compile(Some(&m), &chans);
        let (l, r) = pan_law(0.0);
        let tbg = c.chans.iter().find(|x| x.0 == 9).unwrap();
        assert!(
            near(tbg.1, gain(-6.0) * l) && near(tbg.2, gain(-6.0) * r),
            "{c:?}"
        );
        // The rest dimmed: from 0 dB master, channel 1 is −10 dB.
        m.master_db = 0.0;
        let c = compile(Some(&m), &chans);
        let one = c.chans.iter().find(|x| x.0 == 1).unwrap();
        assert!(near(one.1, gain(-10.0) * l), "{c:?}");
        // Not in the mix at all: the talkback channel is still played.
        m.channels.remove(&9);
        assert!(
            compile(Some(&m), &chans)
                .chans
                .iter()
                .any(|x| x.0 == 9 && x.1 > 0.0)
        );
        // A desk that says nothing of talkback: the mix as before.
        let v = json!({"id": "bass", "channels": {"1": {}}});
        assert_eq!(Mix::from_json(&v).unwrap().talkback, None);
        let v = json!({"id": "bass", "channels": {}, "talkback": {"on": true, "level_db": -3.0, "dim_db": -12.0}});
        let t = Mix::from_json(&v).unwrap();
        assert_eq!(
            t.talkback,
            Some(Talkback {
                level_db: -3.0,
                dim_db: -12.0
            })
        );
        assert_eq!(Mix::from_json(&t.to_json()).unwrap(), t);
        assert!(!Channel::from_json(&json!({"id": 2})).unwrap().talkback);
    }

    /// Levels no desk keeps, from one gone wrong: +10 dB at the most, and what is past any
    /// number is off; every gain is a number.
    #[test]
    fn a_desks_wild_levels_are_held() {
        let chans = [ch(1, None, None)];
        let (centre, _) = pan_law(0.0);
        let most = gain(10.0) * centre * 1.0001;
        for (db, want) in [
            (100.0, 10.0),
            (1000.0, 10.0),
            (1e300, -144.0),
            (-1e300, -144.0),
        ] {
            let m = Mix::from_json(&json!({"id": "a", "master_db": 0.0,
                "channels": {"1": {"level_db": db}},
                "talkback": {"on": true, "level_db": db, "dim_db": db}}))
            .unwrap();
            assert_eq!(m.channels[&1].level_db, want, "{db}");
            let t = m.talkback.unwrap();
            assert_eq!((t.level_db, t.dim_db), (want, want), "{db}");
            for (_, l, r) in compile(Some(&m), &chans).chans {
                assert!(l <= most && r <= most, "{db}: {l} {r}");
            }
            let m = Mix::from_json(&json!({"id": "a", "master_db": db, "channels": {}}));
            assert_eq!(m.unwrap().master_db, want, "{db}");
        }
    }

    #[test]
    fn gains_as_the_desk_makes_them() {
        let chans = [
            ch(1, None, None),
            ch(2, None, None),
            ch(3, Some(4), Some(Side::L)),
            ch(4, Some(3), Some(Side::R)),
            ch(5, None, None),
        ];
        let mut m = Mix {
            id: "a".into(),
            master_db: -6.0,
            ..Default::default()
        };
        m.channels.insert(
            1,
            ChannelMix {
                pan: -1.0,
                ..Default::default()
            },
        );
        m.channels.insert(
            2,
            ChannelMix {
                level_db: -144.0,
                ..Default::default()
            },
        );
        m.channels.insert(
            3,
            ChannelMix {
                pan: 0.5,
                ..Default::default()
            },
        );
        let c = compile(Some(&m), &chans);
        let half = gain(-6.0);
        let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert_eq!(c.chans.len(), 4, "channel 5 isn't in the mix: {c:?}");
        assert!(near(c.chans[0].1, half) && near(c.chans[0].2, 0.0));
        assert!(near(c.chans[1].1, 0.0), "−144 is off");
        // The pair: balance 0.5 takes half of the left side, the right side stays whole.
        assert!(near(c.chans[2].1, half * 0.5) && near(c.chans[2].2, 0.0));
        assert!(near(c.chans[3].1, 0.0) && near(c.chans[3].2, half));
        // A centre pan is −3 dB each side.
        let (l, r) = pan_law(0.0);
        assert!(near(l, std::f32::consts::FRAC_1_SQRT_2) && near(r, l));
        // Solo: only the soloed; a muted soloed one stays muted.
        m.channels.get_mut(&1).unwrap().solo = true;
        let c = compile(Some(&m), &chans);
        assert!(c.chans[0].1 > 0.0);
        assert!(c.chans[2..].iter().all(|x| x.1 == 0.0 && x.2 == 0.0));
        m.channels.get_mut(&1).unwrap().mute = true;
        assert_eq!(compile(Some(&m), &chans).chans[0].1, 0.0);
        assert!(compile(None, &chans).chans.is_empty());
    }

    #[test]
    fn mixes_go_to_and_from_json() {
        let v = json!({"id": "drums", "name": "Drums", "master_db": -2.0,
            "channels": {"2": {"level_db": -6.0, "pan": 0.25, "mute": true, "solo": false}}});
        let m = Mix::from_json(&v).unwrap();
        assert_eq!(m.channels[&2].level_db, -6.0);
        assert!(m.channels[&2].mute);
        assert_eq!(Mix::from_json(&m.to_json()).unwrap(), m);
        let c = Channel::from_json(
            &json!({"id": 3, "name": "Keys L", "color": "", "pair": 4, "side": "L"}),
        )
        .unwrap();
        assert_eq!((c.lead(), c.side), (3, Some(Side::L)));
        assert_eq!(Channel::from_json(&c.to_json()).unwrap(), c);
    }
}
