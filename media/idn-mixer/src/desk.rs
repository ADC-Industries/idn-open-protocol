//! The desk itself (spec/extensions/idn-mixer.md §M.2): settings and processing, block by
//! block, with no network in it, so it can be tested and embedded on its own.

use crate::dsp::{DeEss, Dynamics, Filter, KeyFilter, Meter, Shape, SlopeFilter, db};
use idn_iem::levels::pan_law;
use idn_plugin_host::protocol::ChainAudio;
use idn_sound::delay::NetWait;
use idn_sound::safety::Safety;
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
pub use roundtrip::{NoRoundTrip, RoundTrip, roundtrip_give_up_s};
pub use types::*;

mod banks;
mod change;
mod delay;
mod dynamics;
mod events;
mod glide;
mod inserts;
mod last;
mod mix;
mod parts;
mod processing;
mod rings;
mod said;
mod seen;
mod sleep;
mod start;
mod strip;
mod suppress;
mod taps;
pub use change::{Needed, Prepared, Replaced};
pub use events::{EVENTS, Later, Room, Timeline};
use glide::{Glide, Level};
pub use inserts::{Inserts, OldHosts, PluginAsk};
use inserts::{host_key, plugin_wait, results_within};
use parts::*;
pub use rings::Rings;
pub use said::Said;
pub use seen::Seen;
pub use sleep::Sleepers;
use strip::{channel_fade, fresh_strip, strip_delay};
use suppress::{DenoiserNeed, MadeDenoiser, Suppress, Want, bus_suppress};
pub use suppress::{
    LearnRoom, LearnStrip, bus_denoise_latency, channels_denoise_latency, denoise_latency,
};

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

/// Samples the EQ analyzer looks at (170 ms at 48 kHz).
pub const SCOPE: usize = 8192;
/// Channels the EQ analyzer listens to at once; one more takes the place of the one asked
/// for longest ago.
pub const ANALYZERS: usize = 4;
/// How long the EQ analyzer listens to a channel nobody asks for, in seconds of the desk's
/// sound.
pub const ANALYZER_KEEP_S: f32 = 5.0;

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
    /// Its noise suppression, and the delay that keeps it in line with the channels that
    /// have theirs on.
    nr: Suppress,
    /// Its gains as they play now: main L, main R, each aux's two, each group's two, each
    /// FX bus's two, the stream bus's two; the ways of those going to another; and whether
    /// any is.
    gains: Vec<f32>,
    ways: Vec<Glide>,
    moving: bool,
    /// Samples left of its fade-in after it starts (a routed input, a channel put on the
    /// desk): it can come on up to a routing check after its sound began, at full level.
    fade_in: u32,
    /// The trim (with its polarity), on its way to the settings (a step was a click).
    trim: Level,
    /// The gate's, compressor's and limiter's share of the signal: 1 on, 0 off,
    /// faded between.
    dyn_mix: [f32; 3],
    /// Its post-fader gain.
    post: Level,
}

/// The processing state of a bus (two sides).
#[derive(Clone)]
struct BusState {
    eq: [[Filter; EQ_BANDS]; 2],
    /// The bands as the filters play them now, gliding to the settings (see [`glide`]).
    eq_now: [Band; EQ_BANDS],
    comp: Dynamics,
    lim: Dynamics,
    gain: Level,
    /// The main's dim gain and mono amount (0 stereo, 1 mono), on their way to the settings
    /// (a 20 dB step on air clicked).
    dim: Level,
    mono: Level,
    /// A group's or an FX return's share into the main bus: 1 in, 0 not.
    into_main: Level,
    /// A matrix mix's sources' gains; an FX return's into the aux buses.
    src_gain: [Level; MATRIX_SOURCES],
    /// The compressor's and limiter's share.
    dyn_mix: [f32; 2],
    /// Its two sides' noise suppression.
    nr: [Suppress; 2],
    /// Its built-in effect and graphic EQ (§M.14).
    fx: crate::fx::FxState,
    geq: crate::fx::GeqState,
    /// Its feedback notches (§M.31), apart from its EQ.
    notch: crate::feedback::NotchBank,
    /// The desk's rate, Hz: what its filters and dynamics are tuned for.
    rate: f32,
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
    /// Per bus channel: its way to the dry sound and back when a block is late.
    wet: Vec<Wet>,
}

/// A chain's sound in place of the dry one, and the way between them with no step when a
/// block of it comes late (each switch was one, of several dB with a plugin that changes
/// the level: a click). Late, there is no more of the chain's sound to fade out: what it had
/// over the dry sound at its last sample goes down to nothing instead. Back in time, it
/// fades in over the dry sound, which is as late as it is ([`LineUp::dry`]). In time
/// always, its sound is passed as it is.
#[derive(Clone, Copy, Default)]
struct Wet {
    /// The last block was late.
    late: bool,
    /// What was heard over the dry sound at the last sample.
    over: f32,
    /// What goes down to nothing since the chain was late, and the samples left of that.
    carried: f32,
    carry: usize,
    /// Samples left until the chain's sound is back in full.
    back: usize,
}

/// Delays a set of channels by a stage's latency, to stay in line with it.
struct Lag {
    /// The desk's rate, Hz (its delay lines').
    hz: u32,
    lines: Vec<Delay>,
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
    /// Behind an Arc, never changed in place: readers share it.
    settings: Arc<Settings>,
    /// The settings, sizes, plugin latency and meters for those that only read them,
    /// without the desk's lock: brought up to date here, in the call that changes each.
    said: Arc<Said>,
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
    /// Talkback's gain, and a recall's fade to come.
    ramps: Ramps,
    /// The desk's place on its sample timeline, and the changes waiting on it.
    events: events::Events,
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

impl Desk {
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

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The desk's settings, sizes, plugin latency and meters to read without the desk:
    /// one for the desk's life, kept up to date by the desk (each block, for the meters).
    pub fn said(&self) -> Arc<Said> {
        self.said.clone()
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
        self.said.put_meters(&self.metering.meters);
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

    /// Bus strip `k`'s processing state (the order of [`Settings::bus`]).
    fn bus_state(&self, k: usize) -> Option<&BusState> {
        match k {
            0 => Some(&self.bus.main),
            k if k <= AUX => self.bus.aux.get(k - 1),
            k if k <= AUX + GROUPS => self.bus.groups.get(k - 1 - AUX),
            k if k <= AUX + GROUPS + MATRIX => self.bus.matrix.get(k - 1 - AUX - GROUPS),
            k if k <= AUX + GROUPS + MATRIX + FX => self.bus.fx.get(k - 1 - AUX - GROUPS - MATRIX),
            STREAM_STRIP => Some(&self.bus.stream),
            k if k == BUS_STRIPS - 1 => Some(&self.bus.monitor),
            _ => None,
        }
    }

    /// [`Desk::bus_state`], to change.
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

    /// [`Desk::set_routed`] and [`Desk::set_live`] (`None`: left as it is), the lists they
    /// replace left in their places: freed by the caller, not here. (Lists as long as the
    /// desk has inputs take no memory here.)
    pub fn swap_routed(&mut self, routed: &mut Option<Vec<bool>>, live: &mut Option<Vec<bool>>) {
        if let Some(routed) = routed {
            routed.resize(self.inputs, false);
            std::mem::swap(&mut self.patching.routed, routed);
        }
        if let Some(live) = live {
            live.resize(self.inputs, false);
            std::mem::swap(&mut self.patching.live, live);
        }
    }

    /// Whether each channel is in use ([`Desk::active`]), into a list made before.
    pub fn active_into(&self, active: &mut Vec<bool>) {
        active.clear();
        active.extend((0..self.settings.channels.len()).map(|i| self.active(i)));
    }

    /// Which desk inputs (from 0) a recording is played in place of now (none: no
    /// soundcheck). (With nothing routed to them their channels stayed parked: the
    /// soundcheck ran and nothing was heard.)
    pub fn set_played(&mut self, inputs: &[usize]) {
        self.swap_played(&mut inputs_marked(inputs, self.inputs));
    }

    /// [`Desk::set_played`] by a list made before ([`inputs_marked`]), the one it replaces
    /// left in its place: freed by the caller, not here.
    pub fn swap_played(&mut self, played: &mut Vec<bool>) {
        std::mem::swap(&mut self.patching.played, played);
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
        // (Settings with fewer channels than the desk was made for: none there.)
        let Some(lead) = s.channels.get(l) else {
            return false;
        };
        if lead.shown == Some(false) {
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
        let pair = lead.link && l + 1 < s.channels.len();
        routed(l) || routed_b(l) || pair && (routed(l + 1) || routed_b(l + 1))
    }

    /// A round-trip test is waiting to send or listening.
    pub fn round_trip_active(&self) -> bool {
        matches!(
            self.round_trip,
            RoundTrip::Asked { .. } | RoundTrip::Sent { .. }
        )
    }

    pub fn meters(&self) -> &Meters {
        &self.metering.meters
    }
}

/// `inputs` (from 0) marked in a list of a desk's `of` inputs, for [`Desk::swap_played`]
/// (empty for none).
pub fn inputs_marked(inputs: &[usize], of: usize) -> Vec<bool> {
    let mut marked = vec![false; if inputs.is_empty() { 0 } else { of }];
    for &i in inputs {
        if let Some(m) = marked.get_mut(i) {
            *m = true;
        }
    }
    marked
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
