//! Measures the present rate converter: delay, distortion, images, aliases, response.
//!
//! It uses no clock and no sound card, so every run gives the same figures.
//!
//! ```text
//! cargo run --release -p idn-sound-bench --example baseline_converter [-- --csv]
//! ```

#[path = "common/converter.rs"]
mod converter;
#[path = "common/table.rs"]
mod table;

use converter::{ABOVE, Case, Figures, TONES, measure};
use idn_sound_bench::measure::delay::Delay;
use idn_sound_bench::measure::spectrum::ToneQuality;
use table::{Table, figure};

/// The samples in each analysis.
const LENGTH: usize = 65_536;

fn main() {
    let mut csv = false;
    for arg in std::env::args().skip(1) {
        if arg == "--csv" {
            csv = true;
        } else {
            eprintln!("unknown argument: {arg}\nusage: baseline_converter [--csv]");
            std::process::exit(2);
        }
    }

    let mut cases: Vec<Case> = [
        (44_100, 48_000),
        (48_000, 44_100),
        (48_000, 96_000),
        (96_000, 48_000),
        (44_100, 96_000),
        (96_000, 44_100),
        (48_000, 48_000),
    ]
    .map(|(from, to)| Case::rates(from, to))
    .to_vec();
    let same = Case::rates(48_000, 48_000);
    cases.extend([100.0, -100.0, 1_000.0, -1_000.0].map(|ppm| Case { ppm, ..same }));
    cases.push(Case {
        through: true,
        ..same
    });

    let done: Vec<(Case, Figures)> = cases
        .into_iter()
        .map(|case| {
            eprintln!("measuring {}", case.name());
            (case, measure(&case, LENGTH))
        })
        .collect();
    let table = fill(&done);
    if csv {
        table.print_csv();
        return;
    }
    println!("The present rate converter. {LENGTH} samples for each analysis.");
    println!("Delays are in output samples. The wait for a full input chunk is not in them.");
    println!("THD, THD+N and spurs are against the tone. A spur is the largest component that");
    println!("is no harmonic: images and aliases show there. Tones are at -6 dB full scale.");
    println!();
    table.print();
}

fn fill(done: &[(Case, Figures)]) -> Table {
    let mut table = Table::new(done.iter().map(|(case, _)| case.name()));

    let exact = |f: &Figures| f.delay.as_ref().map(Delay::exact);
    table.row(
        "delay measured, samples",
        done.iter().map(|(_, f)| figure(f.late(), 2)),
    );
    table.row(
        "delay measured, ms",
        done.iter()
            .map(|(c, f)| figure(f.late().map(|d| d * 1000.0 / c.true_out_rate()), 3)),
    );
    table.row(
        "of it: behind its place in the output, samples",
        done.iter().map(|(_, f)| figure(exact(f), 2)),
    );
    table.row(
        "of it: held back by the converter, samples",
        done.iter().map(|(_, f)| figure(Some(f.owed), 2)),
    );
    table.row(
        "delay said by output_delay(), samples",
        done.iter().map(|(_, f)| f.said_delay.to_string()),
    );

    for (t, hz) in TONES.iter().enumerate() {
        table.row(
            &format!("{hz} Hz: level error, dB"),
            done.iter().map(|(_, f)| figure(f.level_errors[t], 3)),
        );
        let mut of_tone = |what: &str, decimals: usize, get: fn(&ToneQuality) -> Option<f64>| {
            table.row(
                &format!("{hz} Hz: {what}"),
                done.iter()
                    .map(|(_, f)| figure(f.tones[t].as_ref().and_then(get), decimals)),
            );
        };
        // (None where no harmonic fits below half the output rate.)
        of_tone("THD, dB", 1, |q| q.thd_db.is_finite().then_some(q.thd_db));
        of_tone("THD+N, dB", 1, |q| Some(q.thd_n_db));
        of_tone("worst spur, dB", 1, |q| q.worst_other.map(|s| s.db));
        of_tone("worst spur at, Hz", 0, |q| q.worst_other.map(|s| s.hz));
    }

    table.row(
        "ripple from 20 Hz up to, Hz",
        done.iter().map(|(c, _)| figure(c.ripple_top(), 0)),
    );
    table.row("ripple, dB", done.iter().map(|(_, f)| figure(f.ripple, 3)));
    table.row(
        "-3 dB edge, Hz",
        done.iter().map(|(_, f)| figure(f.edge, 0)),
    );
    for (a, above) in ABOVE.iter().enumerate() {
        table.row(
            &format!("alias of a tone {above} Hz above half the output rate, dB"),
            done.iter()
                .map(|(_, f)| f.aliases.get(a).map_or("-".to_owned(), |l| figure(*l, 1))),
        );
    }

    table.row(
        "gain at -1 dB full scale, dB",
        done.iter().map(|(_, f)| figure(f.gain_near_full, 3)),
    );
    for (t, hz) in TONES.iter().enumerate() {
        table.row(
            &format!("{hz} Hz at full scale: highest sample"),
            done.iter().map(|(_, f)| figure(f.full_scale_peaks[t], 5)),
        );
    }
    table.row(
        "samples above 1.0 at full scale",
        done.iter().map(|(_, f)| f.over_full_scale.to_string()),
    );
    table
}
