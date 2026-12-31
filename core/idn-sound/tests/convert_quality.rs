//! What the rate converter does to sound, measured: its delay against the delay it says
//! it has, distortion and noise, ripple, and what folds back when the rate goes down.
//!
//! The figures are printed as a table: run it with `--nocapture`. A release build takes
//! 65536 samples for each analysis, a debug build 16384.

use idn_sound::convert::{Converter, Settings};
use idn_sound_bench::measure::delay::delay;
use idn_sound_bench::measure::level::db;
use idn_sound_bench::measure::spectrum::{response_of_tones, ripple, tone_level, tone_quality};
use idn_sound_bench::signal::{ClickTrain, multitone, on_bin, sample_steady, tone};

/// The samples in each analysis.
const LENGTH: usize = if cfg!(debug_assertions) {
    16_384
} else {
    65_536
};
/// The samples in each block pushed, as a sound card hands them on.
const BLOCK: usize = 128;
/// Output samples left out at the start, where the filter still sees the silence before.
const LEAD_IN: usize = 1_024;
/// The height of the tones.
const HEIGHT: f64 = 0.5;
/// The tones measured, Hz. Each is moved a little, to fit the buffer.
const TONES: [f64; 3] = [997.0, 6_000.0, 19_000.0];
/// How far above the output's half rate the tones are that would fold back, Hz.
const ABOVE: [f64; 3] = [100.0, 500.0, 1_500.0];

#[derive(Clone, Copy)]
struct Case {
    in_rate: u32,
    out_rate: u32,
    ppm: f64,
}

struct Figures {
    said_delay: f64,
    delay: f64,
    thd_n: [f64; 3],
    level_errors: [f64; 3],
    ripple: f64,
    /// Empty unless the rate goes down.
    aliases: Vec<f64>,
}

impl Case {
    fn converter(&self) -> Converter {
        let mut c =
            Converter::new(self.in_rate, self.out_rate, Settings::default()).expect("a converter");
        c.set_correction(self.ppm);
        c
    }

    /// The output's rate against the input's nominal one: a tone keeps its frequency on
    /// this rate.
    fn true_out_rate(&self) -> f64 {
        f64::from(self.out_rate) / (1.0 + self.ppm * 1e-6)
    }

    fn convert(&self, input: &[f32]) -> Vec<f32> {
        let mut c = self.converter();
        let mut out = Vec::new();
        let mut some = [0.0; 1_024];
        for block in input.chunks(BLOCK) {
            assert_eq!(c.push(block), block.len());
            let n = c.pull(&mut some);
            assert_eq!(c.ready(), 0);
            out.extend_from_slice(&some[..n]);
        }
        out
    }

    /// The steady output for the sound that `make` gives, which is asked for a number of
    /// input samples.
    fn steady(&self, make: impl Fn(usize) -> Vec<f32>) -> Vec<f32> {
        let wanted = (LEAD_IN + LENGTH) as f64 * f64::from(self.in_rate) / self.true_out_rate();
        let out = self.convert(&make(wanted.ceil() as usize + 8));
        out[LEAD_IN..LEAD_IN + LENGTH].to_vec()
    }

    fn steady_tone(&self, hz: f64) -> Vec<f32> {
        self.steady(|n| tone(f64::from(self.in_rate), hz, HEIGHT, n))
    }

    /// The delay of a soft click in output samples: the same click is drawn at both
    /// rates, so the output is compared with an ideal converter's without delay.
    fn measured_delay(&self) -> f64 {
        let click = ClickTrain::steady(0.1, 1.0, 1, 16_000.0);
        let (in_rate, out_rate) = (f64::from(self.in_rate), self.true_out_rate());
        let input = sample_steady(&click, in_rate, (0.2 * in_rate) as usize);
        let ideal = sample_steady(&click, out_rate, (0.2 * out_rate) as usize);
        let heard = self.convert(&input);
        // Nothing is held back: as much time came out as went in.
        let owed = input.len() as f64 * out_rate / in_rate - heard.len() as f64;
        assert!((-1.0..1e-3).contains(&owed), "{owed}");
        delay(&ideal, &heard, 1_024)
            .expect("the click is found")
            .exact()
    }

    /// The top of the band the ripple is taken over: 20 kHz, or 0.45 of the lower rate
    /// where that is less.
    fn ripple_top(&self) -> f64 {
        (0.45 * f64::from(self.in_rate.min(self.out_rate))).min(20_000.0)
    }

    /// The highest less the lowest level up to [`Case::ripple_top`]: tones evenly spread
    /// by octaves, then close together up to the top.
    fn ripple(&self) -> f64 {
        let top = self.ripple_top();
        let bin = self.true_out_rate() / LENGTH as f64;
        let mut hz = Vec::new();
        let mut next = 10.0 * bin;
        while next < top - 2_500.0 {
            hz.push(next);
            next = (next * 1.12).max(next + 10.0 * bin);
        }
        hz.extend((0..=20).rev().map(|k| top - 110.0 * f64::from(k)));
        let each = HEIGHT / hz.len() as f64;
        let heard = self.steady(|n| multitone(f64::from(self.in_rate), &hz, each, n));
        let response = response_of_tones(&heard, self.true_out_rate(), &hz);
        ripple(&response, 0.0, top + 0.1).expect("the response is found")
    }

    fn measure(&self) -> Figures {
        let out_rate = self.true_out_rate();
        let tones = TONES.map(|wanted| {
            let hz = on_bin(out_rate, LENGTH, wanted);
            tone_quality(&self.steady_tone(hz), out_rate, hz).expect("the tone is found")
        });
        let mut aliases = Vec::new();
        if self.out_rate < self.in_rate {
            let half = f64::from(self.out_rate) / 2.0;
            for above in ABOVE {
                let heard = self.steady_tone(half + above);
                let level = tone_level(&heard, out_rate, half - above).expect("a level");
                aliases.push(level - db(HEIGHT));
            }
        }
        Figures {
            said_delay: self.converter().delay_samples(),
            delay: self.measured_delay(),
            thd_n: tones.map(|t| t.thd_n_db),
            level_errors: tones.map(|t| t.level_db - db(HEIGHT)),
            ripple: self.ripple(),
            aliases,
        }
    }
}

fn row(values: &[f64], decimals: usize) -> String {
    let cells: Vec<String> = values.iter().map(|x| format!("{x:.decimals$}")).collect();
    cells.join(" / ")
}

#[test]
fn every_pair_of_rates_is_clean_and_as_late_as_it_says() {
    let case = |in_rate, out_rate, ppm| Case {
        in_rate,
        out_rate,
        ppm,
    };
    // Each with the most its three aliases may reach, dB. At 44.1 kHz the filter's slope
    // ends a little above the half rate.
    let near = [-75.0, -132.0, -139.0];
    let clear = [-123.0; 3];
    let cases = [
        (case(44_100, 48_000, 0.0), clear),
        (case(48_000, 44_100, 0.0), near),
        (case(96_000, 48_000, 0.0), clear),
        (case(48_000, 96_000, 0.0), clear),
        (case(96_000, 44_100, 0.0), near),
        (case(48_000, 48_000, 100.0), clear),
    ];
    // Side by side, to save time.
    let figures: Vec<Figures> = std::thread::scope(|s| {
        let runs: Vec<_> = cases
            .iter()
            .map(|(case, _)| s.spawn(move || case.measure()))
            .collect();
        runs.into_iter()
            .map(|run| run.join().expect("a measurement"))
            .collect()
    });

    println!(
        "| case | delay said | delay measured | THD+N 997 / 6k / 19k, dB | level error, dB \
         | ripple, dB | alias +100 / +500 / +1500 Hz, dB |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|");
    for ((case, _), f) in cases.iter().zip(&figures) {
        println!(
            "| {}>{} {:+} ppm | {:.4} | {:.4} | {} | {} | {:.4} | {} |",
            case.in_rate,
            case.out_rate,
            case.ppm,
            f.said_delay,
            f.delay,
            row(&f.thd_n, 1),
            row(&f.level_errors, 5),
            f.ripple,
            row(&f.aliases, 1),
        );
    }

    for ((case, most_alias), f) in cases.iter().zip(&figures) {
        let name = format!("{}>{}", case.in_rate, case.out_rate);
        let off = f.delay - f.said_delay;
        assert!(off.abs() < 0.001, "{name}: the delay is off by {off}");
        for (thd_n, most) in f.thd_n.iter().zip([-136.0, -135.0, -132.0]) {
            assert!(*thd_n < most, "{name}: THD+N {:?}", f.thd_n);
        }
        for error in f.level_errors {
            assert!(error.abs() < 0.001, "{name}: a level off by {error} dB");
        }
        assert!(f.ripple < 0.01, "{name}: a ripple of {} dB", f.ripple);
        for (alias, most) in f.aliases.iter().zip(most_alias) {
            assert!(alias < most, "{name}: aliases {:?}", f.aliases);
        }
    }
}
