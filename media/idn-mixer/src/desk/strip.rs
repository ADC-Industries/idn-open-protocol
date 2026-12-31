//! A channel's strip and a bus as they start: filters set from the settings, everything
//! else silent.

use super::*;

/// A channel coming on fades its input in over this many samples (10 ms at `hz`).
pub(super) fn channel_fade(hz: u32) -> u32 {
    hz / 100
}

/// A channel's strip as it starts: filters set from its settings, everything else
/// silent.
pub(super) fn fresh_strip(c: &Channel, hz: u32) -> Strip {
    strip_with(
        c,
        hz,
        (vec![0.0; STRIP_GAINS], vec![Glide::default(); STRIP_GAINS]),
        Delay::with_room(hz, strip_delay(c, hz)),
        Suppress::with_line(hz),
    )
}

/// A strip's gains (see [`Strip::gains`]).
pub(super) const STRIP_GAINS: usize = 2 + 2 * AUX + 2 * GROUPS + 2 * FX + 2;

/// The input delay channel `c`'s strip runs at `hz`, in samples.
pub(super) fn strip_delay(c: &Channel, hz: u32) -> usize {
    (c.delay.clamp(0.0, 250.0) * hz as f32 / 1000.0) as usize
}

/// [`fresh_strip`] with its gains and their ways (none, [`STRIP_GAINS`] of them), delay line (new or
/// restarted) and noise suppression given.
fn strip_with(
    c: &Channel,
    hz: u32,
    (gains, ways): (Vec<f32>, Vec<Glide>),
    delay: Delay,
    nr: Suppress,
) -> Strip {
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
        nr,
        gains,
        ways,
        moving: false,
        fade_in: 0,
        trim: Level::default(),
        dyn_mix: [
            if c.gate.on { 1.0 } else { 0.0 },
            if c.comp.on { 1.0 } else { 0.0 },
            if c.limiter.on { 1.0 } else { 0.0 },
        ],
        post: Level::default(),
    }
}

impl Strip {
    /// Back to [`fresh_strip`] for `c` (silent, its filters set from its settings), on the
    /// clock thread: its gains' lists and delay lines kept and cleared, its suppressors kept,
    /// stopped; nothing made or freed (a strip waking from rest made a strip and freed
    /// one).
    pub(super) fn start_afresh(&mut self, c: &Channel, hz: u32) {
        let mut gains = std::mem::take(&mut self.gains);
        gains.clear();
        gains.resize(STRIP_GAINS, 0.0);
        let mut ways = std::mem::take(&mut self.ways);
        ways.clear();
        ways.resize(STRIP_GAINS, Glide::default());
        let mut delay = std::mem::replace(&mut self.delay, Delay::new(hz));
        delay.restart();
        let mut nr = std::mem::replace(&mut self.nr, Suppress::new(hz));
        nr.park();
        *self = strip_with(c, hz, (gains, ways), delay, nr);
    }
}

impl BusState {
    pub(super) fn new(b: &Bus, gain: f32, rate: f32) -> BusState {
        let now = effective(&b.eq, b.eq_on);
        BusState {
            eq: [eq_filters(&now, rate), eq_filters(&now, rate)],
            eq_now: now,
            comp: Dynamics::default(),
            lim: Dynamics::default(),
            gain: Level::at(gain),
            dim: Level::at(if b.dim { db(b.dim_db) } else { 1.0 }),
            mono: Level::at(if b.mono { 1.0 } else { 0.0 }),
            into_main: Level::at(if b.to_main { 1.0 } else { 0.0 }),
            src_gain: [Level::at(0.0); MATRIX_SOURCES],
            dyn_mix: [
                if b.comp.on { 1.0 } else { 0.0 },
                if b.limiter.on { 1.0 } else { 0.0 },
            ],
            nr: [Suppress::new(rate as u32), Suppress::new(rate as u32)],
            fx: crate::fx::FxState::default(),
            geq: crate::fx::GeqState::default(),
            notch: crate::feedback::NotchBank::new(rate),
            rate,
        }
    }
}
