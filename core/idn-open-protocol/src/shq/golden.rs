//! The codec's output held to what it was: the bitstream is read by other products, so a
//! change in how the code is arranged must not change a byte. Two kinds: payloads written
//! out here by hand from the format's rules, and recorded digests of whole pictures
//! (`tests/vectors/shq-golden-*.txt`) for every layout, odd sizes and every way of coding.
//!
//! The recorded ones are written by the ignored `record_…` tests, from code known to be
//! right, never from the change being checked:
//! `cargo test -p idn-open-protocol --features gpu --lib record_ -- --ignored`.

use super::encode::{EncodeInput, EncodeOptions, encode};
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

const ALL: [Fourcc; 5] = [
    Fourcc::Shq0,
    Fourcc::Shq2,
    Fourcc::Shq4,
    Fourcc::Shq7,
    Fourcc::Shq9,
];

/// The CPU encoder's recorded outputs.
const CPU: &str = "shq-golden-cpu.txt";

fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors")
        .join(name)
}

/// The recorded outputs in `name`, by case; none when the file isn't there.
pub(super) fn recorded(name: &str) -> BTreeMap<String, String> {
    std::fs::read_to_string(path(name))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(case, out)| (case.to_string(), out.to_string()))
        .collect()
}

pub(super) fn record(name: &str, lines: &BTreeMap<String, String>) {
    let text: String = lines.iter().map(|(c, o)| format!("{c}\t{o}\n")).collect();
    std::fs::write(path(name), text).unwrap();
}

fn short_hex(h: Sha256) -> String {
    idn_common::hex::hex(&h.finalize())[..32].to_string()
}

pub(super) fn params(fourcc: Fourcc, w: usize, h: usize) -> VideoParams {
    VideoParams {
        fourcc: fourcc.bytes(),
        width: w as u32,
        height: h as u32,
        field_id: 0,
    }
}

/// A payload as recorded: its length, its digest, and the digest of the samples it
/// decodes to (as usual, with fraction bits, and at half size).
pub(super) fn line(vp: &VideoParams, payload: &[u8]) -> String {
    let limits = Limits::default();
    let mut bytes = Sha256::new();
    bytes.update(payload);
    let mut samples = Sha256::new();
    let mut add = |w: usize, h: usize, data: &[u8]| {
        samples.update((w as u32).to_le_bytes());
        samples.update((h as u32).to_le_bytes());
        samples.update(data);
    };
    for p in &decode(vp, payload, &limits).unwrap().planes {
        add(p.width, p.height, &p.data);
    }
    let precise = decode_precise(vp, payload, &limits).unwrap().precise;
    for p in precise.iter().flatten() {
        let data: Vec<u8> = p.data.iter().flat_map(|v| v.to_le_bytes()).collect();
        add(p.width, p.height, &data);
    }
    for p in &decode_half(vp, payload, &limits).unwrap().planes {
        add(p.width, p.height, &p.data);
    }
    format!(
        "{} {} {}",
        payload.len(),
        short_hex(bytes),
        short_hex(samples)
    )
}

/// A picture with a part of each kind side by side: flat, a gradient, flat blocks each
/// of its own value, and noise. `flat`: one value with a narrow box in it (skip runs of
/// more than 31 macroblocks in a wide one).
pub(super) fn picture(fourcc: Fourcc, w: usize, h: usize, flat: bool) -> Vec<Plane> {
    let mut seed = 0x9e37_79b9u32;
    fourcc
        .plane_sizes(w, h)
        .into_iter()
        .enumerate()
        .map(|(pl, (pw, ph))| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph)
                .map(|i| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let (x, y) = (i % pw, i / pw);
                    let v = if flat {
                        if x * 100 / pw == 46 { 200 } else { 100 + pl }
                    } else {
                        match x * 4 / pw {
                            0 => 60 + 30 * pl,
                            1 => 16 + (3 * x + 5 * y) % 220,
                            2 => 16 + (x / 8 * 37 + y / 8 * 91 + 13 * pl) % 220,
                            _ => 16 + (seed >> 8) as usize % 220,
                        }
                    };
                    v as u8
                })
                .collect(),
        })
        .collect()
}

/// The pictures recorded: (width, height, flat).
pub(super) const SIZES: [(usize, usize, bool); 7] = [
    (1, 1, false),
    (9, 7, false),
    (35, 18, false),
    (70, 37, false),
    (64, 48, false),
    // Large enough for the worker threads.
    (646, 362, false),
    (1300, 20, true),
];

/// Every case of the CPU encoder, encoded and decoded.
fn cpu_outputs() -> BTreeMap<String, String> {
    let base = EncodeOptions::default();
    let options = [
        ("q98", base),
        (
            "q80 short",
            EncodeOptions {
                quality: 80,
                short_dc: true,
                ..base
            },
        ),
        (
            "q60 full",
            EncodeOptions {
                quality: 60,
                compact: false,
                ..base
            },
        ),
        (
            "q99 high-precision",
            EncodeOptions {
                quality: 99,
                high_precision: true,
                ..base
            },
        ),
        (
            "q90 legacy",
            EncodeOptions {
                quality: 90,
                new_format: false,
                ..base
            },
        ),
    ];
    let mut out = BTreeMap::new();
    for fourcc in ALL {
        for (w, h, flat) in SIZES {
            let planes = picture(fourcc, w, h, flat);
            let vp = params(fourcc, w, h);
            let mut add =
                |name: &str, planes: &[Plane], precise: Option<&[Plane16]>, opt: &EncodeOptions| {
                    let payload = encode(
                        &EncodeInput {
                            fourcc,
                            width: w,
                            height: h,
                            planes,
                            precise,
                        },
                        opt,
                    );
                    out.insert(format!("{fourcc:?} {w}x{h} {name}"), line(&vp, &payload));
                };
            for (name, opt) in &options {
                add(name, &planes, None, opt);
            }
            // More than 8 bits a sample: each with a fraction of its own.
            let fine: Vec<Plane16> = planes
                .iter()
                .map(|p| Plane16 {
                    width: p.width,
                    height: p.height,
                    data: p
                        .data
                        .iter()
                        .enumerate()
                        .map(|(i, &v)| u16::from(v) << 8 | (i % 8 * 32) as u16)
                        .collect(),
                })
                .collect();
            let rounded: Vec<Plane> = fine.iter().map(Plane16::to_8bit).collect();
            add("q98 precise", &rounded, Some(&fine[..]), &base);
        }
    }
    out
}

/// The encoder's bytes, and the samples they decode to, are the recorded ones.
#[test]
fn the_cpu_encodes_and_decodes_as_recorded() {
    if !cfg!(target_arch = "x86_64") {
        // The portable transform may round a tie the other way.
        idn_common::testing::skip("host", "recorded on x86-64");
        return;
    }
    let want = recorded(CPU);
    assert!(
        !want.is_empty(),
        "tests/vectors/{CPU} isn't there: record it (see the top of golden.rs)"
    );
    let got = cpu_outputs();
    let bad: Vec<&String> = got
        .iter()
        .filter(|(case, out)| want.get(*case) != Some(*out))
        .map(|(case, _)| case)
        .collect();
    assert!(bad.is_empty(), "not as recorded: {bad:#?}");
    assert_eq!(got.len(), want.len());
}

#[test]
#[ignore = "records the outputs the_cpu_encodes_and_decodes_as_recorded checks"]
fn record_cpu_outputs() {
    record(CPU, &cpu_outputs());
}

/// Mid-grey planes: every DC value is the predictor a row starts with.
fn grey(fourcc: Fourcc, w: usize, h: usize) -> Vec<Plane> {
    fourcc
        .plane_sizes(w, h)
        .into_iter()
        .map(|(width, height)| Plane {
            width,
            height,
            data: vec![128; width * height],
        })
        .collect()
}

fn encode_grey(fourcc: Fourcc, w: usize, h: usize, opt: &EncodeOptions) -> Vec<u8> {
    let planes = grey(fourcc, w, h);
    let payload = encode(
        &EncodeInput {
            fourcc,
            width: w,
            height: h,
            planes: &planes,
            precise: None,
        },
        opt,
    );
    let pic = decode(&params(fourcc, w, h), &payload, &Limits::default()).unwrap();
    assert_eq!(pic.planes, planes, "{fourcc:?} {w}x{h}");
    payload
}

/// Headers, row chunks and trailer, byte by byte: grey rows are one skip run each
/// (`010` for one macroblock).
#[test]
fn grey_pictures_are_these_bytes() {
    for (fourcc, code) in ALL.into_iter().zip([0x00u8, 0x20, 0x40, 0x70, 0x90]) {
        let opt = EncodeOptions::default();
        assert_eq!(
            encode_grey(fourcc, 1, 1, &opt),
            [198, 1, 0, 1, 0, code, 0, 0, 4, 0, 0, 2, 0, 0, 0, 0]
        );
        assert_eq!(
            encode_grey(fourcc, 16, 17, &opt),
            [
                198, 16, 0, 17, 0, code, 0, 0, 4, 0, 0, 2, 4, 0, 0, 2, 0, 0, 0, 0
            ]
        );
        let opt = EncodeOptions {
            quality: 86,
            short_dc: true,
            high_precision: true,
            ..Default::default()
        };
        assert_eq!(
            encode_grey(fourcc, 15, 3, &opt),
            [186, 15, 0, 3, 0, code, 7, 0, 4, 0, 0, 2, 0, 0, 0, 0]
        );
    }
}

/// One grey 4:2:0 macroblock with every block written: four times luma `100` `0110`, twice
/// chroma `00` `0110`; after a skip run and mode of `1` `1` in the new format.
#[test]
fn a_full_grey_macroblock_is_these_bytes() {
    let full = EncodeOptions {
        compact: false,
        ..Default::default()
    };
    assert_eq!(
        encode_grey(Fourcc::Shq0, 16, 16, &full),
        [
            198, 16, 0, 16, 0, 0, 0, 0, //
            9, 0, 0, 0xc7, 0x62, 0xb1, 0x18, 0x86, 0x01, //
            0, 0, 0, 0
        ]
    );
    let legacy = EncodeOptions {
        quality: 60,
        new_format: false,
        ..Default::default()
    };
    assert_eq!(
        encode_grey(Fourcc::Shq0, 16, 16, &legacy),
        [
            60, 4, 0, 0, //
            8, 0, 0, 0xb1, 0x58, 0x2c, 0x86, 0x61, //
            3, 0, 0, 3, 0, 0, 3, 0, 0, //
            0, 0, 0, 0
        ]
    );
}
