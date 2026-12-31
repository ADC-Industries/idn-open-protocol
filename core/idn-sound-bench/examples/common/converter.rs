//! Measures the present rate converter. The example and the test share this code.

use idn_open_protocol::audio::resample::Rate;
use idn_sound_bench::measure::delay::{Delay, delay};
use idn_sound_bench::measure::level::{db, from_db, peak};
use idn_sound_bench::measure::spectrum::{
    ToneQuality, edge, response_of_tones, ripple, tone_level, tone_quality,
};
use idn_sound_bench::signal::{ClickTrain, multitone, on_bin, sample_steady, tone};

/// The frames in each block fed, as a sound card hands them on.
const BLOCK: usize = 128;
/// Output frames left out at the start: the converter's settling.
const LEAD_IN: usize = 8_192;
/// The height of the tones, but where a level is said.
const HEIGHT: f64 = 0.5;
/// The tones measured, Hz. Each is moved a little, to fit the buffer.
pub const TONES: [f64; 3] = [997.0, 6_000.0, 19_000.0];
/// How far above the output's half rate the alias tones are, Hz.
pub const ABOVE: [f64; 3] = [100.0, 500.0, 1_500.0];

/// One way of using the converter.
#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub in_rate: u32,
    pub out_rate: u32,
    /// The drift correction in parts in a million. Above 0 more samples come out.
    pub ppm: f64,
    /// Whether the samples pass through unfiltered.
    pub through: bool,
}

impl Figures {
    /// How late sound comes out, in output samples: its place behind where it belongs
    /// in the output, and what the converter still owes.
    pub fn late(&self) -> Option<f64> {
        self.delay.as_ref().map(|d| d.exact() + self.owed)
    }
}

impl Case {
    /// From one rate to another, with no drift correction.
    pub fn rates(in_rate: u32, out_rate: u32) -> Self {
        Self {
            in_rate,
            out_rate,
            ppm: 0.0,
            through: false,
        }
    }

    pub fn name(&self) -> String {
        let k = |rate: u32| f64::from(rate) / 1000.0;
        let rates = format!("{}>{}", k(self.in_rate), k(self.out_rate));
        if self.through {
            format!("{rates} through")
        } else if self.ppm != 0.0 {
            format!("{rates} {:+}ppm", self.ppm)
        } else {
            rates
        }
    }

    /// The output's true rate against the input's nominal one: the correction makes more
    /// or fewer samples of the same sound. A tone keeps its frequency on this rate.
    pub fn true_out_rate(&self) -> f64 {
        f64::from(self.out_rate) * (1.0 + self.ppm * 1e-6)
    }

    /// The lower of the two rates: it limits the band.
    pub fn lower_rate(&self) -> f64 {
        f64::from(self.in_rate.min(self.out_rate))
    }

    /// The top of the band the ripple is taken over: 20 kHz, or 0.45 of the lower rate
    /// where that is less.
    pub fn ripple_top(&self) -> f64 {
        (0.45 * self.lower_rate()).min(20_000.0)
    }
}

/// What was measured of one case.
#[derive(Clone, Debug)]
pub struct Figures {
    /// How far the click sits behind its place in the output, counted from the output's
    /// first sample, in output samples.
    pub delay: Option<Delay>,
    /// How many output samples the converter still owes for the input it was given: it
    /// holds them back until more input comes.
    pub owed: f64,
    /// The delay the converter says it has, in output samples.
    pub said_delay: usize,
    /// One for each of [`TONES`].
    pub tones: Vec<Option<ToneQuality>>,
    /// The level of each of [`TONES`] against the level sent, dB.
    pub level_errors: Vec<Option<f64>>,
    /// The highest less the lowest level from 20 Hz to [`Case::ripple_top`], dB.
    pub ripple: Option<f64>,
    /// Where the response has fallen by 3 dB, Hz. `None` if it does not up to just below
    /// half the lower rate.
    pub edge: Option<f64>,
    /// Going down only: for each of [`ABOVE`], the level at which an input tone that far
    /// above the output's half rate lands in the output, against the level sent, dB.
    pub aliases: Vec<Option<f64>>,
    /// The gain for a tone of -1 dB full scale, dB.
    pub gain_near_full: Option<f64>,
    /// The highest sample when each of [`TONES`] is sent at full scale.
    pub full_scale_peaks: Vec<f64>,
    /// How many samples were above 1.0 then, all of those tones together.
    pub over_full_scale: usize,
}

/// Runs `input` through a new converter. Gives what came out and the delay the converter says
/// it has.
///
/// The converter takes 2 ms at a time and may correct by 1000 ppm and a little. The chunk does not change the filter. The
/// wait for a full chunk comes on top of the delay here; a sample count does not show it.
pub fn convert(case: &Case, input: &[f32]) -> (Vec<f32>, usize) {
    let chunk = (case.in_rate as usize * 2 / 1000).max(32);
    let mut rate = Rate::new(case.in_rate, case.out_rate, 1, chunk, 0.003).expect("a converter");
    rate.allow_through(true);
    rate.set_through(case.through);
    if case.ppm != 0.0 {
        rate.set_relative(1.0 + case.ppm * 1e-6);
    }
    let mut out = Vec::new();
    for block in input.chunks(BLOCK) {
        rate.push(&[block]);
        rate.pull(|channels, frames| out.extend_from_slice(&channels[0][..frames]))
            .expect("a converted chunk");
    }
    (out, rate.output_delay())
}

/// `n` samples of the converter's steady output for the sound that `make` gives, which is
/// asked for a number of input samples.
fn steady(case: &Case, n: usize, make: impl Fn(usize) -> Vec<f32>) -> Vec<f32> {
    let wanted = (LEAD_IN + n) as f64 * f64::from(case.in_rate) / case.true_out_rate();
    let (out, _) = convert(case, &make(wanted.ceil() as usize + 4_096));
    out[LEAD_IN..LEAD_IN + n].to_vec()
}

/// The steady output for a tone of the height `height`.
fn steady_tone(case: &Case, n: usize, hz: f64, height: f64) -> Vec<f32> {
    steady(case, n, |len| {
        tone(f64::from(case.in_rate), hz, height, len)
    })
}

/// The delay of a soft click, in output samples.
///
/// The same click is drawn at both rates, so the output is compared with what an ideal
/// converter without delay would give. A drift correction moves in over the first chunk,
/// which shifts the figure by up to 0.05 samples at 1000 ppm.
///
/// A converter may also give fewer samples than it was given: it owes the rest until
/// more input comes. Sound is late by both together, which [`Figures::late`] gives.
fn measure_delay(case: &Case) -> (Option<Delay>, f64, usize) {
    let click = ClickTrain::steady(0.1, 1.0, 1, 16_000.0);
    let seconds = 0.5;
    let in_rate = f64::from(case.in_rate);
    // Whole chunks and whole blocks only, so nothing waits in front of the converter at
    // the end.
    let chunk = (case.in_rate as usize * 2 / 1000).max(32);
    let whole = (seconds * in_rate) as usize / (chunk * BLOCK) * (chunk * BLOCK);
    let input = sample_steady(&click, in_rate, whole);
    let out_rate = case.true_out_rate();
    let ideal = sample_steady(&click, out_rate, (seconds * out_rate) as usize);
    let (out, said) = convert(case, &input);
    let owed = input.len() as f64 * out_rate / in_rate - out.len() as f64;
    (delay(&ideal, &out, 1_024), owed, said)
}

/// The tones the response is taken from: spread evenly by octaves up to near the band's
/// top, then close together to just below half the lower rate.
fn response_tones(case: &Case, n: usize) -> Vec<f64> {
    let bin = case.true_out_rate() / n as f64;
    let (low, top) = (case.lower_rate(), case.ripple_top());
    let step = 0.0025 * low;
    let close = top - 20.0 * step;
    let mut hz = Vec::new();
    // The tone measurement needs its tones 7 bins apart.
    let mut next = (8.0 * bin).max(20.0);
    while next < close - 10.0 * bin {
        hz.push(next);
        next = (next * 1.12).max(next + 10.0 * bin);
    }
    hz.extend(
        (0..)
            .map(|k| close + step * f64::from(k))
            .take_while(|&f| f < 0.4985 * low),
    );
    hz
}

/// Measures one case with `n` samples for each analysis (a power of two).
pub fn measure(case: &Case, n: usize) -> Figures {
    let out_rate = case.true_out_rate();
    let (delay, owed, said_delay) = measure_delay(case);

    let mut tones = Vec::new();
    let mut level_errors = Vec::new();
    let mut full_scale_peaks = Vec::new();
    let mut over_full_scale = 0;
    for wanted in TONES {
        let hz = on_bin(out_rate, n, wanted);
        let quality = tone_quality(&steady_tone(case, n, hz, HEIGHT), out_rate, hz);
        level_errors.push(quality.map(|q| q.level_db - db(HEIGHT)));
        tones.push(quality);
        let full = steady_tone(case, n, hz, 1.0);
        full_scale_peaks.push(peak(&full));
        over_full_scale += full.iter().filter(|x| x.abs() > 1.0).count();
    }

    let hz = response_tones(case, n);
    let each = HEIGHT / hz.len() as f64;
    let heard = steady(case, n, |len| {
        multitone(f64::from(case.in_rate), &hz, each, len)
    });
    let response = response_of_tones(&heard, out_rate, &hz);

    let mut aliases = Vec::new();
    if case.out_rate < case.in_rate {
        let half = f64::from(case.out_rate) / 2.0;
        for above in ABOVE {
            let heard = steady_tone(case, n, half + above, HEIGHT);
            let level = tone_level(&heard, out_rate, half - above);
            aliases.push(level.map(|l| l - db(HEIGHT)));
        }
    }

    let near = on_bin(out_rate, n, TONES[0]);
    let gain_near_full = tone_quality(&steady_tone(case, n, near, from_db(-1.0)), out_rate, near)
        .map(|q| q.level_db + 1.0);

    Figures {
        delay,
        owed,
        said_delay,
        tones,
        level_errors,
        // (A little over the top, so that rounding does not leave the last tone out.)
        ripple: ripple(&response, 0.0, case.ripple_top() + 0.1),
        edge: edge(&response, 3.0),
        aliases,
        gain_near_full,
        full_scale_peaks,
        over_full_scale,
    }
}
