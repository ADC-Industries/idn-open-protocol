//! The mix (idn-iem.md §I.8.3): the flow's channels, the musician's levels, pans, mutes,
//! solos and master, and the arithmetic that makes stereo of them, as the desk's own
//! (an equal-power pan, −3 dB each side at the centre; a linked pair's sides hard left
//! and right with `pan` their balance).

use super::jitter::{Frame, Pop};
use crate::codec::Decoder;
use crate::levels::{gain, level, pan_law};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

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

/// A new mix on its way to the audio thread with its channels' decoders, so that thread
/// neither makes nor frees any (a change of the mix's channels made Opus
/// decoders, and freed them and the mix played, in the audio callback). Offered by the
/// thread that compiles the mix, taken by [`Engine::take`].
/// A compiled mix with its channels' decoders, as handed between the threads.
type MixAndDecoders = (Arc<Compiled>, Vec<(u16, Decoder)>);

#[derive(Default)]
pub(crate) struct Handover {
    /// The newest mix not taken yet, and its decoders: new ones for the channels the
    /// engine has none for, with room for the engine's own it moves in.
    next: Option<MixAndDecoders>,
    /// The channels the engine has decoders for once it takes `next`.
    promised: Vec<u16>,
    /// The channels it has decoders for now (as of the last `next` it took).
    held: Vec<u16>,
    /// What the engine let go when it took a mix (the mix it played, the decoders of
    /// channels gone): freed at the next offer, off the audio thread.
    spent: Option<MixAndDecoders>,
}

impl Handover {
    /// `c` for the engine to take: a decoder made here for each of its channels the
    /// engine has none for.
    pub fn offer(&mut self, c: Arc<Compiled>) {
        // What the engine let go: freed here.
        drop(self.spent.take());
        // A mix not taken: its new decoders, never used, serve this one.
        let mut unused: Vec<Decoder> = match self.next.take() {
            Some((_, d)) => d.into_iter().map(|(_, d)| d).collect(),
            None => {
                self.held = std::mem::take(&mut self.promised);
                Vec::new()
            }
        };
        let mut decoders = Vec::with_capacity(c.chans.len());
        let mut promised = Vec::with_capacity(c.chans.len());
        for &(id, _, _) in &c.chans {
            if self.held.contains(&id) {
                promised.push(id);
                continue;
            }
            let d = match unused.pop() {
                Some(d) => d,
                None => match Decoder::new() {
                    Ok(d) => d,
                    // (Tried again at the next offer.)
                    Err(_) => continue,
                },
            };
            decoders.push((id, d));
            promised.push(id);
        }
        self.promised = promised;
        self.next = Some((c, decoders));
    }
}

/// The render side: each channel's decoder, the gains as last played (each frame glides
/// from them to the mix's: no zipper noise), the frame being played out.
pub(crate) struct Engine {
    /// By channel: those of the mix played, made and freed off the audio thread
    /// ([`Handover`]).
    decoders: Vec<(u16, Decoder)>,
    now: HashMap<u16, (f32, f32)>,
    pub compiled: Arc<Compiled>,
    pub version: u64,
    /// The last frame was silence (not started, or the flow stopped): nothing to conceal.
    pub silent: bool,
    /// The frame being played (stereo, interleaved) and how far.
    out: Vec<f32>,
    pos: usize,
    spare: Vec<f32>,
    /// Frames played, given back to the jitter buffer with its next pull (two at most: a
    /// splice's), so none is freed on the audio thread.
    pub played: Vec<Frame>,
    /// The last frame played: its desk time, flags and when.
    pub last: Option<(u64, u8, std::time::Instant)>,
    /// Samples of the last frame (for concealing at the same length).
    samples: usize,
    /// The mix as played, left and right: its peak (held, falling) and mean square
    /// (averaged), linear ([`super::Meters::output`]).
    pub level: [(f32, f32); 2],
}

/// The output meter's ballistics, as the desk's meters for the phones.
pub(super) const OUTPUT_METER_S: f32 = crate::levels::METER_TIME_S;

/// Room for frames played: those of one pull, and of one whose buffer had no room.
const PLAYED_ROOM: usize = 4;

impl Engine {
    /// A frame played, kept until the next pull (with no room for it: freed here).
    fn done(&mut self, f: Frame) {
        if self.played.len() < PLAYED_ROOM {
            self.played.push(f);
        }
    }

    pub fn new() -> Engine {
        Engine {
            decoders: Vec::new(),
            now: HashMap::new(),
            compiled: Arc::default(),
            version: u64::MAX,
            silent: true,
            out: Vec::new(),
            pos: 0,
            spare: Vec::new(),
            played: Vec::with_capacity(PLAYED_ROOM),
            last: None,
            samples: crate::FRAME_SAMPLES,
            level: [(0.0, 0.0); 2],
        }
    }

    /// The mix offered in `h`, if one is: its decoders taken, the engine's own for the
    /// channels it keeps moved in (there is room), the rest and the mix played left in `h`
    /// to be freed. Nothing made or freed here (the audio thread).
    pub fn take(&mut self, h: &mut Handover) {
        let Some((c, mut next)) = h.next.take() else {
            return;
        };
        let mut i = 0;
        while i < self.decoders.len() {
            let id = self.decoders[i].0;
            if next.len() < next.capacity()
                && c.chans.iter().any(|x| x.0 == id)
                && !next.iter().any(|d| d.0 == id)
            {
                next.push(self.decoders.swap_remove(i));
            } else {
                i += 1;
            }
        }
        let gone = std::mem::replace(&mut self.decoders, next);
        let played = std::mem::replace(&mut self.compiled, c);
        h.spent = Some((played, gone));
    }

    /// Fills `out` (stereo, interleaved, 48 kHz), taking frames from `next` as needed.
    pub fn render(&mut self, out: &mut [f32], mut next: impl FnMut(&mut Engine) -> Pop) {
        let mut i = 0;
        while i < out.len() {
            if self.pos >= self.out.len() {
                let pop = next(self);
                self.play(pop);
                self.pos = 0;
            }
            let n = (out.len() - i).min(self.out.len() - self.pos);
            out[i..i + n].copy_from_slice(&self.out[self.pos..self.pos + n]);
            self.pos += n;
            i += n;
        }
    }

    /// The next frame into `self.out`.
    fn play(&mut self, pop: Pop) {
        // Gains only for the channels in the mix (the decoders come with it: `take`).
        // (Looked up in place: nothing allocated on the audio thread.)
        let chans = &self.compiled.chans;
        if self.now.len() > chans.len() {
            self.now.retain(|id, _| chans.iter().any(|c| c.0 == *id));
        }
        self.silent = matches!(pop, Pop::Silence);
        match pop {
            Pop::Silence => {
                self.out.clear();
                self.out.resize(self.samples * 2, 0.0);
                // (Gains start from nothing again: the next sound fades in.)
                self.now.clear();
            }
            Pop::Play(f) => {
                self.samples = f.samples;
                self.last = Some((f.time, f.flags, std::time::Instant::now()));
                let mut out = std::mem::take(&mut self.out);
                self.mix(Some(&f), &mut out, true);
                self.out = out;
                self.done(f);
            }
            Pop::Lost | Pop::Stall => {
                let mut out = std::mem::take(&mut self.out);
                self.mix(None, &mut out, true);
                self.out = out;
            }
            Pop::Splice(a, b) => {
                self.samples = b.samples;
                self.last = Some((b.time, b.flags, std::time::Instant::now()));
                let (mut out, mut spare) = (
                    std::mem::take(&mut self.out),
                    std::mem::take(&mut self.spare),
                );
                self.mix(Some(&a), &mut out, false);
                self.mix(Some(&b), &mut spare, true);
                let n = out.len().min(spare.len());
                let frames = (n / 2).max(1);
                for k in 0..n {
                    let w = (k / 2) as f32 / frames as f32;
                    out[k] = out[k] * (1.0 - w) + spare[k] * w;
                }
                out.truncate(n);
                self.out = out;
                self.spare = spare;
                self.done(a);
                self.done(b);
            }
        }
        self.measure();
    }

    /// The frame just made into the output meter.
    fn measure(&mut self) {
        let frames = self.out.len() / 2;
        if frames == 0 {
            return;
        }
        let fall = crate::levels::meter_fall(frames as f32 / crate::RATE as f32, OUTPUT_METER_S);
        for (side, (peak, ms)) in self.level.iter_mut().enumerate() {
            let samples = self.out.iter().skip(side).step_by(2).copied();
            crate::levels::measure(peak, ms, samples, fall);
        }
    }

    /// One frame of every channel in the mix (its entry decoded, or concealed when it
    /// isn't there), mixed into `out`; the gains glide over the frame to the mix's
    /// (and are kept as reached when `keep`).
    fn mix(&mut self, f: Option<&Frame>, out: &mut Vec<f32>, keep: bool) {
        let samples = f.map_or(self.samples, |f| f.samples);
        out.clear();
        out.resize(samples * 2, 0.0);
        let compiled = self.compiled.clone();
        for &(id, tl, tr) in &compiled.chans {
            // (None when it couldn't be made: made again with the next mix.)
            let Some((_, dec)) = self.decoders.iter_mut().find(|d| d.0 == id) else {
                continue;
            };
            let data = f.and_then(|f| f.entries.iter().find(|e| e.0 == id).map(|e| &e.1[..]));
            // (A malformed entry made its error's text here, on the audio thread.)
            let Some(pcm) = dec.decode_quiet(data, samples) else {
                continue;
            };
            let n = pcm.len().min(samples);
            if n == 0 {
                continue;
            }
            let (l0, r0) = self.now.get(&id).copied().unwrap_or((0.0, 0.0));
            let (dl, dr) = ((tl - l0) / n as f32, (tr - r0) / n as f32);
            for (k, &x) in pcm[..n].iter().enumerate() {
                let x = if x.is_finite() { x } else { 0.0 };
                let s = (k + 1) as f32;
                out[2 * k] += x * (l0 + dl * s);
                out[2 * k + 1] += x * (r0 + dr * s);
            }
            if keep {
                self.now.insert(id, (tl, tr));
            }
        }
        // Held under full scale softly, as a Voice handset's speaker mix (hard
        // clipped, a loud mix distorted harshly, straight into the ear).
        idn_voice_audio::soft_clip(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mix over full scale is bent softly under it, not cut flat; one
    /// under the knee passes unchanged.
    #[test]
    fn a_loud_mix_is_held_under_full_scale_softly() {
        let mut out = vec![0.5f32, -0.5, 1.5, -1.5, 0.95, -0.95];
        idn_voice_audio::soft_clip(&mut out);
        assert_eq!(&out[..2], &[0.5, -0.5]);
        assert!(out[2..].iter().all(|v| v.abs() < 1.0), "{out:?}");
        assert!(out[2] > out[4] && out[4] > 0.9, "the order kept: {out:?}");
    }

    /// A NaN or infinity in what plays, or a wild sample, leaves the output meter finite.
    #[test]
    fn the_output_meter_stays_finite() {
        let mut e = Engine::new();
        e.out = vec![
            f32::NAN,
            f32::INFINITY,
            0.5,
            f32::MAX,
            f32::NEG_INFINITY,
            -f32::MAX,
        ];
        for _ in 0..1000 {
            e.measure();
        }
        for (peak, ms) in e.level {
            assert!(peak.is_finite() && ms.is_finite(), "{:?}", e.level);
        }
        assert!((e.level[0].0 - 0.5).abs() < 1e-6, "{:?}", e.level);
    }

    /// A mix's decoders are made when it is offered and those of channels gone are left
    /// to be freed there, not on the audio thread; a decoder the engine
    /// has is kept (its state goes on), and a mix it never took lends its new ones.
    #[test]
    fn decoders_are_made_and_freed_off_the_audio_thread() {
        let mix_of = |ids: &[u16]| {
            Arc::new(Compiled {
                chans: ids.iter().map(|&id| (id, 1.0, 1.0)).collect(),
            })
        };
        let ids = |d: &[(u16, Decoder)]| {
            let mut v: Vec<u16> = d.iter().map(|d| d.0).collect();
            v.sort_unstable();
            v
        };
        let mut h = Handover::default();
        let mut e = Engine::new();
        h.offer(mix_of(&[1, 2]));
        assert_eq!(ids(&h.next.as_ref().unwrap().1), [1, 2]);
        e.take(&mut h);
        assert_eq!(ids(&e.decoders), [1, 2]);
        assert!(h.next.is_none() && h.spent.is_some());
        // Channel 1 out, 3 in: one decoder made, for 3; channel 1's left in the hand-over.
        let first = e.compiled.clone();
        h.offer(mix_of(&[2, 3]));
        assert!(h.spent.is_none(), "freed at the offer");
        assert_eq!(ids(&h.next.as_ref().unwrap().1), [3]);
        e.take(&mut h);
        assert_eq!(ids(&e.decoders), [2, 3]);
        let (played, gone) = h.spent.as_ref().unwrap();
        assert!(
            Arc::ptr_eq(played, &first),
            "the mix played is freed off the thread"
        );
        assert_eq!(ids(gone), [1]);
        // Two offers before the engine takes one: the second's new decoders are for what
        // the engine lacks then (5, not 4).
        h.offer(mix_of(&[2, 3, 4]));
        h.offer(mix_of(&[2, 3, 5]));
        assert_eq!(ids(&h.next.as_ref().unwrap().1), [5]);
        e.take(&mut h);
        assert_eq!(ids(&e.decoders), [2, 3, 5]);
        // Nothing offered: nothing taken.
        e.take(&mut h);
        assert_eq!(ids(&e.decoders), [2, 3, 5]);
    }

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

    /// Channels that add up to more than full scale come out of the engine bent softly
    /// under it.
    #[test]
    fn channels_over_full_scale_are_played_under_it() {
        const FRAME: usize = crate::FRAME_SAMPLES;
        let tone: Vec<f32> = (0..FRAME * 40)
            .map(|i| 0.6 * (2.0 * std::f32::consts::PI * 400.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut enc = crate::codec::Encoder::new(FRAME, crate::BITRATE).unwrap();
        let mut h = Handover::default();
        let mut e = Engine::new();
        // (Both on the left whole, one of them on the right at half.)
        h.offer(Arc::new(Compiled {
            chans: vec![(1, 1.0, 0.5), (2, 1.0, 0.0)],
        }));
        e.take(&mut h);
        let mut peaks = [0f32; 2];
        for (k, pcm) in tone.chunks(FRAME).enumerate() {
            let packet = enc.encode(pcm).unwrap().to_vec();
            let mut f = Frame::default();
            f.samples = FRAME;
            f.entries = vec![(1, packet.clone()), (2, packet)];
            let mut f = Some(f);
            let mut out = vec![0f32; FRAME * 2];
            e.render(&mut out, |_| f.take().map_or(Pop::Silence, Pop::Play));
            // (Past the coding's start.)
            if k >= 10 {
                for (i, v) in out.iter().enumerate() {
                    peaks[i % 2] = peaks[i % 2].max(v.abs());
                }
            }
        }
        // 1.2 would be the sum on the left; 0.3 on the right is left as it is.
        assert!(peaks[0] > 0.95 && peaks[0] < 1.0, "{peaks:?}");
        assert!((peaks[1] - 0.3).abs() < 0.05, "{peaks:?}");
    }
}
