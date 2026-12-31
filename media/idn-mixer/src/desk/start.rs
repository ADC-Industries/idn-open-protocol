//! A desk made: its sizes, rate and block, and every part's buffers for them.

use super::*;

impl AutoState {
    fn new(n: usize) -> AutoState {
        AutoState {
            share_pow: vec![0.0; n],
            key_pow: vec![0.0; n],
            duck_db: vec![0.0; DUCKERS],
            duck_hold: vec![0.0; DUCKERS],
            afv: vec![1.0; n],
            gain_db: vec![0.0; n],
            gain_scratch: Vec::with_capacity(n),
        }
    }
}

impl Desk {
    /// A desk of `n` input channels with default settings, `n` desk inputs and the buses
    /// on its outputs in order.
    pub fn new(n: usize) -> Desk {
        Desk::with_io(n, n, OUTPUTS)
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
        let settings = Arc::new(Settings::new(n).normalised(n, outputs));
        let (groups, mains, last) = stage_strips();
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
                nr_room: [Vec::new(), Vec::new()],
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
                analyzers: Analyzers::new(rate),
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
                sleep: sleep::Sleep::default(),
            },
            lineup: LineUp {
                at: Vec::new(),
                prev: Vec::new(),
                delay: Vec::new(),
                dry: Vec::new(),
                wet: Vec::new(),
                group_stage: Stage::new(hz, groups.len(), block),
                bus_stage: Stage::new(hz, mains.len(), block),
                out_stage: Stage::new(hz, last.len(), block),
                // (As many as each runs on: see `process`.)
                lag_sums: Lag::for_chans(MONITOR, hz),
                lag_groups: Lag::for_chans(2 * GROUPS, hz),
                lag_rest: Lag::for_chans(MONITOR, hz),
                lag_rest_groups: Lag::for_chans(2 * GROUPS, hz),
                lag_fx: Lag::for_chans(2 * FX, hz),
                lag_rest_fx: Lag::for_chans(2 * FX, hz),
                lag_stream_sums: Lag::for_chans(2, hz),
                lag_rest_stream: Lag::for_chans(2, hz),
                lag_solo_sums: Lag::for_chans(2, hz),
                lag_solo: Lag::for_chans(2, hz),
            },
            rest: Rest {
                quiet_blocks: 0,
                quiet_settings: 0,
                silent_in: 0,
                silent_out: 0,
                ch_silent: Vec::new(),
                ch_muted: Vec::new(),
                resting: Vec::new(),
                rested_muted: Vec::new(),
                rest_stale: Vec::new(),
                tapped: (0, Vec::new()),
                run_buf: Vec::new(),
            },
            ramps: Ramps {
                talk: Level::at(0.0),
                talking: false,
                fade: None,
            },
            events: events::Events::new(),
            patching: Patching {
                routed: vec![true; inputs],
                played: Vec::new(),
                live: vec![true; inputs],
                settings_gen: 1,
                patch: (0, Vec::new()),
                // (Each runs every block: made here, not on the clock thread's first; the ring
                // of a longer delay comes with the settings asking for it.)
                out_delay: vec![Delay::with_room(hz, 0); outputs],
                last: last::LastOut::none(),
                iem: Arc::default(),
                iem_talkback: None,
                on_air: None,
            },
            round_trip: RoundTrip::Idle,
            round_trip_quiet: false,
            auto: AutoState::new(n),
            said: Arc::new(Said::new(settings.clone(), block, (inputs, outputs))),
            // (After the buses' states, made from it.)
            settings,
        };
        d.rebuild();
        d.said.put_meters(&d.metering.meters);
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
        // (Filled each block: their room made here, not on the clock thread's first.)
        for list in [
            &mut self.chans.active_buf,
            &mut self.rest.run_buf,
            &mut self.rest.tapped.1,
            &mut self.inserts.pre_ins_buf,
            &mut self.inserts.pre_ins_spare,
            &mut self.inserts.post_ins_buf,
        ] {
            *list = Vec::with_capacity(n);
        }
        self.chans.direct = vec![vec![0.0; block]; n];
        self.chans.tap_in = vec![vec![0.0; block]; n];
        self.chans.keys = vec![vec![0.0; block]; n];
        self.chans.nr_room = [vec![0.0; block], vec![0.0; block]];
        self.chans.tap_pre_eq = vec![vec![0.0; block]; n];
        self.chans.tap_post_eq = vec![vec![0.0; block]; n];
        self.lineup.at = vec![vec![0.0; block]; n];
        self.lineup.prev = vec![vec![0.0; block]; n];
        self.lineup.delay = vec![Delay::new(hz); n];
        self.lineup.dry = vec![Delay::new(hz); n];
        self.lineup.wet = vec![Wet::default(); n];
        self.metering.meters = Meters {
            channel_in: vec![Meter::default(); n],
            channel_out: vec![Meter::default(); n],
            channel_gr: vec![(0.0, 0.0, 0.0, 0.0); n],
            outputs: vec![Meter::default(); OUTPUTS],
            last: Vec::new(),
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
}
