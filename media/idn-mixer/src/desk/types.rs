//! The desk's settings as kept and sent (§M.5): the channels, buses, groups and their
//! parts; a snapshot is a whole [`Settings`]. (The processing state is in the parent.)

use super::*;

/// One EQ band.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Band {
    pub on: bool,
    pub shape: Shape,
    pub freq: f32,
    /// dB, ±15.
    pub gain: f32,
    pub q: f32,
}

impl Band {
    pub(super) fn defaults() -> [Band; EQ_BANDS] {
        let b = |shape, freq| Band {
            on: true,
            shape,
            freq,
            gain: 0.0,
            q: 0.707,
        };
        [
            b(Shape::LowShelf, 100.0),
            b(Shape::Peak, 250.0),
            b(Shape::Peak, 500.0),
            b(Shape::Peak, 1000.0),
            b(Shape::Peak, 2500.0),
            b(Shape::Peak, 4000.0),
            b(Shape::Peak, 6000.0),
            b(Shape::HighShelf, 10_000.0),
        ]
    }
}

impl Default for Band {
    fn default() -> Self {
        Band {
            on: true,
            shape: Shape::Peak,
            freq: 1000.0,
            gain: 0.0,
            q: 0.707,
        }
    }
}

/// What a channel's gate does (§M.28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateMode {
    /// Below the threshold the sound goes down by `range`.
    #[default]
    Gate,
    /// Below the threshold the sound goes down `ratio` times as fast as the level, at
    /// most by `range`: gentler than a gate.
    Expander,
    /// Above the threshold (usually of another channel, its `key`) the sound goes down
    /// by `range`: music under a voice.
    Ducker,
}

/// A gate (off by default).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gate {
    pub on: bool,
    pub threshold: f32,
    /// How far it closes, dB.
    pub range: f32,
    pub attack: f32,
    pub release: f32,
    /// How long it stays open after the level falls under the threshold (a ducker: stays
    /// down after it rises over), ms (0–2000).
    pub hold: f32,
    pub mode: GateMode,
    /// The expander's ratio (1–10).
    pub ratio: f32,
    /// The channel (from 1) whose sound opens and closes it; 0: its own.
    pub key: usize,
    /// The key's filters, Hz (0: off): what the gate listens to, not what it lets
    /// through (a kick's gate deaf to the cymbals).
    pub key_hpf: f32,
    pub key_lpf: f32,
}

impl Default for Gate {
    fn default() -> Self {
        Gate {
            on: false,
            threshold: -50.0,
            range: 40.0,
            attack: 1.0,
            release: 150.0,
            hold: 0.0,
            mode: GateMode::Gate,
            ratio: 2.0,
            key: 0,
            key_hpf: 0.0,
            key_lpf: 0.0,
        }
    }
}

impl Gate {
    /// None of §M.28's options in use: the plain gate (cheaper per sample).
    pub fn plain(&self) -> bool {
        self.mode == GateMode::Gate
            && self.key == 0
            && self.hold <= 0.0
            && self.key_hpf <= 0.0
            && self.key_lpf <= 0.0
    }
}

impl Comp {
    /// None of §M.28's detector options in use: the plain compressor (`mix` is applied
    /// either way).
    pub fn plain(&self) -> bool {
        self.detect == Detect::Peak && !self.auto_release && self.key == 0 && self.key_hpf <= 0.0
    }
}

/// How a compressor hears the level (§M.28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detect {
    /// Each peak (fast, the usual).
    #[default]
    Peak,
    /// The average power over about 10 ms (smoother, as the ear hears loudness).
    Rms,
}

/// A compressor (off by default).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Comp {
    pub on: bool,
    pub threshold: f32,
    pub ratio: f32,
    pub attack: f32,
    pub release: f32,
    pub knee: f32,
    pub makeup: f32,
    /// How much of the compressed sound is heard, % (0–100; under 100: parallel
    /// compression, the dry sound under it).
    pub mix: f32,
    pub detect: Detect,
    /// The release follows the sound: quick after a short peak, slower while it keeps
    /// compressing (`release` the longest).
    pub auto_release: bool,
    /// The channel (from 1) whose sound drives it; 0: its own.
    pub key: usize,
    /// A high-pass on what it hears, Hz (0: off): the bass doesn't pump it.
    pub key_hpf: f32,
}

impl Default for Comp {
    fn default() -> Self {
        Comp {
            on: false,
            threshold: -20.0,
            ratio: 3.0,
            attack: 10.0,
            release: 150.0,
            knee: 6.0,
            makeup: 0.0,
            mix: 100.0,
            detect: Detect::Peak,
            auto_release: false,
            key: 0,
            key_hpf: 0.0,
        }
    }
}

/// The last stage of every desk output: nothing leaves above the ceiling, neither a sample
/// nor the sound between two samples. A bus's two sides are turned down together.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastStage {
    pub on: bool,
    /// The highest level that leaves, dBFS (−24 to 0).
    pub ceiling: f32,
    /// How far it looks ahead, ms (0 to 10): every desk output is later by that much, as
    /// its receivers are told, and the gain is down before a peak arrives. 0: no delay,
    /// and a peak over the ceiling is bent.
    pub look_ahead_ms: f32,
    /// How fast the gain comes back after a peak, ms (10 to 2000).
    pub release: f32,
}

impl Default for LastStage {
    fn default() -> Self {
        LastStage {
            on: true,
            ceiling: -1.0,
            look_ahead_ms: 1.0,
            release: 120.0,
        }
    }
}

impl LastStage {
    /// Each value held to its range.
    pub(super) fn held(self) -> LastStage {
        let of =
            |v: f32, lo: f32, hi: f32, or: f32| if v.is_finite() { v.clamp(lo, hi) } else { or };
        let d = LastStage::default();
        LastStage {
            on: self.on,
            ceiling: of(self.ceiling, -24.0, 0.0, d.ceiling),
            look_ahead_ms: of(self.look_ahead_ms, 0.0, 10.0, d.look_ahead_ms),
            release: of(self.release, 10.0, 2000.0, d.release),
        }
    }

    /// As the stage takes them.
    pub(super) fn settings(self) -> idn_sound::last::LastSettings {
        idn_sound::last::LastSettings {
            ceiling_db: self.ceiling,
            look_ahead_ns: (f64::from(self.look_ahead_ms) * 1e6).round() as i64,
            release_ms: self.release,
            bits: None,
        }
    }
}

/// A limiter (off by default): nothing much above the ceiling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limiter {
    pub on: bool,
    /// dBFS.
    pub ceiling: f32,
    /// ms.
    pub release: f32,
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter {
            on: false,
            ceiling: -1.0,
            release: 50.0,
        }
    }
}

/// A de-esser (off by default, §M.11): sibilance above `freq` turned down 4:1, at most
/// `range` dB; split-band (only the band above `freq`) or the whole signal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeEsser {
    pub on: bool,
    /// Hz.
    pub freq: f32,
    /// dBFS, of the band above `freq`.
    pub threshold: f32,
    /// dB, the most it turns down.
    pub range: f32,
    pub split: bool,
}

impl Default for DeEsser {
    fn default() -> Self {
        DeEsser {
            on: false,
            freq: 6000.0,
            threshold: -30.0,
            range: 10.0,
            split: true,
        }
    }
}

fn twelve() -> u8 {
    12
}

/// A channel's processing, as a preset holds it (§M.11): copied, pasted and saved by name;
/// not its name, input, fader, pan, sends or routing.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelPreset {
    pub polarity: bool,
    pub delay: f32,
    pub hpf: f32,
    pub lpf: f32,
    /// Their slopes (§M.28; a preset of before them: 12).
    #[serde(default = "twelve")]
    pub hpf_slope: u8,
    #[serde(default = "twelve")]
    pub lpf_slope: u8,
    pub gate: Gate,
    pub eq_on: bool,
    #[serde(deserialize_with = "eq_bands")]
    pub eq: [Band; EQ_BANDS],
    pub comp: Comp,
    pub deesser: DeEsser,
    pub limiter: Limiter,
    pub denoise: bool,
    /// (Presets of before §M.28: 100 and after.)
    #[serde(default = "hundred")]
    pub denoise_amount: f32,
    #[serde(default)]
    pub denoise_kind: DenoiseKind,
    pub denoise_print: NoisePrint,
    pub inserts: Vec<Insert>,
    #[serde(default)]
    pub insert_point: InsertPoint,
}

fn hundred() -> f32 {
    100.0
}

impl ChannelPreset {
    pub fn of(c: &Channel) -> ChannelPreset {
        ChannelPreset {
            polarity: c.polarity,
            delay: c.delay,
            hpf: c.hpf,
            lpf: c.lpf,
            hpf_slope: c.hpf_slope,
            lpf_slope: c.lpf_slope,
            gate: c.gate.clone(),
            eq_on: c.eq_on,
            eq: c.eq.clone(),
            comp: c.comp.clone(),
            deesser: c.deesser.clone(),
            limiter: c.limiter.clone(),
            denoise: c.denoise,
            denoise_amount: c.denoise_amount,
            denoise_kind: c.denoise_kind,
            denoise_print: c.denoise_print.clone(),
            inserts: c.inserts.clone(),
            insert_point: c.insert_point,
        }
    }

    pub fn apply(&self, c: &mut Channel) {
        let p = self.clone();
        (c.polarity, c.delay, c.hpf, c.lpf) = (p.polarity, p.delay, p.hpf, p.lpf);
        (c.hpf_slope, c.lpf_slope) = (p.hpf_slope, p.lpf_slope);
        (c.gate, c.eq_on, c.eq, c.comp) = (p.gate, p.eq_on, p.eq, p.comp);
        (c.deesser, c.limiter, c.denoise) = (p.deesser, p.limiter, p.denoise);
        (c.denoise_amount, c.denoise_kind) = (p.denoise_amount, p.denoise_kind);
        c.denoise_print = p.denoise_print;
        c.insert_point = p.insert_point;
        c.inserts = p.inserts;
    }
}

/// A channel's send to an aux bus (or a matrix's from a bus).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SendTo {
    pub on: bool,
    /// dB.
    pub level: f32,
    /// Before the channel fader (`true`) or after; `None`: as the bus says (its `pre`).
    pub pre: Option<bool>,
    /// Where it sits in a stereo aux, −1…+1; `None`: as the channel's pan.
    pub pan: Option<f32>,
    /// Where on the strip it is taken (§M.28); `None`: as `pre` says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap: Option<SendTap>,
}

/// Where on a channel's strip a send is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendTap {
    /// The input as it came, before its trim (and everything after).
    Input,
    /// After the filters and gate, before the EQ.
    PreEq,
    /// After the EQ, before the compressor.
    PostEq,
    /// After the processing, before the fader (`pre: true`).
    PreFader,
    /// After the fader (`pre: false`).
    PostFader,
}

impl Default for SendTo {
    fn default() -> Self {
        SendTo {
            on: false,
            level: 0.0,
            pre: None,
            pan: None,
            tap: None,
        }
    }
}

/// A mute group (§M.11): when on, its member channels are muted.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MuteGroup {
    pub name: String,
    pub on: bool,
    /// Its colour in panels (`#rrggbb`; empty: none).
    pub color: String,
}

/// Talkback (§M.11): while `on`, a channel's signal (after its processing, before its
/// fader and mute) goes to the chosen aux buses and the main bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Talkback {
    /// The talkback microphone's channel, from 1; 0: none.
    pub channel: usize,
    pub on: bool,
    /// dB.
    pub level: f32,
    pub aux: Vec<bool>,
    pub main: bool,
    /// The main bus turned down this much while talkback is on, dB (0: not; −40–0): the
    /// PA doesn't feed back the engineer's voice.
    pub dim_main: f32,
    /// The talkback microphone in the IEM flow (§M.28): the musicians' phones hear the
    /// engineer while talkback is on.
    pub to_iem: bool,
    /// The IEM mixes talkback reaches, by id; empty: every mix. A command may say `"all"`.
    #[serde(deserialize_with = "mixes_or_all")]
    pub iem_mixes: Vec<String>,
    /// Talkback's level on the phones it reaches, dB (−40 to +10): over the musician's own
    /// mix, whatever they set for the talkback channel.
    pub iem_db: f32,
    /// The rest of a reached phone's mix turned down this much while talkback is heard,
    /// dB (−40 to 0; 0: not).
    pub iem_dim_db: f32,
}

/// `iem_mixes` as given: a list of mix ids, or `"all"` (or null) for every mix.
pub(crate) fn mixes_or_all<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Given {
        List(Vec<String>),
        Word(String),
        None(()),
    }
    match Given::deserialize(d)? {
        Given::List(l) => Ok(l),
        Given::Word(w) if w == "all" => Ok(Vec::new()),
        Given::Word(w) => Err(serde::de::Error::custom(format!(
            "iem_mixes: a list of mix ids or \"all\", not {w:?}"
        ))),
        Given::None(()) => Ok(Vec::new()),
    }
}

impl Default for Talkback {
    fn default() -> Self {
        Talkback {
            channel: 0,
            on: false,
            level: 0.0,
            aux: vec![true; AUX],
            main: false,
            dim_main: 0.0,
            to_iem: false,
            iem_mixes: Vec::new(),
            iem_db: 0.0,
            iem_dim_db: -10.0,
        }
    }
}

/// A user-assignable button (§M.11): a label and what it does (`mute:N`, `mute_group:N`,
/// `dca_mute:N`, `snapshot:NAME`, `talkback`, `clear_solo`, `fx_mute`; empty: nothing).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Button {
    pub label: String,
    pub action: String,
}

/// A DCA group (§M.6): a fader and mute over its member channels, carrying no sound.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dca {
    pub name: String,
    /// dB, added to each member's fader.
    pub fader: f32,
    pub mute: bool,
    /// Its colour in panels (`#rrggbb`; empty: none).
    pub color: String,
}

impl Default for Dca {
    fn default() -> Self {
        Dca {
            name: String::new(),
            fader: 0.0,
            mute: false,
            color: String::new(),
        }
    }
}

/// Where a channel's inserts sit (§M.28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPoint {
    /// After the filters, gate, EQ, compressor, de-esser and limiter (as always).
    #[default]
    Post,
    /// Before them, after the trim, delay and noise suppression.
    Pre,
}

/// How noise is taken out of a channel or a bus (`denoise`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenoiseKind {
    /// A network that knows speech (`idn_dsp::denoise`): the most out, changing noise too;
    /// 20 ms late.
    #[default]
    Speech,
    /// Steady noise alone (`idn_dsp::low_delay`: fans, hum, hiss), about 5 ms late: it
    /// follows noise that changes within about a second, or goes by the room as learned
    /// ([`NoisePrint`]).
    LowDelay,
}

/// The room a strip's `low_delay` noise suppression has learned (`denoise_print`), or none.
/// Kept as text: [`Print::to_bytes`](idn_dsp::low_delay::Print::to_bytes) in hex (266
/// characters, 522 when learned at 96 kHz), empty for none. Text that isn't one is none. A
/// copy of the settings shares it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NoisePrint(pub Option<idn_dsp::low_delay::Print>);

impl Serialize for NoisePrint {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let text = self.0.as_ref().map(|p| idn_common::hex::hex(&p.to_bytes()));
        s.serialize_str(&text.unwrap_or_default())
    }
}

impl<'de> Deserialize<'de> for NoisePrint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let bytes = idn_common::hex::unhex(&String::deserialize(d)?);
        Ok(NoisePrint(
            bytes.and_then(|b| idn_dsp::low_delay::Print::from_bytes(&b)),
        ))
    }
}

/// A plugin in a strip's insert chain (§M.6).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Insert {
    /// The plugin, as the plugin list gives it (`clap:PATH#ID`, `vst3:PATH#CLASS`).
    pub key: String,
    pub name: String,
    /// Kept loaded (its reverb tail and settings kept), the sound passing round it.
    pub bypass: bool,
    /// Its saved state, base64: kept up to date about once a second while it changes.
    pub state: PluginState,
    /// Whether it may stop being run while its strip is silent ([`Settings::plugins_sleep`]):
    /// absent, once the tail it reports is over, and never when it reports none; true, also
    /// when it reports none; false, never.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep_when_silent: Option<bool>,
}

/// A plugin's saved state (base64), shared: a copy of the settings copies a pointer, not
/// the text, which can be hundreds of kB (every fader move copied every plugin's state).
/// Saved and sent as a plain string, exactly as before.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PluginState(std::sync::Arc<str>);

impl PluginState {
    /// The state as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Empties it (no state: the plugin starts as it comes).
    pub fn clear(&mut self) {
        *self = PluginState::default();
    }
}

impl Default for PluginState {
    fn default() -> Self {
        PluginState(std::sync::Arc::from(""))
    }
}

impl std::ops::Deref for PluginState {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<String> for PluginState {
    fn from(s: String) -> Self {
        PluginState(std::sync::Arc::from(s))
    }
}

impl From<&str> for PluginState {
    fn from(s: &str) -> Self {
        PluginState(std::sync::Arc::from(s))
    }
}

impl PartialEq<str> for PluginState {
    fn eq(&self, other: &str) -> bool {
        &*self.0 == other
    }
}

impl PartialEq<&str> for PluginState {
    fn eq(&self, other: &&str) -> bool {
        &*self.0 == *other
    }
}

/// As the text itself (a `String` showed so before).
impl std::fmt::Debug for PluginState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

/// A plain string, as the `String` it was.
impl Serialize for PluginState {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

/// From a plain string, as the `String` it was.
impl<'de> Deserialize<'de> for PluginState {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(PluginState::from)
    }
}

/// What a linked pair's second channel keeps for itself (its name and its inputs); a
/// patch's other keys go to the pair's first, whose settings it is given.
pub const PAIR_OWN: [&str; 5] = ["name", "source", "input_b", "use_b", "failover"];

/// An input channel's settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Channel {
    pub name: String,
    /// The strip's colour in panels (`#rrggbb`; empty: none).
    pub color: String,
    /// The desk input it takes (the input patch, from 1; 0: none); `None`: its own number.
    pub source: Option<usize>,
    /// A second (backup) input (from 1; 0: none): taken while `use_b`, or with `failover`
    /// while nothing arrives on the first and something does on it.
    pub input_b: usize,
    pub use_b: bool,
    pub failover: bool,
    /// On the desk (§M.11): `Some(true)`, on it (processed while its input is routed);
    /// `Some(false)`, parked (hidden): nothing of it in any mix; `None`, as routing says,
    /// with automatic parking ([`Settings::auto_park`]) on. With it off (the default) the
    /// desk sets `None` to on or parked once, by whether the input is routed then.
    pub shown: Option<bool>,
    /// dB, −20…+40.
    pub trim: f32,
    pub polarity: bool,
    /// Input delay, ms (0–250).
    pub delay: f32,
    /// High-pass frequency, Hz; 0 is off.
    pub hpf: f32,
    /// Low-pass frequency, Hz; 0 is off.
    pub lpf: f32,
    /// The high-pass and low-pass frequencies last used (kept while the filter is off):
    /// a patch's `hpf_on: true` / `lpf_on: true` turns the filter on at them
    /// ([`HPF_DEFAULT`] and [`LPF_DEFAULT`] until one is set).
    pub hpf_last: f32,
    pub lpf_last: f32,
    /// The high-pass's and low-pass's slopes, dB an octave: 6, 12 (default), 18, 24, 36
    /// or 48 (§M.28).
    pub hpf_slope: u8,
    pub lpf_slope: u8,
    pub gate: Gate,
    pub eq_on: bool,
    #[serde(deserialize_with = "eq_bands")]
    pub eq: [Band; EQ_BANDS],
    pub comp: Comp,
    pub deesser: DeEsser,
    pub limiter: Limiter,
    /// Noise suppression right after the input delay: noise out, speech kept. It adds its
    /// kind's delay, so while any channel has it on the others are delayed alike and
    /// everything stays in line.
    pub denoise: bool,
    /// How much of the noise goes, % (0–100, default 100; §M.28). `speech`: how much of the
    /// suppressed sound is heard, the rest the sound as it came, delayed alike, so a little
    /// natural room stays. `low_delay`: how far the noise is turned down.
    pub denoise_amount: f32,
    /// How it is taken out.
    pub denoise_kind: DenoiseKind,
    /// The room it has learned for its `low_delay` kind (`denoise_learn`), or none.
    pub denoise_print: NoisePrint,
    pub mute: bool,
    /// dB; −144 and below is off.
    pub fader: f32,
    /// −1 (left) … +1 (right); for a linked pair, the balance.
    pub pan: f32,
    /// This (odd-numbered) channel and the next are a stereo pair, with this one's
    /// settings: the next keeps its own [`PAIR_OWN`] (its name and inputs) and its own
    /// plugins, and is given the rest. On an even-numbered channel: it is a pair's
    /// second (its first's, as [`Settings::normalised`] makes it).
    pub link: bool,
    pub solo: bool,
    pub sends: Vec<SendTo>,
    /// Its sends to the FX buses (after the fader unless set otherwise).
    pub fx_sends: Vec<SendTo>,
    /// Its send to the stream bus (after the fader unless set otherwise; on at 0 dB on a
    /// new desk, so the stream starts as the main mix).
    pub stream: SendTo,
    /// Plugins after the compressor, before the fader, in order (no fixed number).
    pub inserts: Vec<Insert>,
    /// Where its inserts sit (§M.28): after its processing (`post`, the default) or
    /// before it, straight after the trim and delay (`pre`).
    pub insert_point: InsertPoint,
    /// The DCA groups it belongs to (one flag per group).
    pub dca: Vec<bool>,
    /// It goes to the main bus (after its fader and pan).
    pub main: bool,
    /// The group buses it goes to (after its fader and pan).
    pub groups: Vec<bool>,
    /// The mute groups it belongs to.
    pub mute_groups: Vec<bool>,
    /// In the automix (§M.12): its level shared with the other automixed channels by how
    /// loud each is (gain sharing), after its fader's own level.
    pub automix: bool,
    /// Its weight in the automix, dB (−12…+12): a higher one wins more of the share.
    pub automix_weight: f32,
    /// Audio follows video (§M.12): the switcher input (by its label) this channel
    /// follows; empty: none.
    pub follows: String,
    /// Recall safe (§M.15): a snapshot's recall leaves this channel as it is. Kept with the
    /// desk, not taken from snapshots.
    pub safe: bool,
    /// In the IEM flow (§M.26, idn-iem.md): sent to the musicians' phones after its
    /// processing, before its fader and mute. A linked pair is marked as one (both sides).
    /// Taken from a snapshot only with its IEM mixes (`include_iem`).
    pub iem: bool,
    /// For the musicians' ears only (a click, a guide): it reaches the IEM flow (and the
    /// headphones by solo), never the main, aux, group, FX or stream buses (so never a
    /// matrix mix either), talkback's buses or a multitrack recording. Kept with the desk,
    /// not taken from snapshots.
    pub iem_only: bool,
}

impl Default for Channel {
    fn default() -> Self {
        Channel {
            name: String::new(),
            color: String::new(),
            source: None,
            input_b: 0,
            use_b: false,
            failover: false,
            shown: None,
            trim: 0.0,
            polarity: false,
            delay: 0.0,
            hpf: 0.0,
            lpf: 0.0,
            hpf_last: HPF_DEFAULT,
            lpf_last: LPF_DEFAULT,
            hpf_slope: 12,
            lpf_slope: 12,
            gate: Gate::default(),
            eq_on: true,
            eq: Band::defaults(),
            comp: Comp::default(),
            deesser: DeEsser::default(),
            limiter: Limiter::default(),
            denoise: false,
            denoise_amount: 100.0,
            denoise_kind: DenoiseKind::Speech,
            denoise_print: NoisePrint::default(),
            mute: false,
            fader: 0.0,
            pan: 0.0,
            link: false,
            solo: false,
            sends: vec![SendTo::default(); AUX],
            fx_sends: vec![SendTo::default(); FX],
            stream: SendTo {
                on: true,
                ..SendTo::default()
            },
            inserts: Vec::new(),
            insert_point: InsertPoint::Post,
            dca: vec![false; DCA],
            main: true,
            groups: vec![false; GROUPS],
            mute_groups: vec![false; MUTE_GROUPS],
            automix: false,
            automix_weight: 0.0,
            follows: String::new(),
            safe: false,
            iem: false,
            iem_only: false,
        }
    }
}

/// A ducker (§M.12): while its key channels (speech) are over the threshold, its target
/// channels (music, playback) go down by `depth`, after their faders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ducker {
    pub name: String,
    pub on: bool,
    /// The channels whose sound ducks the targets.
    pub keys: Vec<bool>,
    /// The channels ducked.
    pub targets: Vec<bool>,
    /// The level the keys must pass, dBFS (−80…0).
    pub threshold: f32,
    /// How far the targets go down, dB (−60…0).
    pub depth: f32,
    /// Going down, ms (1–1000); staying down after the keys fall quiet, ms (0–5000);
    /// coming back up, ms (10–10000).
    pub attack: f32,
    pub hold: f32,
    pub release: f32,
}

impl Default for Ducker {
    fn default() -> Self {
        Ducker {
            name: String::new(),
            on: false,
            keys: Vec::new(),
            targets: Vec::new(),
            threshold: -40.0,
            depth: -15.0,
            attack: 20.0,
            hold: 300.0,
            release: 800.0,
        }
    }
}

/// Audio follows video (§M.12): channels follow the switcher inputs they are set to,
/// coming up when their input is on air and going down (or off) when not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Afv {
    pub on: bool,
    /// The switcher's program source (`HOST (Switcher)`): what is on air comes from it.
    pub switcher: String,
    /// A following channel's level while its input is off air, dB (−144: off).
    pub off: f32,
    /// The fade between, ms (0–5000).
    pub fade: f32,
}

impl Default for Afv {
    fn default() -> Self {
        Afv {
            on: false,
            switcher: String::new(),
            off: -144.0,
            fade: 500.0,
        }
    }
}

/// A bus's settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bus {
    pub name: String,
    /// Its colour in panels (`#rrggbb`; empty: none).
    pub color: String,
    pub eq_on: bool,
    #[serde(deserialize_with = "eq_bands")]
    pub eq: [Band; EQ_BANDS],
    pub comp: Comp,
    pub limiter: Limiter,
    /// Noise suppression after its plugins, before its fader, as a channel's. This bus alone
    /// is later by its kind's delay (and what it feeds, by that much of it): no other bus
    /// waits for it.
    pub denoise: bool,
    /// As a channel's, 0–100.
    pub denoise_amount: f32,
    pub denoise_kind: DenoiseKind,
    /// The room it has learned for its `low_delay` kind (`denoise_learn`), or none.
    pub denoise_print: NoisePrint,
    pub mute: bool,
    pub fader: f32,
    /// Aux buses: sends to it are taken before the channel faders (monitor mixes).
    pub pre: bool,
    /// Aux buses: stereo (groups and matrix mixes always are).
    pub stereo: bool,
    /// Plugins after the limiter, before the fader (every bus: main, aux, groups, matrix
    /// mixes, FX buses, stream, headphones).
    pub inserts: Vec<Insert>,
    /// Groups and FX buses: into the main bus after their fader.
    pub to_main: bool,
    /// Matrix mixes: their sources (main, aux 1–16, groups 1–8, FX 1–8) and levels.
    pub sources: Vec<SendTo>,
    /// Matrix mixes: the sources' names, in the same order, as saved (`main`, `aux 3`,
    /// `group 2`, `fx 1`): a desk saved with another layout is put in place by name, not
    /// by place (the places moved when the aux went from 8 to 16).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source_names: Vec<String>,
    /// Heard on the headphones (the monitor bus) while on (§M.11).
    pub listen: bool,
    /// The main bus: summed to mono (both sides the same).
    pub mono: bool,
    /// The main bus: down by `dim_db`.
    pub dim: bool,
    /// How far `dim` turns it down, dB (−60 to 0; default −20).
    pub dim_db: f32,
    /// FX buses: the built-in effect its sends feed (§M.14); its return is all effect.
    pub effect: crate::fx::Effect,
    /// Main, aux, matrix and headphone buses: a 31-band graphic EQ (§M.14).
    pub geq: crate::fx::Geq,
    /// Recall safe (§M.15): a snapshot's recall leaves this bus as it is.
    pub safe: bool,
    /// FX buses: its return's sends into the aux buses (aux 1–16 in order; `on` and
    /// `level`, the rest unused), after its fader: an effect in a monitor mix. Whether it
    /// also goes into the main bus is `to_main`'s.
    pub aux_sends: Vec<SendTo>,
    /// Its loudness is metered (LUFS, as the main mix's: `meters.bus_lufs`). The main
    /// bus's and the stream bus's always are.
    pub loudness: bool,
    /// Feedback detection on its sound (§M.31): `off`, `detect` (rings reported) or
    /// `notch` (reported and notched). The aux buses watch by default, the rest not. Kept
    /// with the desk, not taken from snapshots.
    pub feedback: crate::feedback::FeedbackMode,
}

impl Default for Bus {
    fn default() -> Self {
        Bus {
            name: String::new(),
            color: String::new(),
            eq_on: true,
            eq: Band::defaults(),
            comp: Comp::default(),
            limiter: Limiter::default(),
            denoise: false,
            denoise_amount: 100.0,
            denoise_kind: DenoiseKind::Speech,
            denoise_print: NoisePrint::default(),
            mute: false,
            fader: 0.0,
            pre: true,
            stereo: false,
            inserts: Vec::new(),
            to_main: false,
            sources: Vec::new(),
            source_names: Vec::new(),
            listen: false,
            mono: false,
            dim: false,
            dim_db: -20.0,
            effect: crate::fx::Effect::default(),
            geq: crate::fx::Geq::default(),
            safe: false,
            aux_sends: Vec::new(),
            loudness: false,
            feedback: crate::feedback::FeedbackMode::Off,
        }
    }
}

/// The whole desk's settings: what a snapshot holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub channels: Vec<Channel>,
    pub main: Bus,
    pub aux: Vec<Bus>,
    pub dca: Vec<Dca>,
    pub groups: Vec<Bus>,
    pub matrix: Vec<Bus>,
    pub fx: Vec<Bus>,
    pub mute_groups: Vec<MuteGroup>,
    pub talkback: Talkback,
    pub buttons: Vec<Button>,
    /// The headphone (monitor) bus: what is soloed or listened to, else the main mix.
    pub monitor: Bus,
    /// The stream bus: the livestream's own mix, beside main.
    pub stream: Bus,
    /// Soloed channels are heard after their fader and pan (AFL) instead of before (PFL).
    pub solo_afl: bool,
    /// Channels go on the desk and park by themselves as their inputs are routed and
    /// unrouted (off by default; manual then). Kept with the
    /// desk, not taken from snapshots.
    pub auto_park: bool,
    /// Samples a block the desk runs (one of [`BLOCKS`]): kept
    /// with the desk, not taken from snapshots; from the desk's next start (its buffers,
    /// plugin chains and clock are made for it).
    pub block: usize,
    /// The desk's own sample rate (44100, 48000 or 96000; §N.40), from its next start;
    /// `None`: the machine's. Kept with the desk, not taken from snapshots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<u32>,
    /// The output patch (§M.11): what each desk output carries: `bus:J` (internal bus
    /// channel J, as [`Settings::output_labels`] names them), `pre:N` / `post:N`
    /// (channel N before or after its fader), `input:N`, `preeq:N`, `posteq:N` (channel N
    /// as its input came, before its EQ, after its EQ), `in:N` (desk input N as it came),
    /// or `""`.
    pub outputs: Vec<String>,
    /// The automix is on (§M.12): the channels set to it share their level.
    pub automix: bool,
    /// Duckers (§M.12).
    pub duckers: Vec<Ducker>,
    /// Audio follows video (§M.12).
    pub afv: Afv,
    /// Each desk output's delay, ms (0–500; §M.15): a delay speaker, a screen running late.
    pub output_delay: Vec<f32>,
    /// The last stage of every desk output. Kept with the desk, not taken from snapshots.
    pub last_stage: LastStage,
    /// A Behringer X32 whose preamps the desk controls over Ethernet (§M.23.1). Kept with
    /// the desk, not taken from snapshots.
    pub x32: X32Setting,
    /// Named output endpoints, each its own IDN output. Kept with the
    /// desk, not taken from snapshots.
    pub endpoints: Vec<Endpoint>,
    /// The IEM mixes (§M.26): each musician's levels of the IEM channels, which the phones
    /// mix by; kept with the desk, in a snapshot only with `include_iem`.
    pub iem_mixes: Vec<crate::iem::IemMix>,
    /// Phones may use a `control` token on the IEM flow (idn-iem.md §I.4; an
    /// option, off by default): a subscription sends its token over plain
    /// UDP, and a captured `control` token works on the desk's API for its life. Off: only
    /// `iem:<mix>` and `read` tokens there (and this machine's own requests). Kept with the
    /// desk, not taken from snapshots.
    pub iem_control: bool,
    /// Meter messages a second to each phone that asks for them on its push channel
    /// (idn-iem.md §I.7.1): one of [`crate::iem::METER_HZ_ALLOWED`] (1, 2, 4, 5, 10 or 20;
    /// another in a file is taken as the nearest below it), 10 by default; 0: none to any
    /// phone. Kept with the desk, not taken from snapshots.
    pub iem_meter_hz: u32,
    /// The length of the Opus frames the phones get, ms (idn-iem.md): one of
    /// [`crate::iem::FRAME_MS_ALLOWED`]; null (the default): the link's own
    /// ([`crate::iem::IemConfig::frame_ms`], 5). Kept with the desk, not taken from
    /// snapshots.
    pub iem_frame_ms: Option<f64>,
    /// In a snapshot: it holds the IEM mixes and marks, recalled with it (§M.26). Always
    /// false on the desk itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub includes_iem: bool,
    /// Feedback detection's thresholds and notches (§M.31; each bus's `feedback` says
    /// whether it is watched). Kept with the desk, not taken from snapshots.
    pub feedback: crate::feedback::FeedbackSettings,
    /// The track player's patch (§M.32): each stem role (lower case) to the desk channel
    /// (from 1) it plays on; a stereo role on a linked pair's first channel. Kept with the
    /// desk, not taken from snapshots.
    pub player_patch: BTreeMap<String, usize>,
    /// The recorder's track format (§M.34): one of [`RECORD_FORMATS`] (`"float32"` by
    /// default, `"pcm24"`), fixed for a recording at its start. Kept with the desk, not
    /// taken from snapshots.
    pub record_format: String,
    /// Where new recordings go (§M.34): `"library"` (the media library's recordings, when
    /// this machine has a library; else as `"folder"`) or `"folder"` (the desk's
    /// recordings folder). Kept with the desk, not taken from snapshots.
    pub recordings_place: String,
    /// The steps an edit list's history keeps (§M.37; 1 to [`EDIT_HISTORY_MAX`], 500 by
    /// default; older ones fall off), from the next list opened. Kept with the desk, not
    /// taken from snapshots.
    pub edit_history_max: usize,
    /// The fade an edit list's cut edge with no fade of its own is played and exported
    /// with (§M.37; 0 to [`EDIT_CUT_FADE_MAX`] ms, 5 by default), so a cut doesn't
    /// click. Kept with the desk, not taken from snapshots.
    pub edit_cut_fade_ms: u64,
    /// How long the OSC port remembers a sender after its last message (§M.38;
    /// [`OSC_CLIENT_KEEP_MIN`] to [`OSC_CLIENT_KEEP_MAX`] s, 300 by default), unless it
    /// subscribes. Kept with the desk, not taken from snapshots.
    pub osc_client_keep_s: u64,
    /// How late a block may start, ms, before the desk counts itself behind real time
    /// ([`BEHIND_MS_MIN`] to [`BEHIND_MS_MAX`], 5 by default): the state's `behind` and
    /// the event of the same name. Kept with the desk, not taken from snapshots.
    pub behind_ms: f32,
    /// How long a level takes to a new value, ms ([`LEVEL_RAMP_MS_MIN`] to
    /// [`LEVEL_RAMP_MS_MAX`], 2 by default): faders, mutes, pans, sends, trims and bus levels,
    /// changed by hand (a snapshot's recall has its own time). Kept with the desk, not taken
    /// from snapshots.
    pub level_ramp_ms: f32,
    /// How long a network source's sound is waited for on its way to the desk, one of
    /// [`NetWait::MODES`]: `"auto"` (the default), as long as its path needs, so a packet
    /// sent again on a link that loses some is still played and the source's delay grows to
    /// cover it; `"ceiling"`, the same but never longer than [`Settings::net_wait_ms`];
    /// `"fixed"`, exactly that long, whatever the path needs. Sound that takes longer is
    /// missing where it would have played (a few ms are covered). Kept with the desk, not
    /// taken from snapshots.
    pub net_wait: String,
    /// The figure for a [`Settings::net_wait`] of `"ceiling"` or `"fixed"`, ms (0 to
    /// [`NetWait::MOST_MS`], 20 by default; `"auto"` does not use it). Kept with the desk,
    /// not taken from snapshots.
    pub net_wait_ms: u32,
    /// How much a network source is given on top of what its path is known and found to need,
    /// percent of that, without what the source says it added before (0 to [`Safety::MOST_PCT`](idn_sound::safety::Safety), 5 by
    /// default), and never less than 0.3 ms: a single block later than all before it is heard
    /// so, on a long way too. 0: the 0.3 ms alone. With a fixed wait it is those alone, and a
    /// ceiling holds for both together. Kept with the desk, not taken from snapshots.
    pub net_safety_pct: u32,
    /// Whether a source the site's Discovery Server doesn't have is looked for on the local
    /// network (mDNS), from its next look-up; `None` (the default): as the desk was started
    /// ([`ConsoleConfig::mdns_fallback`](crate::ConsoleConfig::mdns_fallback)). Kept with the
    /// desk, not taken from snapshots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mdns_fallback: Option<bool>,
    /// For how many days a network source that is not heard is remembered with the delay
    /// its path needed: it begins with that when it is heard again (0 to
    /// [`NET_KEPT_DAYS_MAX`], 30 by default; 0: none is remembered). Kept with the desk, not
    /// taken from snapshots.
    pub net_kept_days: u32,
    /// How many times a minute the desk's clock may be woken more than a block late (its
    /// CPU held by something else: the state's `clock_held`) before the problem
    /// `clock_held` says so (0 to [`CLOCK_HELD_LIMIT`], 3 by default). Kept with the desk,
    /// not taken from snapshots.
    pub clock_held_max: u32,
    /// How long after the desk's clock was last started again the problem
    /// `clock_restarted` stays, seconds ([`CLOCK_RESTARTED_KEEP_MIN_S`] to
    /// [`CLOCK_RESTARTED_KEEP_MAX_S`], 600 by default). Kept with the desk, not taken from
    /// snapshots.
    pub clock_restarted_keep_s: u64,
    /// How long after a source's sound was last missing the problem `sound_missing` stays,
    /// seconds ([`SOUND_MISSING_CLEAR_MIN_S`] to [`SOUND_MISSING_CLEAR_MAX_S`], 60 by
    /// default). Kept with the desk, not taken from snapshots.
    pub sound_missing_clear_s: u64,
    /// The most silence a recording has written for sound lost in one go (1 to
    /// [`RECORD_GAP_LIMIT_S`] s, 60 by default): a longer gap ends the recording with an
    /// error, from the next recording. Kept with the desk, not taken from snapshots.
    pub record_gap_max_s: u64,
    /// How much sound of a recording can wait for its disk, seconds (1 to
    /// [`RECORD_BUFFER_MAX_S`], 4 by default), from the next recording: a disk that stalls
    /// longer loses blocks. In memory it takes 4 bytes a sample: 192 kB a second and channel
    /// at 48 kHz. Kept with the desk, not taken from snapshots.
    pub record_buffer_s: u64,
    /// The most memory that sound may take, MB of 2^20 bytes ([`RECORD_BUFFER_MIN_MB`] to
    /// [`RECORD_BUFFER_MAX_MB`], 512 by default), from the next recording: where the seconds
    /// take more, with many channels or at a high rate, they are cut to what fits. The
    /// answer of `record_start` and the state's `record` say how many are in force. Kept
    /// with the desk, not taken from snapshots.
    pub record_buffer_mb: u64,
    /// How far a recording's writing may be behind before the problem `recorder_late` says
    /// so, seconds ([`RECORD_LATE_MIN_S`] to [`RECORD_LATE_MAX_S`], 2 by default); a block
    /// lost is one at once. Kept with the desk, not taken from snapshots.
    pub record_late_s: f32,
    /// How long the disk must keep up before `recorder_late` is over, seconds
    /// ([`RECORD_LATE_CLEAR_MIN_S`] to [`RECORD_LATE_CLEAR_MAX_S`], 30 by default). Kept with
    /// the desk, not taken from snapshots.
    pub record_late_clear_s: u64,
    /// Whether a strip plays with its other plugins while one of them can't be loaded (false
    /// by default: the whole strip plays without its plugins until all of them load). One
    /// that takes the plugin host down while it loads keeps its whole strip out either way.
    /// Kept with the desk, not taken from snapshots.
    pub plugins_run_without_failed: bool,
    /// Whether a strip's plugins stop being run while the strip is silent (true by default),
    /// where every one of them may ([`Insert::sleep_when_silent`]); they run again from the
    /// first block with sound. Kept with the desk, not taken from snapshots.
    pub plugins_sleep: bool,
    /// How long a strip is silent before its plugins sleep, seconds ([`PLUGINS_SLEEP_MIN_S`]
    /// to [`PLUGINS_SLEEP_MAX_S`], 10 by default), or their tails when those are longer.
    /// Kept with the desk, not taken from snapshots.
    pub plugins_sleep_after_s: f32,
    /// The share of a block's time that one plugin may take alone before that block of it is
    /// counted ([`PLUGINS_OVER_SHARE_MIN`] to 1, 0.5 by default): the count `over_share` in the
    /// state's `plugins.strips`. Elapsed time, not processor time: a block in which the
    /// system interrupted the plugin's thread may count too. Nothing is switched off for it. Kept with the desk, not taken
    /// from snapshots.
    pub plugins_over_share: f32,
}

/// A named output endpoint: some desk outputs published as their own
/// IDN output (`"<desk> <name>"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Endpoint {
    /// Stable (`e1`, `e2`, …).
    pub id: String,
    pub name: String,
    /// The desk outputs it carries, from 1, in order.
    pub outputs: Vec<usize>,
}

/// The X32 the desk controls over Ethernet (§M.23.1, [`crate::x32`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct X32Setting {
    /// `""`: none; `"auto"`: the first found on the LAN; else its IP address or host name,
    /// with `:port` if not 10023.
    pub address: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings::new(32)
    }
}

/// Meters and gain reduction, for the panel.
#[derive(Debug, Clone, Default)]
pub struct Meters {
    /// Per channel: input (after trim) and output (after the fader).
    pub channel_in: Vec<Meter>,
    pub channel_out: Vec<Meter>,
    /// Per channel: gate, compressor, limiter and de-esser gain reduction, dB.
    pub channel_gr: Vec<(f32, f32, f32, f32)>,
    /// Per output channel.
    pub outputs: Vec<Meter>,
    /// Per desk output, its last stage since the desk started: how often it turned the
    /// sound down, by how much at most (dB), and samples it still had to cut. Empty
    /// where no last stage runs.
    pub last: Vec<(u64, f32, u64)>,
    /// Blocks whose plugins didn't finish in time (passed on dry), counted since the desk
    /// started: per channel (on a linked pair's first), and per bus strip (main, the aux
    /// buses, the groups, the matrix mixes, the FX buses, the stream bus, the headphones).
    pub channel_late: Vec<u64>,
    pub bus_late: Vec<u64>,
    /// Per bus strip (main, aux, groups, matrix, FX, stream, headphones): compressor and limiter
    /// gain reduction, dB.
    pub bus_gr: Vec<(f32, f32)>,
    /// The main bus's loudness, LUFS: momentary (400 ms) and short-term (3 s).
    pub lufs_m: f32,
    pub lufs_s: f32,
    /// And integrated, since the last reset (§M.15).
    pub lufs_i: f32,
    /// The stream bus's loudness: momentary, short-term and integrated.
    pub stream_lufs: (f32, f32, f32),
    /// Per bus strip (the order of `bus_late`): its loudness, momentary, short-term and
    /// integrated, where it is metered (the main and stream buses, and each bus with
    /// `loudness` on); `None` elsewhere.
    pub bus_lufs: Vec<Option<(f32, f32, f32)>>,
    /// Per channel: what the automix, the duckers and audio-follows-video do to it
    /// together, dB (0: nothing).
    pub channel_auto: Vec<f32>,
}

impl Meters {
    /// Made as `from` is, in the lists there are: nothing made or freed where they have
    /// its sizes (a `clone_from` of the whole made each list anew).
    pub(super) fn copy_from(&mut self, from: &Meters) {
        // (Taken apart, so that one added is not forgotten here.)
        let Meters {
            channel_in,
            channel_out,
            channel_gr,
            outputs,
            last,
            channel_late,
            bus_late,
            bus_gr,
            lufs_m,
            lufs_s,
            lufs_i,
            stream_lufs,
            bus_lufs,
            channel_auto,
        } = from;
        self.channel_in.clone_from(channel_in);
        self.channel_out.clone_from(channel_out);
        self.channel_gr.clone_from(channel_gr);
        self.outputs.clone_from(outputs);
        self.last.clone_from(last);
        self.channel_late.clone_from(channel_late);
        self.bus_late.clone_from(bus_late);
        self.bus_gr.clone_from(bus_gr);
        (self.lufs_m, self.lufs_s, self.lufs_i) = (*lufs_m, *lufs_s, *lufs_i);
        self.stream_lufs = *stream_lufs;
        self.bus_lufs.clone_from(bus_lufs);
        self.channel_auto.clone_from(channel_auto);
    }
}
