//! The desk's parts: its running state and buffers, grouped by what they serve, each
//! held in the desk by value.

use super::*;

/// Each channel's running state and block buffers.
pub(super) struct Channels {
    /// Each channel's input B in use (last block).
    pub(super) on_b: Vec<bool>,
    pub(super) strips: Vec<Strip>,
    /// Which channels run this block: kept between blocks (no allocation per block).
    pub(super) active_buf: Vec<bool>,
    // Work buffers, kept to avoid allocating per block.
    pub(super) post: Vec<f32>,
    /// Each channel after the inserts (before its fader), and after its fader (direct out).
    pub(super) pre: Vec<Vec<f32>>,
    pub(super) direct: Vec<Vec<f32>>,
    /// Each channel's tap points for direct outs (§M.11): its input as it came, before its
    /// EQ (after trim, delay, filters, gate), after its EQ (before the compressor).
    pub(super) tap_in: Vec<Vec<f32>>,
    pub(super) tap_pre_eq: Vec<Vec<f32>>,
    pub(super) tap_post_eq: Vec<Vec<f32>>,
    /// The channels another's gate or compressor is keyed from (§M.28): their sound
    /// before processing, this block (only theirs is copied).
    pub(super) keys: Vec<Vec<f32>>,
    /// Room for a channel's or a bus's noise suppression to work in, two blocks.
    pub(super) nr_room: [Vec<f32>; 2],
}

/// The buses' running state and block buffers.
pub(super) struct Buses {
    pub(super) main: BusState,
    pub(super) aux: Vec<BusState>,
    pub(super) groups: Vec<BusState>,
    pub(super) matrix: Vec<BusState>,
    pub(super) fx: Vec<BusState>,
    pub(super) monitor: BusState,
    pub(super) stream: BusState,
    /// A soloed channel was mixed this block (the headphones then carry the solo).
    pub(super) solo_heard: bool,
    /// Soloed channels, for the headphones.
    pub(super) solo: Vec<Vec<f32>>,
    pub(super) buses: Vec<Vec<f32>>,
}

/// Meters, loudness, the EQ analyzer's samples and the feedback rings.
pub(super) struct Metering {
    pub(super) meters: Meters,
    /// The main bus's loudness (EBU R128, §M.11), and the stream bus's.
    pub(super) loudness: crate::dsp::Loudness,
    pub(super) stream_loudness: crate::dsp::Loudness,
    /// The other bus strips' loudness, by strip, run where a bus's `loudness` is on (made
    /// for all at the start: nothing is allocated when one is turned on).
    pub(super) bus_loudness: Vec<crate::dsp::Loudness>,
    /// The channels the EQ analyzer listens to.
    pub(super) analyzers: Analyzers,
    /// Feedback detection (§M.31): per bus strip, its sound after its fader (its two
    /// sides' mean) as last heard, a ring of a frame's length (made with the desk:
    /// nothing is made on the clock thread), where the next sample goes, and the samples
    /// written since it was last watched.
    pub(super) fb_ring: Vec<Vec<f32>>,
    pub(super) fb_at: Vec<usize>,
    pub(super) fb_written: Vec<u64>,
}

/// The channels the EQ analyzer listens to, each with its own last samples (one for the
/// whole desk made two panels on different channels take it from each other). Its places
/// are made with the desk: nothing is made or freed on the clock thread.
pub(super) struct Analyzers {
    places: Vec<Analyzer>,
    /// Counts the times a channel was asked for: which was asked for longest ago.
    asks: u64,
    /// How long a channel nobody asks for is kept, in samples.
    keep: usize,
}

/// One place of [`Analyzers`].
struct Analyzer {
    /// The channel (from 0); none: a free place.
    channel: Option<usize>,
    /// Its last [`SCOPE`] processed samples (a ring), and where the next one goes.
    scope: Vec<f32>,
    at: usize,
    /// The number of the last ask for it, and the samples the desk ran since.
    asked: u64,
    unasked: usize,
}

impl Analyzers {
    pub(super) fn new(rate: f32) -> Analyzers {
        let place = || Analyzer {
            channel: None,
            scope: vec![0.0; SCOPE],
            at: 0,
            asked: 0,
            unasked: 0,
        };
        Analyzers {
            places: (0..ANALYZERS).map(|_| place()).collect(),
            asks: 0,
            keep: (ANALYZER_KEEP_S * rate) as usize,
        }
    }

    /// Channel `ch` asked for. Returns whether it joined now, its scope empty: in a free
    /// place, else in that of the channel asked for longest ago.
    pub(super) fn ask(&mut self, ch: usize) -> bool {
        self.asks += 1;
        let asked = self.asks;
        if let Some(a) = self.places.iter_mut().find(|a| a.channel == Some(ch)) {
            (a.asked, a.unasked) = (asked, 0);
            return false;
        }
        let place = self
            .places
            .iter_mut()
            .min_by_key(|a| (a.channel.is_some(), a.asked));
        if let Some(a) = place {
            a.channel = Some(ch);
            a.scope.fill(0.0);
            (a.at, a.asked, a.unasked) = (0, asked, 0);
        }
        true
    }

    /// Listens to no channel. Returns whether it listened to any.
    pub(super) fn stop(&mut self) -> bool {
        let mut any = false;
        for a in &mut self.places {
            any |= a.channel.take().is_some();
        }
        any
    }

    /// Whether channel `ch` is listened to.
    pub(super) fn listens(&self, ch: usize) -> bool {
        self.places.iter().any(|a| a.channel == Some(ch))
    }

    /// Channel `ch`'s last [`SCOPE`] samples, oldest first, into `out`; `false` while it
    /// isn't listened to.
    pub(super) fn scope_into(&self, ch: usize, out: &mut Vec<f32>) -> bool {
        out.clear();
        let Some(a) = self.places.iter().find(|a| a.channel == Some(ch)) else {
            return false;
        };
        out.extend_from_slice(&a.scope[a.at..]);
        out.extend_from_slice(&a.scope[..a.at]);
        true
    }

    /// Channel `ch`'s processed block, kept if it is listened to.
    #[inline]
    pub(super) fn take(&mut self, ch: usize, x: &[f32]) {
        if let Some(a) = self.places.iter_mut().find(|a| a.channel == Some(ch)) {
            for &v in x {
                a.scope[a.at] = v;
                a.at = (a.at + 1) % SCOPE;
            }
        }
    }

    /// `block` samples have passed: a channel not asked for in [`ANALYZER_KEEP_S`] is let
    /// go (its bank can then rest).
    pub(super) fn pass(&mut self, block: usize) {
        for a in &mut self.places {
            if a.channel.is_some() {
                a.unasked += block;
                if a.unasked >= self.keep {
                    a.channel = None;
                }
            }
        }
    }
}

/// The exchange with the plugin host: the chains, and the blocks sent and expected.
pub(super) struct Exchange {
    // Insert chains (§M.6): where blocks go, the chains built there (by number, with
    // their latency in samples), and the pipeline's state.
    pub(super) plugins: Option<Arc<dyn Inserts>>,
    /// A host the clock thread waited on while a plugin change let go of it: kept until
    /// the next [`Desk::set_plugins`] hands it to the control side ([`Desk::give_back`]).
    pub(super) retired: Option<Arc<dyn Inserts>>,
    pub(super) chains: BTreeMap<u32, u32>,
    pub(super) seq: u64,
    /// The channels whose inserts come first this block, and the rest (§M.28); the
    /// block before's list, kept as room for the next (no allocation per block).
    pub(super) pre_ins_buf: Vec<bool>,
    pub(super) post_ins_buf: Vec<bool>,
    pub(super) pre_ins_spare: Vec<bool>,
    /// The chains' blocks to the plugins: their buffers kept between blocks.
    pub(super) outgoing: Vec<ChainAudio>,
    /// How many of them the last block sent (none when it wasn't sent).
    pub(super) sent_n: usize,
    /// When the next block is due ([`Desk::next_due`]).
    pub(super) next_due: Option<std::time::Instant>,
    /// Whether the last block was sent, and the chains it held.
    pub(super) sent: bool,
    pub(super) expect: Vec<u32>,
    /// The chains that may sleep while their strip is silent.
    pub(super) sleep: sleep::Sleep,
}

/// The insert pipeline's line-up: the channels' and the bus stages' latency
/// compensation, and the delays that keep the rest in line with them.
pub(super) struct LineUp {
    /// Each channel's signal at the insert point, this block and the last (the last is
    /// what goes on dry), and its latency compensation.
    pub(super) at: Vec<Vec<f32>>,
    pub(super) prev: Vec<Vec<f32>>,
    pub(super) delay: Vec<Delay>,
    /// The dry signal delayed by its chain's latency, so that a late block stays in line.
    pub(super) dry: Vec<Delay>,
    /// Each channel's way to that dry signal and back when a block is late.
    pub(super) wet: Vec<Wet>,
    /// The bus stages: groups; main and aux; matrix mixes and headphones.
    pub(super) group_stage: Stage,
    pub(super) bus_stage: Stage,
    pub(super) out_stage: Stage,
    /// Line-up delays: the channels' main and aux sums while the groups' stage runs; the
    /// groups while the main/aux stage runs; the rest while the last stage runs.
    pub(super) lag_sums: Lag,
    pub(super) lag_groups: Lag,
    pub(super) lag_rest: Lag,
    pub(super) lag_rest_groups: Lag,
    pub(super) lag_fx: Lag,
    pub(super) lag_rest_fx: Lag,
    /// The stream bus alike: while the groups' stage runs, and while the last stage runs.
    pub(super) lag_stream_sums: Lag,
    pub(super) lag_rest_stream: Lag,
    /// The soloed channels' sum alike, for the headphones: while the groups' stage runs, and
    /// while the main/aux stage runs (it is in the headphones' mix by the last stage).
    pub(super) lag_solo_sums: Lag,
    pub(super) lag_solo: Lag,
}

/// Rest: the whole desk's, and each bank's of four channels.
pub(super) struct Rest {
    /// Blocks in a row with every input and output exactly silent, no plugins and nothing
    /// fading, on the settings at `quiet_settings` (their address): past [`REST_AFTER`],
    /// the desk rests (outputs silence without running its chains).
    pub(super) quiet_blocks: u32,
    pub(super) quiet_settings: usize,
    /// Banks of four channels at rest (idn-mixer.md §M.24): per channel,
    /// blocks its input and output have been exactly silent, blocks it has been muted,
    /// whether its bank rests now and whether it rested muted (its strip starts afresh
    /// when it wakes); which channels the output patch taps (never at rest); and which
    /// run this block.
    pub(super) ch_silent: Vec<u32>,
    pub(super) ch_muted: Vec<u32>,
    pub(super) resting: Vec<bool>,
    pub(super) rested_muted: Vec<bool>,
    /// Per channel: its strip holds sound from before its rest (it began muted, with
    /// sound): it wakes afresh, faded in.
    pub(super) rest_stale: Vec<bool>,
    pub(super) tapped: (u64, Vec<bool>),
    pub(super) run_buf: Vec<bool>,
}

/// Level ramps: gain changes', a recall's fade, and talkback's gain.
pub(super) struct Ramps {
    /// Talkback's gain last block.
    pub(super) talk: f32,
    /// Blocks a gain change is ramped over now (1: within the block; more after a snapshot).
    pub(super) ramp: usize,
    /// While a recall's fade runs: blocks the levels a change made since moved are ramped
    /// over now (about 2 ms; the strips `taken`, and talkback with `talk_taken`). A mute
    /// took the rest of the fade, up to 10 s.
    pub(super) quick: usize,
    pub(super) talk_taken: bool,
    /// The next slow change's ramp, seconds (a snapshot's `fade_s`; 0.2 s when none).
    pub(super) fade: Option<f32>,
}

/// What goes in and out: the inputs routed and live, the output patch and its delays,
/// the IEM flow, and what is on air.
pub(super) struct Patching {
    /// The desk inputs something is routed to (§M.11): a channel whose input has nothing
    /// is parked (not processed).
    pub(super) routed: Vec<bool>,
    /// The desk inputs a recording is played in place of (a soundcheck): in use as a routed
    /// one is, with nothing routed to them too.
    pub(super) played: Vec<bool>,
    /// The desk inputs sound arrives on now (a backup input's failover, §M.11).
    pub(super) live: Vec<bool>,
    /// Counts settings changes (the parsed output patch is for one of them).
    pub(super) settings_gen: u64,
    /// The output patch as parsed, for the settings of that count.
    pub(super) patch: (u64, Vec<Tap>),
    /// Each desk output's delay line (§M.15).
    pub(super) out_delay: Vec<Delay>,
    /// The channels in the IEM flow (§M.26), in order, for the settings now (made with
    /// them, off the clock thread).
    pub(super) iem: Arc<Vec<usize>>,
    /// Among them, the talkback microphone's (`talkback.to_iem`, §M.28).
    pub(super) iem_talkback: Option<usize>,
    /// What the switcher has on air (its inputs' labels), when it is heard from.
    pub(super) on_air: Option<std::collections::BTreeSet<String>>,
}
