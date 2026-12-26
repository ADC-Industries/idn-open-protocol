//! The desk itself (spec/extensions/idn-mixer.md §M.2): settings and processing, block by
//! block, with no network in it, so it can be tested and embedded on its own.

use crate::dsp::{DeEss, Dynamics, Filter, KeyFilter, Meter, Shape, SlopeFilter, db};
use idn_iem::levels::pan_law;
use idn_plugin_host::protocol::ChainAudio;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod dsp;
mod settings_of;
use dsp::*;
pub use settings_of::*;
mod roundtrip;
mod types;
pub use roundtrip::{RoundTrip, roundtrip_give_up_s};
pub use types::*;

mod banks;
mod dynamics;
mod mix;
mod parts;
mod processing;
use parts::*;

/// The rate when nothing says otherwise (`node::rate::DEFAULT`).
pub const DEFAULT_RATE: f32 = 48_000.0;

/// `hz` if it is one of `node::rate::RATES`, else the default (48 kHz).
fn valid_rate(hz: u32) -> u32 {
    if idn_open_protocol::node::rate::valid(hz) {
        hz
    } else {
        idn_open_protocol::node::rate::DEFAULT
    }
}

/// Samples per block when nothing chose one: 128 (2.67 ms). A machine may set its own
/// default ([`default_block`]), a desk its own ([`BLOCKS`], [`Desk::with_block`]).
pub const BLOCK: usize = 128;
/// The block sizes a desk runs: 32 (0.67 ms), 64 (1.33 ms), 128 (2.67
/// ms) or 256 samples (5.33 ms). Powers of two, as sound cards' buffers are: a desk on a
/// card whose buffer is its block has no buffering between them.
pub const BLOCKS: [usize; 4] = [32, 64, 128, 256];

/// This machine's default block: `IDN_DESK_BLOCK` (one of [`BLOCKS`]), else [`BLOCK`].
/// For a desk with none saved (its Setup, `--block` win).
pub fn default_block() -> usize {
    // The tests' desks are the built-in block whatever the machine sets (a lab's 32
    // failed twenty of them); one wanting another says so
    // (`Desk::with_block`).
    if cfg!(test) {
        return BLOCK;
    }
    static D: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *D.get_or_init(|| {
        idn_common::switches::value("IDN_DESK_BLOCK")
            .and_then(|v| v.trim().parse().ok())
            .filter(|b| BLOCKS.contains(b))
            .unwrap_or(BLOCK)
    })
}
/// Blocks of exact silence before a desk rests ([`Desk::process`]): 10 s, past the
/// longest hold (the ducker's 5 s) and the meters' and loudness windows.
pub const REST_AFTER: u32 = (10.0 * DEFAULT_RATE) as u32 / BLOCK as u32;
/// Aux buses (16 from 2026-11-08, was 8: console parity with an X32's).
pub const AUX: usize = 16;
/// DCA groups.
pub const DCA: usize = 16;
/// Group buses (§M.11): stereo, fed from channels after their faders, into the main bus.
pub const GROUPS: usize = 8;
/// Matrix mixes (§M.11): stereo mixes of the main, aux and group buses (8, was 4).
pub const MATRIX: usize = 8;
/// FX buses (§M.11): stereo, fed by channels' FX sends, their plugins (a reverb, a
/// delay) and return into the main bus (8, was 4).
pub const FX: usize = 8;
/// Mute groups (8 from 2026-11-18, was 6; a desk saved with 6 gets 7 and 8 off).
pub const MUTE_GROUPS: usize = 8;
/// User-assignable buttons.
pub const BUTTONS: usize = 8;
/// Bands in every parametric EQ, a channel's and a bus's (§M.15: eight from 2026-11-18;
/// six before, four before that). A band at 0 dB costs nothing.
pub const EQ_BANDS: usize = 8;
/// Duckers (§M.12).
pub const DUCKERS: usize = 4;
/// The monitor pair's first output channel.
pub const MONITOR: usize = 2 + 2 * AUX;
/// Output channels: main L/R, each aux L/R (a mono aux on both), monitor L/R, then each
/// group's L/R, each matrix's L/R, each FX return's L/R and the stream bus's L/R. The
/// output patch's `bus:J` numbers them so, from 0 (the numbers of before 2026-11-08 are
/// no longer kept).
pub const OUTPUTS: usize = MONITOR + 2 + 2 * GROUPS + 2 * MATRIX + 2 * FX + 2;
/// The stream bus's first internal channel (a dedicated stereo bus for
/// the livestream, beside main; its own channel sends, EQ, dynamics and limiter): after
/// the FX returns, so every channel before it keeps its place.
pub const STREAM: usize = fx_out(FX);
/// A matrix's sources: the main bus, then each aux bus, each group, each FX return.
pub const MATRIX_SOURCES: usize = 1 + AUX + GROUPS + FX;

/// Group `k`'s first output channel (`k` from 0).
pub const fn group_out(k: usize) -> usize {
    MONITOR + 2 + 2 * k
}

/// Matrix `k`'s first output channel (`k` from 0).
pub const fn matrix_out(k: usize) -> usize {
    MONITOR + 2 + 2 * GROUPS + 2 * k
}

/// FX return `k`'s first output channel (`k` from 0): after the matrix mixes.
pub const fn fx_out(k: usize) -> usize {
    MONITOR + 2 + 2 * GROUPS + 2 * MATRIX + 2 * k
}

/// The first output channel of a matrix's source `j` (main, aux 1–8, groups 1–8,
/// FX 1–4).
const fn source_out(j: usize) -> usize {
    if j == 0 {
        0
    } else if j <= AUX {
        2 * j
    } else if j <= AUX + GROUPS {
        group_out(j - 1 - AUX)
    } else {
        fx_out(j - 1 - AUX - GROUPS)
    }
}

/// Where target gain `j` of a channel goes (main L/R, each aux's two, each group's two,
/// each FX bus's two): its bus channel.
const fn gain_target(j: usize) -> usize {
    if j < MONITOR {
        j
    } else if j < MONITOR + 2 * GROUPS {
        j + 2
    } else {
        fx_out(0) + j - MONITOR - 2 * GROUPS
    }
}

/// What the desk sends its insert chains' blocks to: the plugin host, or a stand-in.
pub trait Inserts: Send + Sync {
    /// Sends block `seq` of these chains.
    fn submit(&self, seq: u64, chains: &[ChainAudio]);
    /// [`submit`](Self::submit), its results waited for `within` this long from now (`None`:
    /// no time is kept): what isn't done by then is left out of the answer.
    fn submit_within(&self, seq: u64, chains: &[ChainAudio], within: Option<Duration>) {
        let _ = within;
        self.submit(seq, chains);
    }
    /// Block `seq`'s results, waiting up to `wait` for them.
    fn take(&self, seq: u64, wait: Duration) -> Option<Vec<ChainAudio>>;
    /// A block's results, done with, handed back to be filled again (the clock thread
    /// frees nothing). Dropped where nothing takes them back.
    fn recycle(&self, _results: Vec<ChainAudio>) {}
}

/// A plugin host's address: whether two handles are the same host.
fn host_key(p: &Arc<dyn Inserts>) -> usize {
    Arc::as_ptr(p) as *const () as usize
}

/// What a block waits for from the plugin host ([`Desk::plugin_ask`]): the host, the
/// block's number and how long.
pub struct PluginAsk {
    host: Arc<dyn Inserts>,
    seq: u64,
    wait: Duration,
}

impl PluginAsk {
    /// Waiting as long as `wait` (an export's pass has no clock to keep: a slow plugin
    /// is waited for instead of its block going on dry).
    pub fn patient(mut self, wait: Duration) -> PluginAsk {
        self.wait = wait;
        self
    }

    /// Waits for the results, with the desk let go: them, for
    /// [`Desk::process_fetched`], and the host, to hand back with [`Desk::give_back`].
    pub fn wait(self) -> (Fetched, Arc<dyn Inserts>) {
        let results = self.host.take(self.seq, self.wait);
        let fetched = Fetched {
            host: host_key(&self.host),
            seq: self.seq,
            results,
        };
        (fetched, self.host)
    }

    /// [`PluginAsk::wait`], given up soon after `stop` says so, and at once when the host
    /// has stopped.
    pub fn wait_unless(mut self, stop: impl Fn() -> bool) -> (Fetched, Arc<dyn Inserts>) {
        const LOOK_EVERY: Duration = Duration::from_millis(200);
        let end = Instant::now() + self.wait;
        while end.saturating_duration_since(Instant::now()) > LOOK_EVERY && !stop() {
            let asked = Instant::now();
            let results = self.host.take(self.seq, LOOK_EVERY);
            // (Nothing before its time was up: nothing will come.)
            if results.is_some() || asked.elapsed() < LOOK_EVERY {
                let fetched = Fetched {
                    host: host_key(&self.host),
                    seq: self.seq,
                    results,
                };
                return (fetched, self.host);
            }
        }
        self.wait = if stop() {
            Duration::ZERO
        } else {
            end.saturating_duration_since(Instant::now())
        };
        self.wait()
    }
}

/// A block's plugin results waited for with the desk let go ([`PluginAsk::wait`]): the
/// block takes them only if they are from the host and for the block it would have asked
/// for itself; else it asks as before.
pub struct Fetched {
    /// The host's address (`host_key`) and the block they are for.
    host: usize,
    seq: u64,
    /// What came back in time (none: the block goes on dry, as before).
    results: Option<Vec<ChainAudio>>,
}

impl Fetched {
    /// Whether the host answered at all.
    pub fn came(&self) -> bool {
        self.results.is_some()
    }
}

/// What a settings change needs that can be made with the desk let go:
/// noise suppressors, effect units, the output patch and the IEM lanes. Empty (the
/// default): all made under the desk's lock, as before.
#[derive(Default)]
pub struct Prepared {
    /// Suppressors for channels turning it on ([`Desk::denoisers_needed`]).
    pub denoise: Vec<(usize, idn_dsp::denoise::RateDenoiser)>,
    /// Units for FX buses whose effect changes kind ([`Desk::fx_needed`]).
    pub fx: Vec<(usize, crate::fx::MadeFx)>,
    /// The output patch read.
    patch: Option<Vec<Tap>>,
    /// The IEM flow's channels, and the talkback microphone's lane among them.
    iem: Option<(Arc<Vec<usize>>, Option<usize>)>,
}

impl Prepared {
    /// All of it for `s`, on a desk of `outputs` outputs at `hz` ([`Desk::rate_hz`]), with
    /// the desk let go: the suppressors for channels `denoise` and the units for FX buses
    /// `fx`, as the desk said it needs them.
    pub fn make(
        s: &Settings,
        outputs: usize,
        hz: u32,
        denoise: Vec<usize>,
        fx: Vec<usize>,
    ) -> Prepared {
        Prepared {
            denoise: denoise.into_iter().map(|i| (i, denoiser(i, hz))).collect(),
            fx: fx
                .into_iter()
                .filter_map(|k| {
                    let e = &s.fx.get(k)?.effect;
                    Some((k, crate::fx::MadeFx::new(e, hz as f32)))
                })
                .collect(),
            patch: Some(patch_of(s, outputs)),
            iem: Some((
                Arc::new(crate::iem::marked(s)),
                crate::iem::talkback_lane(s),
            )),
        }
    }
}

/// What a settings change replaced ([`Desk::set_normalised_with`]): the settings before,
/// and the effect units, output patch and IEM list let go, all freed where the caller
/// drops it (with the desk let go).
pub struct Replaced {
    /// The settings before.
    pub settings: Arc<Settings>,
    /// (Held only to be freed where the caller drops it.)
    _rest: ReplacedRest,
}

/// What [`Replaced`] holds to be freed: the effect units, the output patch, the IEM list.
type ReplacedRest = (Vec<(usize, crate::fx::MadeFx)>, Vec<Tap>, Arc<Vec<usize>>);

/// Plugin hosts a desk let go of ([`Desk::set_plugins`]): dropped by the caller with the
/// desk let go (a host's last drop stops its process).
pub struct OldHosts {
    _old: Option<Arc<dyn Inserts>>,
    _retired: Option<Arc<dyn Inserts>>,
}

/// Samples the EQ analyzer looks at (170 ms at 48 kHz).
pub const SCOPE: usize = 8192;

/// The chain number of the main bus's inserts; aux bus `k` (from 0) is one more than this
/// plus `k`.
pub const MAIN_CHAIN: u32 = 1000;
/// Group `k`'s chain is this plus `k`.
pub const GROUP_CHAIN: u32 = 1100;
/// FX bus `k`'s chain is this plus `k` (in the groups' stage: both return into main).
pub const FX_CHAIN: u32 = 1150;
/// Matrix `k`'s chain is this plus `k`.
pub const MATRIX_CHAIN: u32 = 1200;
/// The headphone bus's chain.
pub const MONITOR_CHAIN: u32 = 1300;
/// The stream bus's chain.
pub const STREAM_CHAIN: u32 = 1350;

/// The bus strips, in the order of [`Meters::bus_late`]: the main bus, the aux buses, the
/// groups, the matrix mixes, the FX returns, the stream bus, the headphones.
pub const BUS_STRIPS: usize = 1 + AUX + GROUPS + MATRIX + FX + 1 + 1;
/// The stream bus's strip number.
pub const STREAM_STRIP: usize = 1 + AUX + GROUPS + MATRIX + FX;

/// Bus strip `k`'s chain and first internal bus channel.
pub const fn bus_strip(k: usize) -> (u32, usize) {
    if k <= AUX {
        (MAIN_CHAIN + k as u32, 2 * k)
    } else if k <= AUX + GROUPS {
        let g = k - 1 - AUX;
        (GROUP_CHAIN + g as u32, group_out(g))
    } else if k <= AUX + GROUPS + MATRIX {
        let m = k - 1 - AUX - GROUPS;
        (MATRIX_CHAIN + m as u32, matrix_out(m))
    } else if k <= AUX + GROUPS + MATRIX + FX {
        let f = k - 1 - AUX - GROUPS - MATRIX;
        (FX_CHAIN + f as u32, fx_out(f))
    } else if k == STREAM_STRIP {
        (STREAM_CHAIN, STREAM)
    } else {
        (MONITOR_CHAIN, MONITOR)
    }
}

/// How long the desk waits for the last block's plugin results before passing it dry: at
/// most 0.5 ms, and a quarter of its block (a fixed 0.5 ms was three quarters of a
/// 32-sample block).
fn plugin_wait(block: usize, hz: u32) -> Duration {
    Duration::from_micros((block as u64 * 1_000_000 / u64::from(hz) / 4).min(500))
}

/// How long from now the results of a block sent now are waited for, the next block due at
/// `next_due`: until then and [`plugin_wait`], less a little for the way back.
fn results_within(next_due: Instant, block: usize, hz: u32) -> Duration {
    let left = next_due.saturating_duration_since(Instant::now());
    let all = left + plugin_wait(block, hz);
    all - (all / 4).min(Duration::from_micros(200))
}

/// A channel coming on fades its input in over this many samples (10 ms at `hz`).
fn channel_fade(hz: u32) -> u32 {
    hz / 100
}

/// Channel `i`'s noise suppression (from 0): the network's 10 ms frames of the channels
/// begin at places spread over that time, the two sides of a pair at the same one. (All
/// began together, and one block did the work of all of them.)
fn denoiser(i: usize, hz: u32) -> idn_dsp::denoise::RateDenoiser {
    // (Each pair's place far from the ones before it, however many there are.)
    let place = (i / 2) * 297 % idn_dsp::denoise::FRAME;
    idn_dsp::denoise::RateDenoiser::placed(hz, place)
}

/// Samples a channel waits, silent, when its noise suppression comes in: what the
/// suppressor still holds from before (its whole delay at the desk's rate: a bug run,
/// at 44.1 and 96 kHz that is more than the network's 30 ms) and a frame more. One
/// figure for every channel: a pair waking with two would comb.
fn denoise_wait(hz: u32) -> usize {
    idn_dsp::denoise::latency(hz) + idn_dsp::denoise::FRAME * hz as usize / 48_000
}

/// A channel's strip as it starts: filters set from its settings, everything else
/// silent.
fn fresh_strip(c: &Channel, hz: u32) -> Strip {
    // (The suppression's dry line only for a channel that has it on: made with the
    // settings when it goes on, `set_normalised_with`.)
    let nr_dry = if c.denoise {
        Delay::with_room(hz, idn_dsp::denoise::latency(hz))
    } else {
        Delay::new(hz)
    };
    strip_with(
        c,
        hz,
        vec![0.0; STRIP_GAINS],
        Delay::with_room(hz, strip_delay_room(c, hz)),
        nr_dry,
    )
}

/// A strip's gains (see [`Strip::gains`]).
const STRIP_GAINS: usize = 2 + 2 * AUX + 2 * GROUPS + 2 * FX + 2;

/// The longest input delay channel `c`'s strip runs now at `hz`, in samples: its own and
/// the noise suppression's line-up (as the strip takes them).
fn strip_delay_room(c: &Channel, hz: u32) -> usize {
    (c.delay.clamp(0.0, 250.0) * hz as f32 / 1000.0) as usize + idn_dsp::denoise::latency(hz)
}

/// [`fresh_strip`] with its gains (zero, [`STRIP_GAINS`] of them) and delay lines (new or
/// restarted) given.
fn strip_with(c: &Channel, hz: u32, gains: Vec<f32>, delay: Delay, nr_dry: Delay) -> Strip {
    let rate = hz as f32;
    let filter = |shape, f: f32, slope: u8| {
        let mut x = SlopeFilter::default();
        x.tune(shape, rate, f, slope);
        x
    };
    Strip {
        hpf: filter(Shape::HighPass, c.hpf, c.hpf_slope),
        lpf: filter(Shape::LowPass, c.lpf, c.lpf_slope),
        eq: eq_filters(&effective(&c.eq, c.eq_on), rate),
        eq_now: effective(&c.eq, c.eq_on),
        gate: Dynamics::default(),
        comp: Dynamics::default(),
        gate_key: KeyFilter::default(),
        comp_key: KeyFilter::default(),
        lim: Dynamics::default(),
        deess: DeEss::default(),
        delay,
        denoise: None,
        nr_dry,
        nr_on: c.denoise,
        nr_gain: 1.0,
        nr_wait: 0,
        gains,
        fade_in: 0,
        trim_now: None,
        dyn_mix: [
            if c.gate.on { 1.0 } else { 0.0 },
            if c.comp.on { 1.0 } else { 0.0 },
            if c.limiter.on { 1.0 } else { 0.0 },
        ],
        post_gain: None,
        taken: false,
    }
}

/// Whether channel settings `a` and `b` differ in a level the desk ramps (its trim, mute,
/// fader, pan, sends and where it goes; as `channel_mix` and the trim take them).
fn channel_levels_moved(a: &Channel, b: &Channel) -> bool {
    (a.trim, a.polarity, a.mute, a.fader, a.pan, a.link, a.main)
        != (b.trim, b.polarity, b.mute, b.fader, b.pan, b.link, b.main)
        || a.sends != b.sends
        || a.fx_sends != b.fx_sends
        || a.stream != b.stream
        || a.groups != b.groups
        || a.dca != b.dca
        || a.mute_groups != b.mute_groups
}

/// Whether bus settings `a` and `b` differ in a level the desk ramps (its mute, fader,
/// dim and mono, a matrix mix's sources).
fn bus_levels_moved(a: &Bus, b: &Bus) -> bool {
    (a.mute, a.fader, a.dim, a.dim_db, a.mono) != (b.mute, b.fader, b.dim, b.dim_db, b.mono)
        || a.sources != b.sources
        || a.aux_sends != b.aux_sends
}

/// Channels rest in banks of this many (a linked pair never straddles two).
pub const BANK: usize = 4;
/// A muted bank rests after this many blocks muted (0.5 s: not on a quick toggle).
#[cfg_attr(not(test), allow(dead_code))] // (the default block's: the tests use it)
const MUTE_REST: u32 = (0.5 * DEFAULT_RATE) as u32 / BLOCK as u32;

/// The processing state of a channel.
#[derive(Clone)]
struct Strip {
    hpf: SlopeFilter,
    lpf: SlopeFilter,
    eq: [Filter; EQ_BANDS],
    /// The bands as the filters play them now, gliding to the settings (see [`glide`]).
    eq_now: [Band; EQ_BANDS],
    gate: Dynamics,
    comp: Dynamics,
    /// The gate's and the compressor's key filters (§M.28).
    gate_key: KeyFilter,
    comp_key: KeyFilter,
    lim: Dynamics,
    deess: DeEss,
    /// The input delay.
    delay: Delay,
    /// Its noise suppression, while `denoise` is on.
    denoise: Option<idn_dsp::denoise::RateDenoiser>,
    /// The sound as it came, delayed as the suppression delays it (`denoise_amount`).
    nr_dry: Delay,
    /// The suppression in the channel's path now. It follows the setting through a short
    /// fade (`nr_gain`, 1 when not switching): out, the switch, and in again, after
    /// `nr_wait` samples of silence when switched on (what the suppressor still holds
    /// from before). Switched at once, the channel jumped 20 ms in its sound and
    /// clicked, 18 times of 20.
    nr_on: bool,
    nr_gain: f32,
    nr_wait: usize,
    /// Gains last block (ramped from to the new ones): main L, main R, each aux's two,
    /// each group's two.
    gains: Vec<f32>,
    /// Samples left of its fade-in after it starts (a routed input, a channel put on the
    /// desk): the lane fades a new route in, but the channel can come on up to a routing
    /// check later, at full level.
    fade_in: u32,
    /// The trim (with its polarity) as it plays now, ramped to the settings (a step was a
    /// click). `None` until the first block.
    trim_now: Option<f32>,
    /// The gate's, compressor's and limiter's share of the signal: 1 on, 0 off,
    /// faded between.
    dyn_mix: [f32; 3],
    /// Its post-fader gain as it plays now. `None` until the first block.
    post_gain: Option<f32>,
    /// A change made while a recall's fade runs moved its levels: they go over the short
    /// ramp (`Desk::quick`), not the rest of the fade.
    taken: bool,
}

impl Strip {
    /// Back to [`fresh_strip`] for `c` (silent, its filters set from its settings), on the
    /// clock thread: its gains' list and delay lines kept and cleared, its suppressor kept
    /// as it is; nothing made or freed (a strip waking from rest made a strip and freed
    /// one).
    fn start_afresh(&mut self, c: &Channel, hz: u32) {
        let mut gains = std::mem::take(&mut self.gains);
        gains.clear();
        gains.resize(STRIP_GAINS, 0.0);
        let mut delay = std::mem::replace(&mut self.delay, Delay::new(hz));
        delay.restart();
        let mut nr_dry = std::mem::replace(&mut self.nr_dry, Delay::new(hz));
        nr_dry.restart();
        let denoise = self.denoise.take();
        *self = strip_with(c, hz, gains, delay, nr_dry);
        self.denoise = denoise;
    }
}

/// The processing state of a bus (two sides).
#[derive(Clone)]
struct BusState {
    eq: [[Filter; EQ_BANDS]; 2],
    /// The bands as the filters play them now, gliding to the settings (see [`glide`]).
    eq_now: [Band; EQ_BANDS],
    comp: Dynamics,
    lim: Dynamics,
    gain: f32,
    /// The main's dim gain and mono amount (0 stereo, 1 mono) as they play now, ramped to
    /// the settings (a 20 dB step on air clicked).
    dim: f32,
    mono: f32,
    /// A matrix mix's sources' gains as they play now.
    src_gain: [f32; MATRIX_SOURCES],
    /// The compressor's and limiter's share.
    dyn_mix: [f32; 2],
    /// Its built-in effect and graphic EQ (§M.14).
    fx: crate::fx::FxState,
    geq: crate::fx::GeqState,
    /// Its feedback notches (§M.31), apart from its EQ.
    notch: crate::feedback::NotchBank,
    /// As a strip's: a change made while a recall's fade runs moved its levels.
    taken: bool,
    /// The desk's rate, Hz: what its filters and dynamics are tuned for.
    rate: f32,
}

impl BusState {
    fn new(b: &Bus, gain: f32, rate: f32) -> BusState {
        let now = effective(&b.eq, b.eq_on);
        BusState {
            eq: [eq_filters(&now, rate), eq_filters(&now, rate)],
            eq_now: now,
            comp: Dynamics::default(),
            lim: Dynamics::default(),
            gain,
            dim: if b.dim { db(b.dim_db) } else { 1.0 },
            mono: if b.mono { 1.0 } else { 0.0 },
            src_gain: [0.0; MATRIX_SOURCES],
            dyn_mix: [
                if b.comp.on { 1.0 } else { 0.0 },
                if b.limiter.on { 1.0 } else { 0.0 },
            ],
            fx: crate::fx::FxState::default(),
            geq: crate::fx::GeqState::default(),
            notch: crate::feedback::NotchBank::new(rate),
            taken: false,
            rate,
        }
    }
}

/// Chains' latencies as the desk takes them: at most a second at `hz` (a plugin saying -1
/// as 4 294 967 295 samples had the clock thread ask for a 16 GiB delay line).
fn bounded_latency(mut chains: BTreeMap<u32, u32>, hz: u32) -> BTreeMap<u32, u32> {
    let most = hz;
    for l in chains.values_mut() {
        *l = (*l).min(most);
    }
    chains
}

/// A delay line of a settable length (latency compensation, the input delay). A new
/// length crossfades from the old over 2 ms (`Delay::fade_len`): taken at once it left a
/// gap of silence (longer) or skipped sound (shorter), a click on every bus, e.g. every
/// channel's line-up when noise suppression went on anywhere.
///
/// Its ring may be made ready longer than the delay has grown to ([`Delay::with_room`],
/// [`Delay::reserve`], off the clock thread): it then plays exactly what a ring grown as
/// it went would (what lies further back than that reads as silence), with nothing made
/// or freed on the clock thread.
#[derive(Clone)]
struct Delay {
    /// The desk's rate, Hz (its fade and least ring follow it).
    hz: u32,
    /// A ring of the last samples, `buf.len()` a power of two (or empty).
    buf: Vec<f32>,
    pos: usize,
    /// The ring's length as the delay has grown it (a power of two, at most `buf.len()`;
    /// 0 before its first block): samples further back are never read.
    cap: usize,
    /// How far back the ring may hold sound: further back it is known to be silent.
    used: usize,
    /// The length now, and the one being faded from (with the samples of fade left).
    len: usize,
    from: usize,
    fade: usize,
}

impl Delay {
    /// A delay line for a desk at `hz`, its ring not made yet (nothing allocated).
    fn new(hz: u32) -> Delay {
        Delay {
            hz,
            buf: Vec::new(),
            pos: 0,
            cap: 0,
            used: 0,
            len: 0,
            from: 0,
            fade: 0,
        }
    }

    /// 2 ms at the desk's rate.
    fn fade_len(&self) -> usize {
        (self.hz / 500) as usize
    }

    /// The ring a delay of up to `need - 1` samples grows to.
    fn ring_for(&self, need: usize) -> usize {
        // At least the suppression's line-up at the desk's rate from the first block, so
        // turning it on doesn't grow every channel's ring on the clock thread (
        // 960 fit 1024 at 48 kHz, not 1370 at 44.1 or 2400 at 96).
        let least = (idn_dsp::denoise::latency(self.hz) + 1)
            .next_power_of_two()
            .max(1024);
        need.next_power_of_two().max(least)
    }

    /// A delay line at `hz` with its ring made now for delays up to `most` samples.
    fn with_room(hz: u32, most: usize) -> Delay {
        let mut d = Delay::new(hz);
        d.reserve(most);
        d
    }

    /// Room made for delays up to `most` samples (not on the clock thread: where a setting
    /// or a chain's latency changes), the sound so far kept; nothing when there is room.
    fn reserve(&mut self, most: usize) {
        let want = self.ring_for(most.saturating_add(1));
        let n = self.buf.len();
        if n >= want {
            return;
        }
        let mut buf = vec![0.0f32; want];
        // The last `cap` samples (all that is read), the oldest first.
        let keep = self.cap;
        for k in 0..keep {
            buf[want - keep + k] = self.buf[(self.pos + n - keep + k) & (n - 1)];
        }
        self.buf = buf;
        self.pos = 0;
        self.used = keep;
    }

    /// As a new delay line (silent, its first block next), its ring kept: a strip waking
    /// afresh on the clock thread makes and frees nothing.
    fn restart(&mut self) {
        (self.cap, self.len, self.from, self.fade) = (0, 0, 0, 0);
    }

    fn run(&mut self, x: &mut [f32], len: usize) {
        if self.cap == 0 {
            // Its first block: nothing before it to fade from (a set delay from the start).
            (self.len, self.from, self.fade) = (len, len, 0);
        } else if len != self.len {
            // (Mid-fade: from the length being faded to.)
            self.from = self.len;
            self.len = len;
            self.fade = self.fade_len();
        }
        // (Run at 0 too, so the samples a longer delay needs are there when it comes.)
        let need = self.len.max(self.from) + 1;
        if self.cap < need {
            self.grow(need);
        }
        let mask = self.buf.len() - 1;
        self.used = (self.used + x.len()).min(self.buf.len());
        if self.len == 0 && self.fade == 0 && x.len() <= self.buf.len() {
            // No delay and no fade (most lines, most of the time): the sound stays as it
            // is, and is only kept, in one piece or two.
            let (a, b) = x.split_at(x.len().min(self.buf.len() - self.pos));
            self.buf[self.pos..self.pos + a.len()].copy_from_slice(a);
            self.buf[..b.len()].copy_from_slice(b);
            self.pos = (self.pos + x.len()) & mask;
            return;
        }
        let fade_len = self.fade_len();
        for v in x {
            self.buf[self.pos] = *v;
            let to = self.buf[(self.pos + self.buf.len() - self.len) & mask];
            *v = if self.fade > 0 {
                let from = self.buf[(self.pos + self.buf.len() - self.from) & mask];
                let n = fade_len.max(self.fade).max(1);
                let t = (n - self.fade) as f32 / n as f32;
                self.fade -= 1;
                from + (to - from) * t
            } else {
                to
            };
            self.pos = (self.pos + 1) & mask;
        }
    }

    /// A longer ring, the samples so far kept in order (only when a delay grows): what
    /// lies further back than the old one held is silence.
    fn grow(&mut self, need: usize) {
        let cap = self.ring_for(need);
        let old = self.cap;
        let n = self.buf.len();
        if n < cap {
            // No room made ready: a longer ring made here.
            let mut buf = vec![0.0f32; cap];
            // The oldest sample kept first.
            for k in 0..old {
                buf[cap - old + k] = self.buf[(self.pos + n - old + k) & (n - 1)];
            }
            self.buf = buf;
            self.pos = 0;
            self.used = old;
        } else {
            // Room made ready: what lies further back than the last `old` samples silenced,
            // where it isn't yet. (The whole ring was, of every channel in one block, when a
            // plugin with a long delay came.)
            let mask = n - 1;
            for back in old + 1..=self.used {
                self.buf[(self.pos + n - back) & mask] = 0.0;
            }
            self.used = self.used.min(old);
        }
        self.cap = cap;
    }
}

/// A stage of bus insert chains (§M.11): each block, a bus's signal goes to its chain and
/// comes back from the last block's. While any bus of the stage has plugins, every bus of
/// it comes out one block (and the longest chain's latency) later, those without plugins
/// (or whose result was late) delayed to line up.
struct Stage {
    /// The desk's rate, Hz (its delay lines').
    hz: u32,
    /// Per bus channel: the last block's signal, its dry delay, its line-up delay.
    prev: Vec<Vec<f32>>,
    dry: Vec<Delay>,
    delay: Vec<Delay>,
}

impl Stage {
    /// An empty stage for a desk at `hz`.
    fn new(hz: u32) -> Stage {
        Stage {
            hz,
            prev: Vec::new(),
            dry: Vec::new(),
            delay: Vec::new(),
        }
    }
}

/// Delays a set of channels by a stage's latency, to stay in line with it.
struct Lag {
    /// The desk's rate, Hz (its delay lines').
    hz: u32,
    lines: Vec<Delay>,
}

impl Lag {
    /// For `chans` channels at `hz`, their delay lines made now (they run every block:
    /// made on the clock thread's first before).
    fn for_chans(chans: usize, hz: u32) -> Lag {
        Lag {
            hz,
            lines: vec![Delay::with_room(hz, 0); chans],
        }
    }

    /// Room for a lag of up to `most` samples (see [`Delay::reserve`]).
    fn reserve(&mut self, most: usize) {
        for d in &mut self.lines {
            d.reserve(most);
        }
    }

    fn run(&mut self, chans: &mut [Vec<f32>], len: usize) {
        self.lines.resize(chans.len(), Delay::new(self.hz));
        for (d, c) in self.lines.iter_mut().zip(chans) {
            d.run(c, len);
        }
    }
}

/// The desk: settings, processing state, meters.
pub struct Desk {
    /// The desk's sample rate, Hz (one of `node::rate::RATES`): set when it is made, the
    /// same for its life.
    hz: u32,
    /// Samples a block (one of [`BLOCKS`]), and in blocks: rest after 10 s of silence,
    /// a muted channel after 0.5 s ([`REST_AFTER`], [`MUTE_REST`] at the default block).
    block: usize,
    rest_after: u32,
    mute_rest: u32,
    /// Behind an Arc: readers take it in an instant and clone or serialise it with the
    /// desk's lock let go, which the clock thread takes every 2 ms.
    settings: Arc<Settings>,
    /// Desk inputs (the input patch's choices) and outputs (the output patch's).
    inputs: usize,
    outputs: usize,
    /// The channels' running state and block buffers.
    chans: Channels,
    /// The buses' running state and block buffers.
    bus: Buses,
    /// Meters, loudness, the EQ analyzer and feedback detection.
    metering: Metering,
    /// The insert chains' exchange with the plugin host.
    inserts: Exchange,
    /// The insert pipeline's latency line-up.
    lineup: LineUp,
    /// The desk's and its banks' rest.
    rest: Rest,
    /// Level ramps and talkback's gain.
    ramps: Ramps,
    /// Inputs routed and live, the output patch, the IEM flow, what is on air.
    patching: Patching,
    /// A round-trip test (§M.28.2), and whether its input was quiet a block.
    round_trip: RoundTrip,
    round_trip_quiet: bool,
    /// The automix, duckers and audio-follows-video (§M.12).
    auto: AutoState,
}

/// The automix's, duckers' and audio-follows-video's running state (§M.12).
#[derive(Default)]
struct AutoState {
    /// Each channel's level, power, smoothed: for the automix (30 ms) and the keys (10 ms).
    share_pow: Vec<f32>,
    key_pow: Vec<f32>,
    /// Each ducker's gain now, dB, and how long it still holds, s.
    duck_db: Vec<f32>,
    duck_hold: Vec<f32>,
    /// Each channel's audio-follows-video gain now (0–1).
    afv: Vec<f32>,
    /// Each channel's gain from all three this block, dB.
    gain_db: Vec<f32>,
    /// The block's working gains (kept, so none is allocated per block).
    gain_scratch: Vec<f32>,
}

impl AutoState {
    fn new(n: usize) -> AutoState {
        AutoState {
            share_pow: vec![0.0; n],
            key_pow: vec![0.0; n],
            duck_db: vec![0.0; DUCKERS],
            duck_hold: vec![0.0; DUCKERS],
            afv: vec![1.0; n],
            gain_db: vec![0.0; n],
            gain_scratch: Vec::new(),
        }
    }
}

impl Desk {
    /// A desk of `n` input channels with default settings, `n` desk inputs and the buses
    /// on its outputs in order.
    pub fn new(n: usize) -> Desk {
        Desk::with_io(n, n, OUTPUTS)
    }

    /// Samples a block.
    pub fn block(&self) -> usize {
        self.block
    }

    /// The rate the desk runs at (44.1, 48 or 96 kHz; `idn-node.md` §N.40): set when it
    /// is made ([`Desk::with_block_rate`]), the same for its life.
    pub fn rate(&self) -> f32 {
        self.hz as f32
    }

    /// [`Desk::rate`] in Hz.
    pub fn rate_hz(&self) -> u32 {
        self.hz
    }

    /// A desk of `n` channels, `inputs` desk inputs (the input patch chooses among them)
    /// and `outputs` desk outputs (the output patch fills them).
    pub fn with_io(n: usize, inputs: usize, outputs: usize) -> Desk {
        Desk::with_block(n, inputs, outputs, default_block())
    }

    /// [`Desk::with_io`] with `block` samples a block (one of [`BLOCKS`]; another is taken
    /// as the default), at 48 kHz.
    pub fn with_block(n: usize, inputs: usize, outputs: usize, block: usize) -> Desk {
        Desk::with_block_rate(
            n,
            inputs,
            outputs,
            block,
            idn_open_protocol::node::rate::DEFAULT,
        )
    }

    /// [`Desk::with_block`] at `hz` (one of `node::rate::RATES`; another is taken as
    /// 48 kHz), for the desk's life.
    pub fn with_block_rate(n: usize, inputs: usize, outputs: usize, block: usize, hz: u32) -> Desk {
        let block = if BLOCKS.contains(&block) {
            block
        } else {
            default_block()
        };
        let hz = valid_rate(hz);
        let rate = hz as f32;
        let settings = Settings::new(n).normalised(n, outputs);
        let mut d = Desk {
            hz,
            block,
            rest_after: (10.0 * rate) as u32 / block as u32,
            mute_rest: (0.5 * rate) as u32 / block as u32,
            inputs,
            outputs,
            chans: Channels {
                on_b: Vec::new(),
                strips: Vec::new(),
                active_buf: Vec::new(),
                post: vec![0.0; block],
                pre: Vec::new(),
                direct: Vec::new(),
                tap_in: Vec::new(),
                tap_pre_eq: Vec::new(),
                tap_post_eq: Vec::new(),
                keys: Vec::new(),
                nr_scratch: Vec::new(),
            },
            bus: Buses {
                main: BusState::new(&settings.main, 1.0, rate),
                aux: Vec::new(),
                groups: Vec::new(),
                matrix: Vec::new(),
                fx: Vec::new(),
                monitor: BusState::new(&settings.monitor, 1.0, rate),
                stream: BusState::new(&settings.stream, 1.0, rate),
                solo_heard: false,
                solo: vec![vec![0.0; block]; 2],
                buses: vec![vec![0.0; block]; OUTPUTS],
            },
            metering: Metering {
                meters: Meters::default(),
                loudness: crate::dsp::Loudness::at(hz),
                stream_loudness: crate::dsp::Loudness::at(hz),
                bus_loudness: vec![crate::dsp::Loudness::at(hz); BUS_STRIPS],
                analyze: None,
                scope: vec![0.0; SCOPE],
                scope_at: 0,
                fb_ring: vec![vec![0.0; crate::feedback::frame_len(hz)]; BUS_STRIPS],
                fb_at: vec![0; BUS_STRIPS],
                fb_written: vec![0; BUS_STRIPS],
            },
            inserts: Exchange {
                plugins: None,
                retired: None,
                chains: BTreeMap::new(),
                seq: 0,
                pre_ins_buf: Vec::new(),
                post_ins_buf: Vec::new(),
                pre_ins_spare: Vec::new(),
                outgoing: Vec::new(),
                sent_n: 0,
                next_due: None,
                sent: false,
                expect: Vec::new(),
            },
            lineup: LineUp {
                at: Vec::new(),
                prev: Vec::new(),
                delay: Vec::new(),
                dry: Vec::new(),
                group_stage: Stage::new(hz),
                bus_stage: Stage::new(hz),
                out_stage: Stage::new(hz),
                // (As many as each runs on: see `process`.)
                lag_sums: Lag::for_chans(MONITOR, hz),
                lag_groups: Lag::for_chans(2 * GROUPS, hz),
                lag_rest: Lag::for_chans(MONITOR, hz),
                lag_rest_groups: Lag::for_chans(2 * GROUPS, hz),
                lag_fx: Lag::for_chans(2 * FX, hz),
                lag_rest_fx: Lag::for_chans(2 * FX, hz),
                lag_stream_sums: Lag::for_chans(2, hz),
                lag_rest_stream: Lag::for_chans(2, hz),
            },
            rest: Rest {
                quiet_blocks: 0,
                quiet_settings: 0,
                ch_silent: Vec::new(),
                ch_muted: Vec::new(),
                resting: Vec::new(),
                rested_muted: Vec::new(),
                rest_stale: Vec::new(),
                tapped: (0, Vec::new()),
                run_buf: Vec::new(),
            },
            ramps: Ramps {
                talk: 0.0,
                ramp: 1,
                quick: 1,
                talk_taken: false,
                fade: None,
            },
            patching: Patching {
                routed: vec![true; inputs],
                played: Vec::new(),
                live: vec![true; inputs],
                settings_gen: 1,
                patch: (0, Vec::new()),
                // (Each runs every block: made here, not on the clock thread's first; room
                // for a longer delay made with the settings asking for it.)
                out_delay: vec![Delay::with_room(hz, 0); outputs],
                iem: Arc::default(),
                iem_talkback: None,
                on_air: None,
            },
            round_trip: RoundTrip::Idle,
            round_trip_quiet: false,
            auto: AutoState::new(n),
            // (After the buses' states, made from it.)
            settings: Arc::new(settings),
        };
        d.rebuild();
        d
    }

    fn rebuild(&mut self) {
        let (hz, rate) = (self.hz, self.rate());
        let s = &self.settings;
        self.chans.strips = s.channels.iter().map(|c| fresh_strip(c, hz)).collect();
        let n0 = s.channels.len();
        self.rest.ch_silent = vec![0; n0];
        self.rest.ch_muted = vec![0; n0];
        self.rest.resting = vec![false; n0];
        self.rest.rested_muted = vec![false; n0];
        self.rest.rest_stale = vec![false; n0];
        self.bus.aux = s.aux.iter().map(|b| BusState::new(b, 0.0, rate)).collect();
        self.bus.groups = s
            .groups
            .iter()
            .map(|b| BusState::new(b, 0.0, rate))
            .collect();
        self.bus.matrix = s
            .matrix
            .iter()
            .map(|b| BusState::new(b, 0.0, rate))
            .collect();
        self.bus.fx = s.fx.iter().map(|b| BusState::new(b, 0.0, rate)).collect();
        let n = s.channels.len();
        let block = self.block;
        self.chans.pre = vec![vec![0.0; block]; n];
        self.chans.on_b = vec![false; n];
        self.chans.direct = vec![vec![0.0; block]; n];
        self.chans.tap_in = vec![vec![0.0; block]; n];
        self.chans.keys = vec![vec![0.0; block]; n];
        self.chans.nr_scratch = vec![0.0; block];
        self.chans.tap_pre_eq = vec![vec![0.0; block]; n];
        self.chans.tap_post_eq = vec![vec![0.0; block]; n];
        self.lineup.at = vec![vec![0.0; block]; n];
        self.lineup.prev = vec![vec![0.0; block]; n];
        self.lineup.delay = vec![Delay::new(hz); n];
        self.lineup.dry = vec![Delay::new(hz); n];
        self.metering.meters = Meters {
            channel_in: vec![Meter::default(); n],
            channel_out: vec![Meter::default(); n],
            channel_gr: vec![(0.0, 0.0, 0.0, 0.0); n],
            outputs: vec![Meter::default(); OUTPUTS],
            channel_late: vec![0; n],
            bus_late: vec![0; BUS_STRIPS],
            bus_gr: vec![(0.0, 0.0); BUS_STRIPS],
            lufs_m: -144.0,
            lufs_s: -144.0,
            lufs_i: -144.0,
            stream_lufs: (-144.0, -144.0, -144.0),
            bus_lufs: vec![None; BUS_STRIPS],
            channel_auto: vec![0.0; n],
        };
        self.auto = AutoState::new(n);
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Starts the main mix's integrated loudness again (§M.15).
    pub fn reset_loudness(&mut self) {
        self.metering.loudness.reset_integrated();
        self.metering.meters.lufs_i = -144.0;
        self.metering.stream_loudness.reset_integrated();
        self.metering.meters.stream_lufs.2 = -144.0;
        for (l, m) in self
            .metering
            .bus_loudness
            .iter_mut()
            .zip(&mut self.metering.meters.bus_lufs)
        {
            l.reset_integrated();
            if let Some(m) = m {
                m.2 = -144.0;
            }
        }
    }

    /// What the switcher has on air (its inputs' labels), for audio follows video
    /// (§M.12); `None` while it isn't heard from: following channels then stay up.
    pub fn set_on_air(
        &mut self,
        on_air: Option<std::collections::BTreeSet<String>>,
    ) -> Option<std::collections::BTreeSet<String>> {
        std::mem::replace(&mut self.patching.on_air, on_air)
    }

    /// Desk inputs and outputs.
    pub fn io(&self) -> (usize, usize) {
        (self.inputs, self.outputs)
    }

    /// Which desk inputs sound arrives on (all, until told): a backup input takes over
    /// from a channel's first one that has none.
    pub fn set_live(&mut self, live: Vec<bool>) {
        self.patching.live = live;
        self.patching.live.resize(self.inputs, false);
    }

    /// Whether channel `i` takes its input B now.
    pub fn uses_b(&self, i: usize) -> bool {
        self.chans.on_b.get(i).copied().unwrap_or(false)
    }

    /// The channel (from 0) the EQ analyzer listens to, or none. Returns whether that
    /// changed (the scope starts empty).
    pub fn set_analyze(&mut self, ch: Option<usize>) -> bool {
        let changed = self.metering.analyze != ch;
        if changed {
            self.metering.scope.fill(0.0);
        }
        self.metering.analyze = ch;
        changed
    }

    /// The channel (from 0) the EQ analyzer listens to now.
    pub fn analyzed(&self) -> Option<usize> {
        self.metering.analyze
    }

    /// The analyzer channel's last [`SCOPE`] samples, oldest first.
    pub fn scope(&self) -> Vec<f32> {
        let mut v = self.metering.scope[self.metering.scope_at..].to_vec();
        v.extend_from_slice(&self.metering.scope[..self.metering.scope_at]);
        v
    }

    /// Feedback detection (§M.31): bus strip `k`'s samples written since it was watched
    /// (0 while it isn't).
    pub fn feedback_written(&self, k: usize) -> u64 {
        self.metering.fb_written.get(k).copied().unwrap_or(0)
    }

    /// Bus strip `k`'s last samples after its fader (its two sides' mean), oldest first,
    /// into `out` (a frame's length, [`crate::feedback::frame_len`]): copied, nothing made.
    pub fn feedback_frame(&self, k: usize, out: &mut [f32]) {
        let Some(ring) = self.metering.fb_ring.get(k) else {
            return;
        };
        let at = self.metering.fb_at[k];
        let n = ring.len();
        if out.len() != n {
            return;
        }
        out[..n - at].copy_from_slice(&ring[at..]);
        out[n - at..].copy_from_slice(&ring[..at]);
    }

    /// Bus strip `k`'s peak meter after its fader (the louder side), as a gain.
    pub fn feedback_peak(&self, k: usize) -> f32 {
        let first = bus_strip(k).1;
        let side = |j: usize| self.metering.meters.outputs.get(j).map_or(0.0, |m| m.peak);
        side(first).max(side(first + 1))
    }

    /// Bus strip `k`'s feedback notches (§M.31), by place: (Hz, depth dB), each `q` wide.
    /// They glide in and out on the clock thread.
    pub fn set_feedback_notches(
        &mut self,
        k: usize,
        targets: &[Option<(f32, f32)>; crate::feedback::MAX_NOTCHES],
        q: f32,
    ) {
        if let Some(st) = self.bus_state_mut(k) {
            st.notch.set(targets, q);
        }
    }

    /// Bus strip `k`'s feedback notches as they play now: (Hz, cut dB) by place.
    pub fn feedback_notches(&self, k: usize) -> [(f32, f32); crate::feedback::MAX_NOTCHES] {
        let st = match k {
            0 => Some(&self.bus.main),
            k if k <= AUX => self.bus.aux.get(k - 1),
            k if k <= AUX + GROUPS => self.bus.groups.get(k - 1 - AUX),
            k if k <= AUX + GROUPS + MATRIX => self.bus.matrix.get(k - 1 - AUX - GROUPS),
            k if k <= AUX + GROUPS + MATRIX + FX => self.bus.fx.get(k - 1 - AUX - GROUPS - MATRIX),
            STREAM_STRIP => Some(&self.bus.stream),
            k if k == BUS_STRIPS - 1 => Some(&self.bus.monitor),
            _ => None,
        };
        st.map_or([(0.0, 0.0); crate::feedback::MAX_NOTCHES], |st| {
            st.notch.now()
        })
    }

    /// Bus strip `k`'s processing state (the order of [`Settings::bus`]).
    fn bus_state_mut(&mut self, k: usize) -> Option<&mut BusState> {
        match k {
            0 => Some(&mut self.bus.main),
            k if k <= AUX => self.bus.aux.get_mut(k - 1),
            k if k <= AUX + GROUPS => self.bus.groups.get_mut(k - 1 - AUX),
            k if k <= AUX + GROUPS + MATRIX => self.bus.matrix.get_mut(k - 1 - AUX - GROUPS),
            k if k <= AUX + GROUPS + MATRIX + FX => {
                self.bus.fx.get_mut(k - 1 - AUX - GROUPS - MATRIX)
            }
            STREAM_STRIP => Some(&mut self.bus.stream),
            k if k == BUS_STRIPS - 1 => Some(&mut self.bus.monitor),
            _ => None,
        }
    }

    /// Which desk inputs something is routed to (all, until told).
    pub fn set_routed(&mut self, routed: Vec<bool>) {
        self.patching.routed = routed;
        self.patching.routed.resize(self.inputs, false);
    }

    /// Which desk inputs (from 0) a recording is played in place of now (none: no
    /// soundcheck). (With nothing routed to them their channels stayed parked: the
    /// soundcheck ran and nothing was heard.)
    pub fn set_played(&mut self, inputs: &[usize]) {
        let mut played = vec![false; if inputs.is_empty() { 0 } else { self.inputs }];
        for &i in inputs {
            if let Some(p) = played.get_mut(i) {
                *p = true;
            }
        }
        self.patching.played = played;
    }

    /// Whether channel `i` (from 0) is in use: its input is routed or a recording is played
    /// in its place (or, for a linked pair,
    /// either side's) and it isn't hidden. A parked channel isn't processed and sends
    /// nothing anywhere; its settings stay.
    pub fn active(&self, i: usize) -> bool {
        let s = &self.settings;
        let routed = |c: usize| {
            s.channels
                .get(c)
                .map(|ch| ch.source.unwrap_or(c + 1))
                .map(|src| src.wrapping_sub(1))
                .is_some_and(|k| {
                    let of = |v: &[bool]| v.get(k).copied().unwrap_or(false);
                    of(&self.patching.routed) || of(&self.patching.played)
                })
        };
        let l = s.lead_of(i);
        if s.channels[l].shown == Some(false) {
            return false;
        }
        // Its backup input counts too.
        let routed_b = |c: usize| {
            s.channels
                .get(c)
                .map(|ch| ch.input_b)
                .filter(|&b| b > 0)
                .and_then(|b| self.patching.routed.get(b - 1))
                .copied()
                .unwrap_or(false)
        };
        let pair = s.channels[l].link && l + 1 < s.channels.len();
        routed(l) || routed_b(l) || pair && (routed(l + 1) || routed_b(l + 1))
    }

    /// The next slow change (a snapshot's recall) ramped over `secs` (§M.28).
    pub fn next_fade(&mut self, secs: f32) {
        self.ramps.fade = Some(secs.clamp(0.0, 10.0));
    }

    /// The next slow change's ramp, if one was set and not used yet.
    #[cfg(test)]
    pub(crate) fn fade_pending(&self) -> Option<f32> {
        self.ramps.fade
    }

    /// New settings: filters retuned in place, EQ bands gliding to theirs (no click);
    /// gains ramp within a block, or over 0.2 s with `slow` (a snapshot recall).
    pub fn set(&mut self, s: Settings, slow: bool) {
        let (n, outputs) = self.shape();
        drop(self.set_normalised(s.normalised(n, outputs), slow));
    }

    /// The settings' shape, for [`Settings::normalised`] done before [`Desk::set_normalised`].
    pub fn shape(&self) -> (usize, usize) {
        (self.settings.channels.len(), self.outputs)
    }

    /// The settings as they are now, shared: cloned or serialised by the caller with the
    /// desk let go.
    pub fn settings_arc(&self) -> Arc<Settings> {
        self.settings.clone()
    }

    /// As [`Desk::set`], for settings normalised already to [`Desk::shape`] (the work of it
    /// done by the caller, with the desk let go). The settings before, to be dropped there
    /// too.
    pub fn set_normalised(&mut self, s: Settings, slow: bool) -> Arc<Settings> {
        self.set_normalised_with(s, slow, Prepared::default())
            .settings
    }

    /// The channels whose noise suppression `s` turns on and that have none made: made by
    /// the caller with the desk let go ([`Desk::set_normalised_with`]).
    pub fn denoisers_needed(&self, s: &Settings) -> Vec<usize> {
        (0..self.chans.strips.len().min(s.channels.len()))
            .filter(|&i| s.channels[s.lead_of(i)].denoise && self.chans.strips[i].denoise.is_none())
            .collect()
    }

    /// The FX buses whose effect `s` changes to another kind: their units made by the
    /// caller with the desk let go ([`Prepared::make`]).
    pub fn fx_needed(&self, s: &Settings) -> Vec<usize> {
        (0..self.bus.fx.len().min(s.fx.len()))
            .filter(|&k| self.bus.fx[k].fx.needs(&s.fx[k].effect))
            .collect()
    }

    /// [`Desk::set_normalised`] with what could be made with the desk let go made already
    /// (suppressors made under the desk's lock, a snapshot turning it on for
    /// 16 channels at 96 kHz held the clock thread 10–20 ms; effect units, the
    /// output patch and the IEM lanes too). What it replaced comes back, for the caller to
    /// free with the desk let go.
    pub fn set_normalised_with(&mut self, s: Settings, slow: bool, made: Prepared) -> Replaced {
        let Prepared {
            denoise: made_nr,
            fx: mut made_fx,
            patch: made_patch,
            iem: made_iem,
        } = made;
        let (hz, rate) = (self.hz, self.rate());
        for (i, d) in made_nr {
            if let Some(st) = self.chans.strips.get_mut(i)
                && st.denoise.is_none()
            {
                st.denoise = Some(d);
            }
        }
        // A linked pair's filters are its first channel's, as the rest of its strip (each
        // side took its own: an 80 Hz cut set on the pair filtered one side; a bug
        // round).
        for (i, st) in self
            .chans
            .strips
            .iter_mut()
            .enumerate()
            .take(s.channels.len())
        {
            let c = &s.channels[s.lead_of(i)];
            // Its noise suppression made here, not on the clock thread (at
            // 44.1 and 96 kHz it makes two resamplers); mostly made already.
            if c.denoise && st.denoise.is_none() {
                st.denoise = Some(denoiser(i, hz));
                // Its delay at this rate measured here too, once (the clock thread's
                // first ask measured it there, with a converter made for it).
                let _ = denoise_wait(hz);
            }
            st.hpf.tune(Shape::HighPass, rate, c.hpf, c.hpf_slope);
            st.lpf.tune(Shape::LowPass, rate, c.lpf, c.lpf_slope);
            // Room in its delay lines for what the settings ask, made here (the clock
            // thread grew them as it came to them).
            st.delay.reserve(strip_delay_room(c, hz));
            if c.denoise {
                st.nr_dry.reserve(idn_dsp::denoise::latency(hz));
            }
        }
        for (d, &ms) in self.patching.out_delay.iter_mut().zip(&s.output_delay) {
            d.reserve((ms * rate / 1000.0).round() as usize);
        }
        // (EQ changes glide there in the blocks that follow: see `glide`.)
        if slow {
            // 0.2 s at any block size (100 blocks was 67 ms at 32 samples, 0.53 s at 256),
            // or a recall's own fade (§M.28).
            let secs = f64::from(self.ramps.fade.take().unwrap_or(0.2));
            self.ramps.ramp = ((secs * f64::from(hz)) as usize / self.block).max(1);
            // (Every level follows a new fade.)
            self.take_levels(None);
        } else {
            // Any change over about 2 ms at the least: 3 blocks at 32, 2 at 64, 1 from 128.
            let short = dsp::ramp_samples(hz).div_ceil(self.block);
            if self.ramps.ramp > short {
                // A recall's fade runs (§M.28): the levels this change moves go over the
                // short ramp, the rest keep fading (a mute took the rest of a 10 s fade,
                // the feedback with it).
                self.take_levels(Some(&s));
            }
            self.ramps.ramp = self.ramps.ramp.max(short);
            self.ramps.quick = self.ramps.quick.max(short);
        }
        // Effects of a new kind made here, not on the clock thread; made ahead by
        // the caller where it could, the units they replace handed back.
        for (k, (st, f)) in self.bus.fx.iter_mut().zip(&s.fx).enumerate() {
            let ahead = made_fx.iter_mut().find(|(i, _)| *i == k).map(|(_, m)| m);
            st.fx.prepare_with(&f.effect, rate, ahead);
        }
        self.patching.settings_gen += 1;
        // The IEM flow's channels (§M.26), each linked pair's two sides.
        let (iem, talkback) = match made_iem {
            Some(m) => m,
            None => (
                Arc::new(crate::iem::marked(&s)),
                crate::iem::talkback_lane(&s),
            ),
        };
        // (The list not taken, new or old, goes back to be freed.)
        let old_iem = if *self.patching.iem != *iem {
            std::mem::replace(&mut self.patching.iem, iem)
        } else {
            iem
        };
        self.patching.iem_talkback = talkback;
        // The output patch read here, with the desk's lock (not on the clock thread, where
        // it was parsed into a new list after every change); read by
        // the caller with the desk let go where it could.
        let patch = match made_patch {
            Some(p) if p.len() == self.outputs => p,
            _ => patch_of(&s, self.outputs),
        };
        let old_patch = std::mem::replace(
            &mut self.patching.patch,
            (self.patching.settings_gen, patch),
        )
        .1;
        Replaced {
            settings: std::mem::replace(&mut self.settings, Arc::new(s)),
            _rest: (made_fx, old_patch, old_iem),
        }
    }

    /// The strips (and talkback) whose levels a change to `new` moves, from the settings
    /// now, marked to reach them over the short ramp while a recall's fade runs; `None`:
    /// none (a new fade). Off the clock thread, nothing made or freed.
    fn take_levels(&mut self, new: Option<&Settings>) {
        let Some(new) = new else {
            for st in &mut self.chans.strips {
                st.taken = false;
            }
            for b in [
                &mut self.bus.main,
                &mut self.bus.stream,
                &mut self.bus.monitor,
            ]
            .into_iter()
            .chain(&mut self.bus.aux)
            .chain(&mut self.bus.groups)
            .chain(&mut self.bus.matrix)
            .chain(&mut self.bus.fx)
            {
                b.taken = false;
            }
            self.ramps.talk_taken = false;
            return;
        };
        let old = self.settings.clone();
        // (A DCA's or a mute group's change reaches every channel in it.)
        let all = old.dca != new.dca || old.mute_groups != new.mute_groups;
        let moved = |i: usize| match (old.channels.get(i), new.channels.get(i)) {
            (Some(a), Some(b)) => channel_levels_moved(a, b),
            _ => true,
        };
        for (i, st) in self.chans.strips.iter_mut().enumerate() {
            st.taken |= all || moved(i) || moved(new.lead_of(i));
        }
        let talkback = old.talkback != new.talkback;
        self.ramps.talk_taken |= talkback;
        // (Talkback dims the main bus too.)
        self.bus.main.taken |= talkback || bus_levels_moved(&old.main, &new.main);
        self.bus.stream.taken |= bus_levels_moved(&old.stream, &new.stream);
        self.bus.monitor.taken |= bus_levels_moved(&old.monitor, &new.monitor);
        for (states, (a, b)) in [
            (&mut self.bus.aux, (&old.aux, &new.aux)),
            (&mut self.bus.groups, (&old.groups, &new.groups)),
            (&mut self.bus.matrix, (&old.matrix, &new.matrix)),
            (&mut self.bus.fx, (&old.fx, &new.fx)),
        ] {
            for (st, (a, b)) in states.iter_mut().zip(a.iter().zip(b)) {
                st.taken |= bus_levels_moved(a, b);
            }
        }
    }

    /// Where insert chains' blocks go, and the chains built there now (chain number →
    /// its latency in samples). Strips without a chain pass on unchanged, delayed to line
    /// up with the others. The host it had (and one the clock thread handed back, see
    /// [`Desk::give_back`]) come back, for the caller to drop with the desk let go: a
    /// host's last drop stops its process.
    pub fn set_plugins(
        &mut self,
        plugins: Option<Arc<dyn Inserts>>,
        chains: BTreeMap<u32, u32>,
    ) -> OldHosts {
        let old = std::mem::replace(&mut self.inserts.plugins, plugins);
        self.inserts.chains = if self.inserts.plugins.is_some() {
            bounded_latency(chains, self.hz)
        } else {
            BTreeMap::new()
        };
        self.make_room_for_chains();
        OldHosts {
            _old: old,
            _retired: self.inserts.retired.take(),
        }
    }

    /// When the block after this one is due, as the desk's clock runs (`None`: no clock runs
    /// it, as in an export): how long this one's plugin results are waited for.
    pub fn next_due(&mut self, at: Option<Instant>) {
        self.inserts.next_due = at;
    }

    /// What the next block waits for from the plugin host, if anything (the last block's
    /// results): waited for by the clock thread with the desk let go ([`PluginAsk::wait`]),
    /// then handed to [`Desk::process_fetched`].
    pub fn plugin_ask(&self) -> Option<PluginAsk> {
        let host = self
            .inserts
            .plugins
            .as_ref()
            .filter(|_| self.inserts.sent && !self.inserts.chains.is_empty())?;
        Some(PluginAsk {
            host: host.clone(),
            seq: self.inserts.seq.checked_sub(1)?,
            wait: plugin_wait(self.block, self.hz),
        })
    }

    /// The number the next block has with the plugin host.
    #[cfg(test)]
    pub(crate) fn next_block(&self) -> u64 {
        self.inserts.seq
    }

    /// The first chain of the last block sent that has no result in `fetched`, waited for
    /// ([`PluginAsk::wait`]): its strip would go on without its plugins for that block.
    pub fn unanswered(&self, fetched: &Fetched) -> Option<u32> {
        let came = |id: u32| {
            let mut all = fetched.results.iter().flatten();
            all.any(|r| r.chain == id && r.frames as usize == self.block)
        };
        let x = &self.inserts;
        let sent = x.outgoing.get(..x.sent_n).unwrap_or_default();
        // (Not one taken off the desk since.)
        sent.iter()
            .map(|c| c.chain)
            .find(|id| x.chains.contains_key(id) && !came(*id))
    }

    /// The host [`PluginAsk::wait`] waited on, handed back under the desk's lock: kept
    /// when the desk let go of it meanwhile (a plugin change), so its last drop (which
    /// stops its process) is never on the clock thread; the next [`Desk::set_plugins`]
    /// hands it to the control side. Still the desk's: only a count goes down here.
    pub fn give_back(&mut self, host: Arc<dyn Inserts>) {
        let current = self
            .inserts
            .plugins
            .as_ref()
            .is_some_and(|p| host_key(p) == host_key(&host));
        if !current && self.inserts.retired.is_none() {
            self.inserts.retired = Some(host);
        }
    }

    /// The chains' latency changed (a parameter); where blocks go stays.
    pub fn set_chains(&mut self, chains: BTreeMap<u32, u32>) {
        if self.inserts.plugins.is_some() {
            self.inserts.chains = bounded_latency(chains, self.hz);
            self.make_room_for_chains();
        }
    }

    /// The line-up delays' room and the bus stages' buffers for the chains now, made here
    /// with the chains set (the clock thread made them, and grew them, as it came to
    /// them). As much as each will delay by, no more.
    fn make_room_for_chains(&mut self) {
        let block = self.block;
        // The channels' stage: each its chain's latency, or the rest of the longest.
        if let Some(&longest) = self
            .inserts
            .chains
            .range(0..MAIN_CHAIN)
            .map(|(_, l)| l)
            .max()
        {
            for d in self.lineup.delay.iter_mut().chain(&mut self.lineup.dry) {
                d.reserve(longest as usize);
            }
        } else {
            // No channel has plugins now: its delay lines stop here, and start silent when
            // plugins come back (they replayed the sound from when they last ran).
            for d in self.lineup.delay.iter_mut().chain(&mut self.lineup.dry) {
                d.restart();
            }
        }
        // The bus stages, and the buses lagged to line up with each; a stage with no
        // plugins now set to start afresh, as the channels'.
        let (groups, mains, last) = stage_strips();
        if let Some(longest) = stage_longest(&groups, &self.inserts.chains).map(|l| l as usize) {
            stage_room(&mut self.lineup.group_stage, groups.len(), block, longest);
            let lag = block + longest;
            self.lineup.lag_sums.reserve(lag);
            self.lineup.lag_stream_sums.reserve(lag);
        } else {
            stage_rest(&mut self.lineup.group_stage);
        }
        if let Some(longest) = stage_longest(&mains, &self.inserts.chains).map(|l| l as usize) {
            stage_room(&mut self.lineup.bus_stage, mains.len(), block, longest);
            let lag = block + longest;
            self.lineup.lag_groups.reserve(lag);
            self.lineup.lag_fx.reserve(lag);
        } else {
            stage_rest(&mut self.lineup.bus_stage);
        }
        if let Some(longest) = stage_longest(&last, &self.inserts.chains).map(|l| l as usize) {
            stage_room(&mut self.lineup.out_stage, last.len(), block, longest);
            let lag = block + longest;
            for l in [
                &mut self.lineup.lag_rest,
                &mut self.lineup.lag_rest_groups,
                &mut self.lineup.lag_rest_fx,
                &mut self.lineup.lag_rest_stream,
            ] {
                l.reserve(lag);
            }
        } else {
            stage_rest(&mut self.lineup.out_stage);
        }
        // A block's buffer for each chain to the plugins, and room in the list of those
        // expected back (the clock thread made and grew them at a chain's first block; bug
        // run 2026-12).
        let chains = self.inserts.chains.len();
        while self.inserts.outgoing.len() < chains {
            self.inserts.outgoing.push(ChainAudio {
                chain: 0,
                channels: 0,
                frames: 0,
                data: Vec::with_capacity(2 * block),
            });
        }
        self.inserts
            .expect
            .reserve(chains.saturating_sub(self.inserts.expect.len()));
    }

    /// A stage's latency now, in samples: a block and its longest chain, while it has any.
    fn stage_latency(&self, r: std::ops::Range<u32>) -> usize {
        // (Nothing collected: read under the desk's lock, which the clock thread takes.)
        self.inserts
            .chains
            .range(r)
            .map(|(_, &l)| l)
            .max()
            .map_or(0, |l| self.block + l as usize)
    }

    /// A round-trip test is waiting to send or listening.
    pub fn round_trip_active(&self) -> bool {
        matches!(
            self.round_trip,
            RoundTrip::Asked { .. } | RoundTrip::Sent { .. }
        )
    }

    /// The latency the insert chains add now, in samples (for each stage that has any
    /// plugins, a block and its longest chain: channels, groups, main and aux, matrix and
    /// headphones).
    pub fn plugin_latency(&self) -> u32 {
        (self.stage_latency(0..MAIN_CHAIN)
            + self.stage_latency(GROUP_CHAIN..MATRIX_CHAIN)
            + self.stage_latency(MAIN_CHAIN..GROUP_CHAIN)
            + self.stage_latency(MATRIX_CHAIN..u32::MAX)) as u32
    }

    /// How much later than its input an export's sound comes out now, in samples: a
    /// channel's ([`Desk::export_stem`]) and a bus's ([`Desk::export_bus`]; every bus
    /// alike). The noise suppression's line-up while a channel runs it, then the stages
    /// of plugins it has been through. As of the last block.
    pub fn export_latency(&self) -> (usize, usize) {
        let s = &self.settings;
        let suppressed = if any_denoise(s, |i| self.active(i)) {
            idn_dsp::denoise::latency(self.hz)
        } else {
            0
        };
        (
            suppressed + self.stage_latency(0..MAIN_CHAIN),
            suppressed + self.plugin_latency() as usize,
        )
    }

    pub fn meters(&self) -> &Meters {
        &self.metering.meters
    }

    /// The channels in the IEM flow (§M.26), from 0, in order.
    pub fn iem_channels(&self) -> Arc<Vec<usize>> {
        self.patching.iem.clone()
    }

    /// The last block for an export (§M.33): bus channel `j` (the output patch's `bus:J`
    /// numbers, from 0: main L/R are 0 and 1, aux `k`'s 2k and 2k + 1), or `None` past
    /// the last.
    pub fn export_bus(&self, j: usize) -> Option<&[f32]> {
        self.bus.buses.get(j).map(|b| &b[..self.block.min(b.len())])
    }

    /// The last block of channel `i` (from 0) after its processing, fader and mute, for
    /// an export's stems; `None` for a channel parked or not run this block (a desk at
    /// rest: every input silent for a while), whose buffer may hold an older block.
    pub fn export_stem(&self, i: usize) -> Option<&[f32]> {
        let resting = self.rest.quiet_blocks >= self.rest_after;
        self.chans
            .direct
            .get(i)
            .filter(|_| !resting && self.active(i))
            .map(|b| &b[..self.block.min(b.len())])
    }

    /// How many channels the IEM flow has now.
    pub fn iem_len(&self) -> usize {
        self.patching.iem.len()
    }

    /// The last block's IEM channels (§M.26): each after its processing and inserts,
    /// before its fader, mute and automix (the talkback's tap), into `out` (one buffer a
    /// channel, kept between calls). Which channels they are.
    pub fn iem_tap(&self, out: &mut Vec<Vec<f32>>) -> Arc<Vec<usize>> {
        out.resize_with(self.patching.iem.len(), Vec::new);
        // At rest (every input silent for 10 s) the chains didn't run: silence.
        let resting = self.rest.quiet_blocks >= self.rest_after;
        // The talkback microphone's lane (§M.28): silent while talkback is off.
        let quiet_tb = self
            .patching
            .iem_talkback
            .filter(|_| !self.settings.talkback.on);
        for (o, &i) in out.iter_mut().zip(self.patching.iem.iter()) {
            o.clear();
            if quiet_tb == Some(i) {
                o.resize(self.block, 0.0);
                continue;
            }
            match self.chans.pre.get(i) {
                // A channel parked or never run this block: its buffer may hold an old
                // block (silence instead).
                Some(p) if !resting && self.active(i) => o.extend_from_slice(p),
                _ => o.resize(self.block, 0.0),
            }
        }
        self.patching.iem.clone()
    }
}

/// Whether any channel in use (`active`) runs its noise suppression: every other then
/// waits for it, so all stay in line.
fn any_denoise(s: &Settings, active: impl Fn(usize) -> bool) -> bool {
    (0..s.channels.len()).any(|i| active(i) && s.channels[s.lead_of(i)].denoise)
}

/// What a desk output carries (the output patch's text, [`Settings::outputs`], parsed).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Tap {
    None,
    Bus(usize),
    Pre(usize),
    Input(usize),
    PreEq(usize),
    PostEq(usize),
    Post(usize),
    In(usize),
}

/// The output patch read: what each of `outputs` desk outputs carries.
fn patch_of(s: &Settings, outputs: usize) -> Vec<Tap> {
    (0..outputs)
        .map(|o| Tap::parse(s.outputs.get(o).map_or("", String::as_str)))
        .collect()
}

impl Tap {
    fn parse(p: &str) -> Tap {
        let Some((kind, v)) = p.split_once(':') else {
            return Tap::None;
        };
        let Ok(n) = v.parse::<usize>() else {
            return Tap::None;
        };
        match kind {
            // `bus:J`: bus channel J (from 0, [`OUTPUTS`] of them).
            "bus" if n < OUTPUTS => Tap::Bus(n),
            "bus" => Tap::None,
            "pre" => Tap::Pre(n),
            "input" => Tap::Input(n),
            "preeq" => Tap::PreEq(n),
            "posteq" => Tap::PostEq(n),
            "post" => Tap::Post(n),
            "in" => Tap::In(n),
            _ => Tap::None,
        }
    }
}

#[cfg(test)]
mod tests;
