//! Video filters on an input (spec/extensions/idn-switcher.md §S.17, Wave 2): keys (chroma,
//! colour, luma), a picture as a mask, colour correction, a 3D LUT, sharpening and scrolling,
//! in order, on the input's 4:2:2 picture as it arrives — so the input is filtered wherever
//! it shows (program, scenes, mixes, the multiview). Keys and masks give the
//! picture an alpha plane (or multiply the one it has).

use crate::frame::{Frame, Sampling, Ycc};
use crate::json_num::{self, num, r4};
use idn_common::sync::LockOk as _;
use idn_open_protocol::shq::Plane;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// Filters on an input, at most.
pub const MAX_FILTERS: usize = 16;

/// One filter, its settings as the API gives them.
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    /// Keys out a colour by its chroma (a green or blue screen): transparent within
    /// `similarity` of it (0–1, a distance on the Cb/Cr plane), fading over `smoothness`;
    /// the key colour's spill on what stays is taken out over `spill`.
    ChromaKey {
        colour: Ycc,
        similarity: f32,
        smoothness: f32,
        spill: f32,
    },
    /// Keys out a colour by luma and chroma together (a flat background of any colour).
    ColourKey {
        colour: Ycc,
        similarity: f32,
        smoothness: f32,
    },
    /// Keys by brightness (0–1): transparent below `min` and above `max`, each edge faded
    /// over its `_smooth` (graphics on black: `min` 0.1).
    LumaKey {
        min: f32,
        min_smooth: f32,
        max: f32,
        max_smooth: f32,
    },
    /// Brightness and contrast (−1–1), gamma (0.2–5, 1 none), saturation (0–3, 1 none), a
    /// hue turn (degrees) and opacity (0–1).
    Correct {
        brightness: f32,
        contrast: f32,
        gamma: f32,
        saturation: f32,
        hue: f32,
        opacity: f32,
    },
    /// A 3D or 1D LUT from a `.cube` file (a camera's log to Rec. 709, a look), `amount`
    /// of it (0–1).
    Lut { file: String, amount: f32 },
    /// Unsharp masking on luma (0–1).
    Sharpen { amount: f32 },
    /// A picture's alpha (or its brightness, when it has none) as this input's: shapes,
    /// soft edges, a cut-out. `invert` swaps what shows.
    Mask { file: String, invert: bool },
    /// Moves the picture round, wrapping, `x` and `y` frames a second (a ticker, a crawl).
    Scroll { x: f32, y: f32 },
}

/// A filter and whether it is on.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub filter: Filter,
    pub on: bool,
}

/// What one setting of a filter is (§S.17): a number in a range, a colour, a file or a
/// check box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Setting {
    /// A number from `min` to `max` (clamped), `default` when missing; `step` is a UI's.
    Number {
        default: f32,
        min: f32,
        max: f32,
        step: f32,
    },
    /// A colour, `#rrggbb`.
    Colour { default: &'static str },
    /// A file on this machine (`about` says what it is).
    File { about: &'static str },
    /// True or false.
    Check { default: bool },
}

const fn number(default: f32, min: f32, max: f32, step: f32) -> Setting {
    Setting::Number {
        default,
        min,
        max,
        step,
    }
}

/// A filter's type, its name for people, and its settings by key.
pub type FilterSettings = (
    &'static str,
    &'static str,
    &'static [(&'static str, Setting)],
);

/// Every filter's settings: its type, its name for people, and each setting by key. The
/// parser ([`Item::from_json`]) takes its ranges and defaults from here, and the API serves
/// it (`GET /api/v1/filters_schema`): one source of truth.
pub const SCHEMA: &[FilterSettings] = &[
    (
        "chroma_key",
        "Chroma key",
        &[
            ("colour", Setting::Colour { default: "#00ff00" }),
            ("similarity", number(0.4, 0.0, 1.0, 0.01)),
            ("smoothness", number(0.08, 0.0, 1.0, 0.01)),
            ("spill", number(0.1, 0.0, 1.0, 0.01)),
        ],
    ),
    (
        "colour_key",
        "Colour key",
        &[
            ("colour", Setting::Colour { default: "#00ff00" }),
            ("similarity", number(0.3, 0.0, 1.0, 0.01)),
            ("smoothness", number(0.08, 0.0, 1.0, 0.01)),
        ],
    ),
    (
        "luma_key",
        "Luma key",
        &[
            ("min", number(0.0, 0.0, 1.0, 0.01)),
            ("min_smooth", number(0.0, 0.0, 1.0, 0.01)),
            ("max", number(1.0, 0.0, 1.0, 0.01)),
            ("max_smooth", number(0.0, 0.0, 1.0, 0.01)),
        ],
    ),
    (
        "correct",
        "Colour correction",
        &[
            ("brightness", number(0.0, -1.0, 1.0, 0.01)),
            ("contrast", number(0.0, -1.0, 1.0, 0.01)),
            ("gamma", number(1.0, 0.2, 5.0, 0.05)),
            ("saturation", number(1.0, 0.0, 3.0, 0.05)),
            ("hue", number(0.0, -180.0, 180.0, 1.0)),
            ("opacity", number(1.0, 0.0, 1.0, 0.01)),
        ],
    ),
    (
        "lut",
        "LUT",
        &[
            (
                "file",
                Setting::File {
                    about: "A .cube file on this machine",
                },
            ),
            ("amount", number(1.0, 0.0, 1.0, 0.05)),
        ],
    ),
    (
        "sharpen",
        "Sharpen",
        &[("amount", number(0.3, 0.0, 1.0, 0.05))],
    ),
    (
        "mask",
        "Mask",
        &[
            (
                "file",
                Setting::File {
                    about: "A picture file on this machine (its alpha, or its brightness)",
                },
            ),
            ("invert", Setting::Check { default: false }),
        ],
    ),
    (
        "scroll",
        "Scroll",
        &[
            ("x", number(0.0, -10.0, 10.0, 0.01)),
            ("y", number(0.0, -10.0, 10.0, 0.01)),
        ],
    ),
];

/// A number setting's default, minimum and maximum from [`SCHEMA`].
fn number_setting(ty: &str, key: &str) -> (f32, f32, f32) {
    SCHEMA
        .iter()
        .find(|f| f.0 == ty)
        .and_then(|f| f.2.iter().find(|s| s.0 == key))
        .and_then(|s| match s.1 {
            Setting::Number {
                default, min, max, ..
            } => Some((default, min, max)),
            _ => None,
        })
        .unwrap_or_else(|| unreachable!("filter {ty}: no number setting {key}"))
}

/// [`SCHEMA`] as JSON: `{"filters": [{"type", "name", "settings": [{"key", "kind": number|
/// colour|file|check, "default", "min", "max", "step", "about"}]}]}`.
pub fn schema_json() -> Value {
    let filters: Vec<Value> = SCHEMA
        .iter()
        .map(|(ty, name, settings)| {
            let settings: Vec<Value> = settings
                .iter()
                .map(|(key, s)| match *s {
                    Setting::Number {
                        default,
                        min,
                        max,
                        step,
                    } => json!({"key": key, "kind": "number", "default": r4(default),
                        "min": r4(min), "max": r4(max), "step": r4(step)}),
                    Setting::Colour { default } => {
                        json!({"key": key, "kind": "colour", "default": default})
                    }
                    Setting::File { about } => {
                        json!({"key": key, "kind": "file", "default": "", "about": about})
                    }
                    Setting::Check { default } => {
                        json!({"key": key, "kind": "check", "default": default})
                    }
                })
                .collect();
            json!({"type": ty, "name": name, "settings": settings})
        })
        .collect();
    json!({ "filters": filters, "max": MAX_FILTERS })
}

impl Item {
    /// From the API's JSON (§S.17); missing settings take their defaults.
    pub fn from_json(v: &Value) -> Result<Item, String> {
        let colour = |d: Ycc| json_num::colour(&v["colour"], "colour", d);
        let file = || -> Result<String, String> {
            v["file"]
                .as_str()
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
                .ok_or("file: a path".into())
        };
        let ty = v["type"].as_str().unwrap_or("");
        // A number setting of this filter: its range and default from [`SCHEMA`].
        let n = |key: &str| -> Result<f32, String> {
            let (d, lo, hi) = number_setting(ty, key);
            num(&v[key], key, d, lo, hi)
        };
        let filter = match ty {
            "chroma_key" => Filter::ChromaKey {
                colour: colour(Ycc::from_rgb(0, 255, 0))?,
                similarity: n("similarity")?,
                smoothness: n("smoothness")?,
                spill: n("spill")?,
            },
            "colour_key" => Filter::ColourKey {
                colour: colour(Ycc::from_rgb(0, 255, 0))?,
                similarity: n("similarity")?,
                smoothness: n("smoothness")?,
            },
            "luma_key" => Filter::LumaKey {
                min: n("min")?,
                min_smooth: n("min_smooth")?,
                max: n("max")?,
                max_smooth: n("max_smooth")?,
            },
            "correct" => Filter::Correct {
                brightness: n("brightness")?,
                contrast: n("contrast")?,
                gamma: n("gamma")?,
                saturation: n("saturation")?,
                hue: n("hue")?,
                opacity: n("opacity")?,
            },
            "lut" => Filter::Lut {
                file: file()?,
                amount: n("amount")?,
            },
            "sharpen" => Filter::Sharpen {
                amount: n("amount")?,
            },
            "mask" => Filter::Mask {
                file: file()?,
                invert: v["invert"].as_bool().unwrap_or(false),
            },
            "scroll" => Filter::Scroll {
                x: n("x")?,
                y: n("y")?,
            },
            _ => {
                return Err(
                    "type: chroma_key, colour_key, luma_key, correct, lut, sharpen, \
                            mask or scroll"
                        .into(),
                );
            }
        };
        Ok(Item {
            filter,
            on: v["on"].as_bool().unwrap_or(true),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut v = match &self.filter {
            Filter::ChromaKey {
                colour,
                similarity,
                smoothness,
                spill,
            } => json!({"type": "chroma_key", "colour": colour.to_hex(),
                "similarity": r4(*similarity), "smoothness": r4(*smoothness), "spill": r4(*spill)}),
            Filter::ColourKey {
                colour,
                similarity,
                smoothness,
            } => json!({"type": "colour_key", "colour": colour.to_hex(),
                "similarity": r4(*similarity), "smoothness": r4(*smoothness)}),
            Filter::LumaKey {
                min,
                min_smooth,
                max,
                max_smooth,
            } => json!({"type": "luma_key", "min": r4(*min), "min_smooth": r4(*min_smooth),
                "max": r4(*max), "max_smooth": r4(*max_smooth)}),
            Filter::Correct {
                brightness,
                contrast,
                gamma,
                saturation,
                hue,
                opacity,
            } => json!({"type": "correct", "brightness": r4(*brightness),
                "contrast": r4(*contrast), "gamma": r4(*gamma), "saturation": r4(*saturation),
                "hue": r4(*hue), "opacity": r4(*opacity)}),
            Filter::Lut { file, amount } => {
                json!({"type": "lut", "file": file, "amount": r4(*amount)})
            }
            Filter::Sharpen { amount } => json!({"type": "sharpen", "amount": r4(*amount)}),
            Filter::Mask { file, invert } => {
                json!({"type": "mask", "file": file, "invert": invert})
            }
            Filter::Scroll { x, y } => json!({"type": "scroll", "x": r4(*x), "y": r4(*y)}),
        };
        v["on"] = json!(self.on);
        v
    }
}

/// A list of filters from JSON (at most [`MAX_FILTERS`]).
pub fn items_from_json(v: &Value) -> Result<Vec<Item>, String> {
    let a = v.as_array().ok_or("filters: a list")?;
    if a.len() > MAX_FILTERS {
        return Err(format!("at most {MAX_FILTERS} filters"));
    }
    a.iter()
        .enumerate()
        .map(|(i, x)| Item::from_json(x).map_err(|e| format!("filter {}: {e}", i + 1)))
        .collect()
}

/// A filter made ready to run: its tables built, its files read. With each table what it is
/// made from: 16-bit pictures are filtered by the same values, not rounded to 8 bits
/// ([`Chain::gpu_steps16`]).
enum Step {
    /// By `cb << 8 | cr`: the coverage, and the chroma with the spill taken out.
    ChromaKey(ChromaKeying, Vec<[u8; 3]>),
    /// Coverage by (Y/4, Cb/4, Cr/4).
    ColourKey(ColourKeying, Vec<u8>),
    /// Coverage by luma sample.
    LumaKey(LumaKeying, Box<[u8; 256]>),
    Correct {
        how: Correction,
        luma: Box<[u8; 256]>,
        /// (Cb, Cr) → (Cb′, Cr′), by `cb << 8 | cr`.
        chroma: Vec<[u8; 2]>,
        opacity: u32,
    },
    /// (Y, Cb/4, Cr/4) → (Y′, Cb′, Cr′), and the LUT with the amount of it.
    Lut(Vec<[u8; 3]>, Cube, f32),
    Sharpen(f32),
    Mask(Mask),
    Scroll(f32, f32),
}

/// A chroma key's sums.
#[derive(Clone, Copy)]
struct ChromaKeying {
    /// The key's Cb and Cr.
    key: (f32, f32),
    similarity: f32,
    smooth: f32,
    spill: f32,
}

impl ChromaKeying {
    /// The coverage (0–255) at the chroma (`b`, `c`), and that chroma with the spill taken
    /// out, in 8-bit levels, not rounded.
    fn at(&self, b: f32, c: f32) -> [f32; 3] {
        let (kb, kr) = self.key;
        let d = ((b - kb).powi(2) + (c - kr).powi(2)).sqrt() / 224.0;
        // Chroma near the key taken towards grey.
        let s = ramp(d, self.similarity, self.spill);
        [
            ramp(d, self.similarity, self.smooth) * 255.0,
            128.0 + (b - 128.0) * s,
            128.0 + (c - 128.0) * s,
        ]
    }
}

/// A colour key's sums.
#[derive(Clone, Copy)]
struct ColourKeying {
    key: (f32, f32, f32),
    similarity: f32,
    smooth: f32,
}

impl ColourKeying {
    /// The coverage (0–255, not rounded) of cell `i` of its table (Y/4 << 12 | Cb/4 << 6 |
    /// Cr/4), taken in the cell's middle.
    fn at(&self, i: usize) -> f32 {
        let at = |k: usize| ((i >> k) & 63) as f32 * 4.0 + 1.5;
        let (dy, db, dc) = (
            (at(12) - self.key.0) / 219.0 * 0.5,
            (at(6) - self.key.1) / 224.0,
            (at(0) - self.key.2) / 224.0,
        );
        let d = (dy * dy + db * db + dc * dc).sqrt();
        ramp(d, self.similarity, self.smooth) * 255.0
    }
}

/// A luma key's sums.
#[derive(Clone, Copy)]
struct LumaKeying {
    min: f32,
    min_smooth: f32,
    max: f32,
    max_smooth: f32,
}

impl LumaKeying {
    /// The coverage (0–255, not rounded) at luma level `v`.
    fn at(&self, v: f32) -> f32 {
        let l = ((v - 16.0) / 219.0).clamp(0.0, 1.0);
        let up = ramp(l, self.min, self.min_smooth);
        // Transparent only above `max` (white stays at `max` 1).
        let down = if self.max_smooth <= 0.0 {
            if l > self.max { 0.0 } else { 1.0 }
        } else {
            1.0 - ramp(l, self.max - self.max_smooth, self.max_smooth)
        };
        up * down * 255.0
    }
}

/// A colour correction's sums (its opacity apart).
#[derive(Clone, Copy)]
struct Correction {
    brightness: f32,
    contrast: f32,
    gamma: f32,
    saturation: f32,
    /// The hue's turn: its sine and cosine.
    turn: (f32, f32),
}

impl Correction {
    /// Luma level `v` corrected, neither rounded nor held to the legal levels.
    fn luma(&self, v: f32) -> f32 {
        let c = self.contrast;
        let k = 1.0 + c * if c > 0.0 { 2.0 } else { 1.0 };
        let l = ((v - 16.0) / 219.0).clamp(0.0, 1.0).powf(self.gamma);
        let l = (l - 0.5) * k + 0.5 + self.brightness;
        16.0 + 219.0 * l
    }

    /// The same of a chroma pair.
    fn chroma(&self, b: f32, c: f32) -> [f32; 2] {
        let (sin, cos) = self.turn;
        let (x, y) = (b - 128.0, c - 128.0);
        [
            128.0 + (x * cos - y * sin) * self.saturation,
            128.0 + (x * sin + y * cos) * self.saturation,
        ]
    }
}

/// A picture as a mask.
struct Mask {
    picture: Arc<Frame>,
    invert: bool,
    /// Its coverage at the size last asked for.
    scaled: Mutex<Option<ScaledMask>>,
}

/// A mask's coverage at a size.
struct ScaledMask {
    size: (usize, usize),
    /// The picture's, not inverted.
    cover: Arc<Vec<u8>>,
    /// As the GPU takes it: inverted where the mask is, four samples to a word (made when
    /// first asked for).
    words: Option<Arc<Vec<u32>>>,
}

impl Mask {
    /// Its coverage at `w` × `h`: the one kept, or made now and kept.
    fn at<'a>(&self, kept: &'a mut Option<ScaledMask>, w: usize, h: usize) -> &'a mut ScaledMask {
        if kept.as_ref().is_none_or(|m| m.size != (w, h)) {
            let p = self.picture.scaled((0.0, 0.0, 1.0, 1.0), w, h);
            let cover: Vec<u8> = match &p.a {
                Some(a) => a.clone(),
                None => p
                    .y()
                    .iter()
                    .map(|&y| ((y.clamp(16, 235) as u32 - 16) * 255 / 219) as u8)
                    .collect(),
            };
            *kept = Some(ScaledMask {
                size: (w, h),
                cover: Arc::new(cover),
                words: None,
            });
        }
        kept.as_mut().expect("made above")
    }

    /// Its coverage of each pixel of a `w` × `h` picture, not inverted.
    fn cover(&self, w: usize, h: usize) -> Arc<Vec<u8>> {
        let mut kept = self.scaled.lock_ok();
        self.at(&mut kept, w, h).cover.clone()
    }

    /// The same for the GPU ([`ScaledMask::words`]).
    fn words(&self, w: usize, h: usize) -> Arc<Vec<u32>> {
        let mut kept = self.scaled.lock_ok();
        let m = self.at(&mut kept, w, h);
        if let Some(words) = &m.words {
            return words.clone();
        }
        let flip = if self.invert { 255 } else { 0 };
        let words: Vec<u32> = m
            .cover
            .chunks(4)
            .map(|four| {
                let sample = |(k, &v): (usize, &u8)| u32::from(v ^ flip) << (8 * k);
                four.iter().enumerate().map(sample).sum()
            })
            .collect();
        let words = Arc::new(words);
        m.words = Some(words.clone());
        words
    }
}

/// An input's filters, ready to run on its pictures.
pub struct Chain {
    items: Vec<Item>,
    steps: Vec<Step>,
    /// Its steps as the GPU runs them, made on first use: on 8-bit pictures, and on 16-bit
    /// ones. (A mask's coverage and how far a scroll has come are put in for each picture.)
    gpu: std::sync::OnceLock<Vec<GpuStep>>,
    gpu16: std::sync::OnceLock<Vec<GpuStep>>,
}

/// A step as the GPU runs it (`gpu_filter.wgsl`, and `gpu_filter16.wgsl` on 16-bit
/// pictures): what it does, its opacity (a correction's), how far it moves the picture (a
/// scroll) and its table, packed as that shader reads it.
#[derive(Clone)]
pub struct GpuStep {
    /// 0 correct, 1 LUT, 2 chroma key, 3 colour key, 4 luma key, 5 sharpen, 6 mask,
    /// 7 scroll.
    pub op: u32,
    pub opacity: u32,
    /// Pixels to the right (even) and rows down.
    pub shift: [u32; 2],
    pub table: Arc<Vec<u32>>,
}

impl GpuStep {
    fn new(op: u32, opacity: u32, table: Vec<u32>) -> GpuStep {
        GpuStep {
            op,
            opacity,
            shift: [0, 0],
            table: Arc::new(table),
        }
    }

    /// Whether a picture has alpha after it that had none.
    pub fn gives_alpha(&self) -> bool {
        matches!(self.op, 2..=4 | 6) || (self.op == 0 && self.opacity < 255)
    }
}

/// An 8-bit level (with its fraction) as a sample of a 16-bit picture.
fn word16(v: f32) -> u32 {
    (v * 256.0).round().clamp(0.0, 65535.0) as u32
}

/// Reads a picture file (the switcher's picture loader).
pub type Load<'a> = &'a dyn Fn(&str) -> Result<Frame, String>;

impl Chain {
    /// Builds the filters that are on: tables computed, LUT files and mask pictures read.
    pub fn new(items: Vec<Item>, load: Option<Load>) -> Result<Chain, String> {
        if items.len() > MAX_FILTERS {
            return Err(format!("at most {MAX_FILTERS} filters"));
        }
        let mut steps = Vec::new();
        for it in items.iter().filter(|i| i.on) {
            steps.push(match &it.filter {
                Filter::ChromaKey {
                    colour,
                    similarity,
                    smoothness,
                    spill,
                } => {
                    let how = ChromaKeying {
                        key: (colour.1 as f32, colour.2 as f32),
                        similarity: *similarity,
                        smooth: smoothness.max(1e-3),
                        spill: spill.max(1e-3),
                    };
                    let mut t = vec![[0u8; 3]; 65536];
                    for (i, o) in t.iter_mut().enumerate() {
                        *o = how
                            .at((i >> 8) as f32, (i & 255) as f32)
                            .map(|v| v.round() as u8);
                    }
                    Step::ChromaKey(how, t)
                }
                Filter::ColourKey {
                    colour,
                    similarity,
                    smoothness,
                } => {
                    let how = ColourKeying {
                        key: (colour.0 as f32, colour.1 as f32, colour.2 as f32),
                        similarity: *similarity,
                        smooth: smoothness.max(1e-3),
                    };
                    let t = (0..64 * 64 * 64).map(|i| how.at(i).round() as u8);
                    Step::ColourKey(how, t.collect())
                }
                Filter::LumaKey {
                    min,
                    min_smooth,
                    max,
                    max_smooth,
                } => {
                    let how = LumaKeying {
                        min: *min,
                        min_smooth: *min_smooth,
                        max: *max,
                        max_smooth: *max_smooth,
                    };
                    let mut t = Box::new([0u8; 256]);
                    for (v, o) in t.iter_mut().enumerate() {
                        *o = how.at(v as f32).round() as u8;
                    }
                    Step::LumaKey(how, t)
                }
                Filter::Correct {
                    brightness,
                    contrast,
                    gamma,
                    saturation,
                    hue,
                    opacity,
                } => {
                    let how = Correction {
                        brightness: *brightness,
                        contrast: *contrast,
                        gamma: *gamma,
                        saturation: *saturation,
                        turn: hue.to_radians().sin_cos(),
                    };
                    let mut luma = Box::new([0u8; 256]);
                    for (v, o) in luma.iter_mut().enumerate() {
                        *o = how.luma(v as f32).round().clamp(16.0, 235.0) as u8;
                    }
                    let mut chroma = vec![[128u8; 2]; 65536];
                    for (i, o) in chroma.iter_mut().enumerate() {
                        *o = how
                            .chroma((i >> 8) as f32, (i & 255) as f32)
                            .map(|v| v.round().clamp(16.0, 240.0) as u8);
                    }
                    Step::Correct {
                        how,
                        luma,
                        chroma,
                        opacity: (opacity * 255.0).round() as u32,
                    }
                }
                Filter::Lut { file, amount } => {
                    // (A .cube file is text of a few MB at most: 65³ entries ≈ 7 MB.)
                    let text =
                        idn_common::fsutil::read_capped(std::path::Path::new(file), 16 << 20)
                            .map_err(|e| format!("{file}: {e}"))
                            .and_then(|b| {
                                String::from_utf8(b).map_err(|_| format!("{file}: not text"))
                            })?;
                    let read = crate::guard::guarded("reading the table", || {
                        let cube = Cube::parse(&text)?;
                        Ok((cube.ycc_table(*amount), cube))
                    });
                    let (table, cube) = read.map_err(|e| format!("{file}: {e}"))?;
                    Step::Lut(table, cube, *amount)
                }
                Filter::Sharpen { amount } => Step::Sharpen(amount * 2.0),
                Filter::Mask { file, invert } => {
                    let load = load.ok_or("no picture loader for the mask")?;
                    let picture = load(file).map_err(|e| format!("{file}: {e}"))?;
                    Step::Mask(Mask {
                        picture: Arc::new(picture.pixels()),
                        invert: *invert,
                        scaled: Mutex::new(None),
                    })
                }
                Filter::Scroll { x, y } => Step::Scroll(*x, *y),
            });
        }
        Ok(Chain {
            items,
            steps,
            gpu: std::sync::OnceLock::new(),
            gpu16: std::sync::OnceLock::new(),
        })
    }

    /// These filters, kept and shown as `items` from now on: the same ones, their files by
    /// other names (a LUT is read by its full path and kept by its place in a folder).
    pub(crate) fn kept_as(mut self, items: Vec<Item>) -> Chain {
        self.items = items;
        self
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Its steps for the GPU on an 8-bit picture of `w` × `h` at `t` seconds (for a scroll):
    /// the tables [`apply`](Self::apply) works by.
    pub fn gpu_steps(&self, (w, h): (usize, usize), t: f64) -> Vec<GpuStep> {
        let three = |v: &[u8; 3]| v[0] as u32 | (v[1] as u32) << 8 | (v[2] as u32) << 16;
        let fixed = self.gpu.get_or_init(|| {
            self.steps
                .iter()
                .map(|s| match s {
                    Step::Correct {
                        luma,
                        chroma,
                        opacity,
                        ..
                    } => GpuStep::new(
                        0,
                        *opacity,
                        luma.iter()
                            .map(|&v| v as u32)
                            .chain(chroma.iter().map(|c| c[0] as u32 | (c[1] as u32) << 8))
                            .collect(),
                    ),
                    Step::Lut(t, ..) => GpuStep::new(1, 255, t.iter().map(three).collect()),
                    Step::ChromaKey(_, t) => GpuStep::new(2, 255, t.iter().map(three).collect()),
                    Step::ColourKey(_, t) => {
                        GpuStep::new(3, 255, t.iter().map(|&v| v as u32).collect())
                    }
                    Step::LumaKey(_, t) => {
                        GpuStep::new(4, 255, t.iter().map(|&v| v as u32).collect())
                    }
                    Step::Sharpen(_) | Step::Mask(_) | Step::Scroll(..) => s.gpu_any_depth(),
                })
                .collect()
        });
        self.steps_at(fixed, (w, h), t)
    }

    /// Its steps for the GPU on a 16-bit picture: the same filters by the same sums on the
    /// same code values, their tables' values with their fractions (the shader goes between
    /// two of them for a sample between two 8-bit ones).
    pub fn gpu_steps16(&self, (w, h): (usize, usize), t: f64) -> Vec<GpuStep> {
        let two = |v: [u32; 2]| v[0] | v[1] << 16;
        // By `cb << 8 | cr`.
        let by_chroma = |i: usize| ((i >> 8) as f32, (i & 255) as f32);
        let fixed = self.gpu16.get_or_init(|| {
            self.steps
                .iter()
                .map(|s| match s {
                    Step::Correct { how, opacity, .. } => {
                        let luma = (0..256).map(|v| word16(how.luma(v as f32).clamp(16.0, 235.0)));
                        let chroma = (0..65536).map(|i| {
                            let (b, c) = by_chroma(i);
                            two(how.chroma(b, c).map(|v| word16(v.clamp(16.0, 240.0))))
                        });
                        GpuStep::new(0, *opacity, luma.chain(chroma).collect())
                    }
                    Step::Lut(_, cube, amount) => GpuStep::new(1, 255, cube.ycc_table16(*amount)),
                    // The chromas, then the coverages.
                    Step::ChromaKey(how, _) => {
                        let mut t = vec![0u32; 2 * 65536];
                        let (chromas, covers) = t.split_at_mut(65536);
                        for (i, (o, cover)) in chromas.iter_mut().zip(covers).enumerate() {
                            let (b, c) = by_chroma(i);
                            let [k, nb, nc] = how.at(b, c).map(word16);
                            *o = two([nb, nc]);
                            *cover = k;
                        }
                        GpuStep::new(2, 255, t)
                    }
                    Step::ColourKey(how, _) => {
                        let cells = (0..64 * 64 * 64).map(|i| word16(how.at(i)));
                        GpuStep::new(3, 255, cells.collect())
                    }
                    Step::LumaKey(how, _) => {
                        let levels = (0..256).map(|v| word16(how.at(v as f32)));
                        GpuStep::new(4, 255, levels.collect())
                    }
                    Step::Sharpen(_) | Step::Mask(_) | Step::Scroll(..) => s.gpu_any_depth(),
                })
                .collect()
        });
        self.steps_at(fixed, (w, h), t)
    }

    /// `fixed` for a picture of `w` × `h` at `t`: a mask at that size, a scroll as far as it
    /// has come.
    fn steps_at(&self, fixed: &[GpuStep], (w, h): (usize, usize), t: f64) -> Vec<GpuStep> {
        let mut out = fixed.to_vec();
        for (g, s) in out.iter_mut().zip(&self.steps) {
            match s {
                Step::Mask(m) => g.table = m.words(w, h),
                Step::Scroll(x, y) => {
                    let (dx, dy) = shift(*x as f64 * t, *y as f64 * t, w, h);
                    g.shift = [dx as u32, dy as u32];
                }
                _ => {}
            }
        }
        out
    }

    /// Nothing to do (no filter on).
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// It changes with time (a scroll), so a still picture is filtered every frame.
    pub fn animated(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s, Step::Scroll(x, y) if *x != 0.0 || *y != 0.0))
    }

    /// `f` through the filters, at `t` seconds (for a scroll). A 4:2:0 picture comes out
    /// 4:2:0 (§S.2a), as [`into_420`](Frame::into_420) of the same filters on it made 4:2:2:
    /// the filters that work sample by sample run on its own chroma rows (the same thing);
    /// a chroma key, a LUT (a chroma sample from its pixels) and a scroll (by single rows)
    /// run on it made 4:2:2, then averaged down.
    pub fn apply(&self, f: &Frame, t: f64) -> Frame {
        let across_rows = self
            .steps
            .iter()
            .any(|s| matches!(s, Step::ChromaKey(..) | Step::Lut(..) | Step::Scroll(..)));
        if f.sampling == Sampling::S420 && across_rows && !f.deferred() {
            return self.apply(&f.clone().into_422(), t).into_420();
        }
        let mut f = copy(f);
        for s in &self.steps {
            match s {
                Step::ChromaKey(_, t) => chroma_key(&mut f, t),
                Step::ColourKey(_, t) => key_by(&mut f, |y, b, c| {
                    t[(y as usize >> 2) << 12 | (b as usize >> 2) << 6 | c as usize >> 2]
                }),
                Step::LumaKey(_, t) => key_by(&mut f, |y, _, _| t[y as usize]),
                Step::Correct {
                    luma,
                    chroma,
                    opacity,
                    ..
                } => {
                    par_rows(&mut f, |r| {
                        for v in r.y.iter_mut() {
                            *v = luma[*v as usize];
                        }
                        for (b, c) in r.cb.iter_mut().zip(r.cr.iter_mut()) {
                            let [nb, nc] = chroma[(*b as usize) << 8 | *c as usize];
                            *b = nb;
                            *c = nc;
                        }
                    });
                    if *opacity < 255 {
                        let o = *opacity;
                        let a = f.a.get_or_insert_with(|| filled(f.width * f.height, 255));
                        for v in a.iter_mut() {
                            *v = ((*v as u32 * o + 127) / 255) as u8;
                        }
                    }
                }
                Step::Lut(table, ..) => lut(&mut f, table),
                Step::Sharpen(k) => sharpen(&mut f, *k),
                Step::Mask(mask) => {
                    let m = mask.cover(f.width, f.height);
                    let inv = mask.invert;
                    let a = f.a.get_or_insert_with(|| filled(f.width * f.height, 255));
                    for (v, &k) in a.iter_mut().zip(m.iter()) {
                        let k = if inv { 255 - k } else { k } as u32;
                        *v = ((*v as u32 * k + 127) / 255) as u8;
                    }
                }
                Step::Scroll(x, y) => scroll(&mut f, *x as f64 * t, *y as f64 * t),
            }
        }
        f
    }
}

impl Step {
    /// A step the GPU runs the same way on 8-bit and 16-bit pictures (its picture's size and
    /// time are put in by [`Chain::steps_at`]).
    fn gpu_any_depth(&self) -> GpuStep {
        match self {
            // The amount × 256, as `sharpen` takes it.
            Step::Sharpen(k) => GpuStep::new(5, 255, vec![(k * 256.0) as i32 as u32]),
            Step::Mask(_) => GpuStep::new(6, 255, vec![0]),
            Step::Scroll(..) => GpuStep::new(7, 255, vec![0]),
            _ => unreachable!("a step with tables for each depth"),
        }
    }
}

/// A copy to filter (reconstructed first if it came as coefficients): its Y, Cb and Cr
/// shared until a filter writes to them (then copied, in pooled memory, as they were here
/// before), its alpha copied.
fn copy(f: &Frame) -> Frame {
    if f.deferred() {
        return f.pixels();
    }
    f.clone()
}

/// `len` bytes of `v`, in pooled memory.
fn filled(len: usize, v: u8) -> Vec<u8> {
    let mut b = Plane::buffer(len);
    b.fill(v);
    b
}

/// 0 below `at`, 1 from `at + width`, smoothly between.
fn ramp(v: f32, at: f32, width: f32) -> f32 {
    if width <= 0.0 {
        return if v >= at { 1.0 } else { 0.0 };
    }
    let t = ((v - at) / width).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// A picture's rows, a band of them to a thread (a 4:2:0 picture's in pairs: the band's
/// chroma rows are its own, [`Sampling::chroma_row`] of its rows counted from its first).
struct Rows<'a> {
    width: usize,
    /// How the chroma is laid out.
    sampling: Sampling,
    y: &'a mut [u8],
    cb: &'a mut [u8],
    cr: &'a mut [u8],
    /// Empty when the picture has no alpha.
    a: &'a mut [u8],
}

/// Runs `work` on bands of rows in parallel (one band on a small picture).
fn par_rows(f: &mut Frame, work: impl Fn(Rows) + Sync) {
    let (w, h) = (f.width, f.height);
    let cw = Frame::chroma_width(w);
    let threads = if w * h < 400_000 {
        1
    } else {
        crate::par::threads()
    };
    let band = h.div_ceil(threads).max(1);
    // (A 4:2:0 band an even number of rows, half as many of chroma.)
    let (band, cband) = match f.sampling {
        Sampling::S422 => (band, band),
        Sampling::S420 => (band.div_ceil(2) * 2, band.div_ceil(2)),
    };
    let sampling = f.sampling;
    let mut no_alpha: Vec<u8> = Vec::new();
    let ([fy, fcb, fcr], fa) = f.planes_alpha_mut();
    let a: &mut [u8] = fa.unwrap_or(&mut no_alpha);
    let has_a = !a.is_empty();
    let work = &work;
    crate::par::scope(|s| {
        let mut ys = fy.chunks_mut(band * w);
        let mut cbs = fcb.chunks_mut(cband * cw);
        let mut crs = fcr.chunks_mut(cband * cw);
        let mut as_ = a.chunks_mut(band * w);
        while let (Some(y), Some(cb), Some(cr)) = (ys.next(), cbs.next(), crs.next()) {
            let a = if has_a {
                as_.next().unwrap_or_default()
            } else {
                &mut []
            };
            let r = Rows {
                width: w,
                sampling,
                y,
                cb,
                cr,
                a,
            };
            if threads == 1 {
                work(r);
            } else {
                s.spawn(move || work(r));
            }
        }
    });
}

/// The picture's alpha times `cover(y, cb, cr)` per pixel (each pixel with its chroma
/// sample's chroma); a picture without alpha takes the coverage as it.
fn key_by(f: &mut Frame, cover: impl Fn(u8, u8, u8) -> u8 + Sync) {
    let had = f.a.is_some();
    if !had {
        f.a = Some(Plane::buffer(f.width * f.height));
    }
    par_rows(f, |r| {
        let w = r.width;
        let cw = Frame::chroma_width(w);
        for row in 0..r.y.len() / w {
            let c = r.sampling.chroma_row(row);
            let (cb, cr) = (&r.cb[c * cw..(c + 1) * cw], &r.cr[c * cw..(c + 1) * cw]);
            let (y, a) = (
                &r.y[row * w..(row + 1) * w],
                &mut r.a[row * w..(row + 1) * w],
            );
            for (x, (a, &y)) in a.iter_mut().zip(y).enumerate() {
                let k = cover(y, cb[x / 2], cr[x / 2]);
                *a = if had {
                    ((*a as u32 * k as u32 + 127) / 255) as u8
                } else {
                    k
                };
            }
        }
    });
}

/// A chroma key by its table: coverage at each chroma sample (between two for an odd
/// pixel), the spill taken out of the chroma.
fn chroma_key(f: &mut Frame, t: &[[u8; 3]]) {
    let had = f.a.is_some();
    if !had {
        f.a = Some(Plane::buffer(f.width * f.height));
    }
    par_rows(f, |r| {
        let w = r.width;
        let cw = Frame::chroma_width(w);
        let mut cover = vec![0u8; cw];
        for row in 0..r.y.len() / w {
            let (cb, cr) = (
                &mut r.cb[row * cw..(row + 1) * cw],
                &mut r.cr[row * cw..(row + 1) * cw],
            );
            for ((k, b), c) in cover.iter_mut().zip(cb.iter_mut()).zip(cr.iter_mut()) {
                let [a, nb, nc] = t[(*b as usize) << 8 | *c as usize];
                *k = a;
                *b = nb;
                *c = nc;
            }
            let a = &mut r.a[row * w..(row + 1) * w];
            for (x, a) in a.iter_mut().enumerate() {
                let c = x / 2;
                let k = if x % 2 == 1 && c + 1 < cw {
                    (cover[c] as u16 + cover[c + 1] as u16).div_ceil(2) as u8
                } else {
                    cover[c]
                };
                *a = if had {
                    ((*a as u32 * k as u32 + 127) / 255) as u8
                } else {
                    k
                };
            }
        }
    });
}

/// Through a table by (Y, Cb/4, Cr/4): each pixel its luma (an odd pixel with the chroma
/// between its two samples), each chroma sample the mean of its two pixels'.
fn lut(f: &mut Frame, t: &[[u8; 3]]) {
    let at = |y: u8, b: u8, c: u8| t[(y as usize) << 12 | (b as usize >> 2) << 6 | c as usize >> 2];
    par_rows(f, |r| {
        let w = r.width;
        let cw = Frame::chroma_width(w);
        for row in 0..r.y.len() / w {
            let (cb, cr) = (
                &mut r.cb[row * cw..(row + 1) * cw],
                &mut r.cr[row * cw..(row + 1) * cw],
            );
            let y = &mut r.y[row * w..(row + 1) * w];
            for c in 0..cw {
                let x0 = 2 * c;
                let (b0, c0) = (cb[c], cr[c]);
                let (b1, c1) = if c + 1 < cw {
                    (
                        (b0 as u16 + cb[c + 1] as u16).div_ceil(2) as u8,
                        (c0 as u16 + cr[c + 1] as u16).div_ceil(2) as u8,
                    )
                } else {
                    (b0, c0)
                };
                let p = at(y[x0], b0, c0);
                y[x0] = p[0];
                if x0 + 1 < w {
                    let q = at(y[x0 + 1], b1, c1);
                    y[x0 + 1] = q[0];
                    cb[c] = (p[1] as u16 + q[1] as u16).div_ceil(2) as u8;
                    cr[c] = (p[2] as u16 + q[2] as u16).div_ceil(2) as u8;
                } else {
                    cb[c] = p[1];
                    cr[c] = p[2];
                }
            }
        }
    });
}

/// Unsharp masking on luma: each sample pushed away from its 3×3 mean by `k`.
fn sharpen(f: &mut Frame, k: f32) {
    let (w, h) = (f.width, f.height);
    if w < 3 || h < 3 {
        return;
    }
    let src = {
        let mut v = Plane::buffer(f.y().len());
        v.copy_from_slice(f.y());
        v
    };
    let kk = (k * 256.0) as i32;
    let rows_each = h.div_ceil(8).max(1);
    let fy = f.y_mut();
    crate::par::scope(|s| {
        for (band, out) in fy.chunks_mut(rows_each * w).enumerate() {
            let src = &src;
            s.spawn(move || {
                // Each row's sums of three across, then three of those down.
                let across = |y: usize, o: &mut [i32]| {
                    let r = &src[y * w..(y + 1) * w];
                    for x in 1..w - 1 {
                        o[x] = r[x - 1] as i32 + r[x] as i32 + r[x + 1] as i32;
                    }
                };
                // Rolled down a row at a time: each row summed across once.
                let (mut up, mut mid, mut down) = (vec![0i32; w], vec![0i32; w], vec![0i32; w]);
                let mut have = None;
                for (i, row) in out.chunks_mut(w).enumerate() {
                    let y = band * rows_each + i;
                    if y == 0 || y == h - 1 {
                        continue;
                    }
                    if have == Some(y - 1) {
                        std::mem::swap(&mut up, &mut mid);
                        std::mem::swap(&mut mid, &mut down);
                    } else {
                        across(y - 1, &mut up);
                        across(y, &mut mid);
                    }
                    across(y + 1, &mut down);
                    have = Some(y);
                    let s = &src[y * w..(y + 1) * w];
                    for x in 1..w - 1 {
                        let v = s[x] as i32;
                        let d = v - (up[x] + mid[x] + down[x] + 4) / 9;
                        row[x] = (v + ((d * kk) >> 8)).clamp(1, 254) as u8;
                    }
                }
            });
        }
    });
    Plane {
        width: 0,
        height: 0,
        data: src,
    }
    .recycle();
}

/// How far `fx`, `fy` frames (wrapping) move a `w` × `h` picture: pixels to the right (an
/// even number) and rows down.
fn shift(fx: f64, fy: f64, w: usize, h: usize) -> (usize, usize) {
    (
        ((fx.rem_euclid(1.0) * w as f64) as usize / 2 * 2) % w.max(1),
        (fy.rem_euclid(1.0) * h as f64) as usize % h.max(1),
    )
}

/// Moved round by `fx`, `fy` frames ([`shift`]).
fn scroll(f: &mut Frame, fx: f64, fy: f64) {
    let (w, h) = (f.width, f.height);
    if w == 0 || h == 0 {
        return;
    }
    let cw = Frame::chroma_width(w);
    let (dx, dy) = shift(fx, fy, w, h);
    // A plane moved (into new memory; none: it doesn't move).
    let moved = |p: &[u8], pw: usize, sx: usize| -> Option<Vec<u8>> {
        if sx == 0 && dy == 0 {
            return None;
        }
        let mut out = Plane::buffer(p.len());
        for row in 0..h {
            let to = (row + dy) % h;
            let (s, d) = (
                &p[row * pw..(row + 1) * pw],
                &mut out[to * pw..(to + 1) * pw],
            );
            d[sx..].copy_from_slice(&s[..pw - sx]);
            d[..sx].copy_from_slice(&s[pw - sx..]);
        }
        Some(out)
    };
    let sc = (dx / 2).min(cw);
    let (y, cb, cr) = (
        moved(f.y(), w, dx),
        moved(f.cb(), cw, sc),
        moved(f.cr(), cw, sc),
    );
    if y.is_some() || cb.is_some() || cr.is_some() {
        // (The three move together; one that didn't is kept as it was.)
        let keep = |m: Option<Vec<u8>>, p: &[u8]| m.unwrap_or_else(|| p.to_vec());
        let (y, cb, cr) = (keep(y, f.y()), keep(cb, f.cb()), keep(cr, f.cr()));
        // (The old planes go back to the decoder when they were this picture's own.)
        f.set_planes(y, cb, cr);
    }
    if let Some(a) = f.a.as_mut()
        && let Some(out) = moved(&a[..], w, dx)
    {
        let old = std::mem::replace(a, out);
        Plane {
            width: 0,
            height: 0,
            data: old,
        }
        .recycle();
    }
}

/// A `.cube` LUT: its table of RGB values (red fastest), 3D or 1D, over its domain.
struct Cube {
    size: usize,
    three_d: bool,
    min: [f32; 3],
    max: [f32; 3],
    data: Vec<[f32; 3]>,
}

impl Cube {
    fn parse(text: &str) -> Result<Cube, String> {
        let (mut size, mut three_d) = (0usize, true);
        let (mut min, mut max) = ([0.0f32; 3], [1.0f32; 3]);
        let mut data = Vec::new();
        let three = |it: &mut std::str::SplitWhitespace| -> Result<[f32; 3], String> {
            let mut v = [0.0; 3];
            for x in &mut v {
                *x = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or("a line of three numbers")?;
            }
            Ok(v)
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut it = line.split_whitespace();
            match it.next() {
                Some("LUT_3D_SIZE") => {
                    size = it
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or("LUT_3D_SIZE")?;
                    three_d = true;
                }
                Some("LUT_1D_SIZE") => {
                    size = it
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or("LUT_1D_SIZE")?;
                    three_d = false;
                }
                Some("DOMAIN_MIN") => min = three(&mut it)?,
                Some("DOMAIN_MAX") => max = three(&mut it)?,
                Some("TITLE") | Some("LUT_3D_INPUT_RANGE") | Some("LUT_1D_INPUT_RANGE") => {}
                Some(first) if first.parse::<f32>().is_ok() => {
                    let mut it = line.split_whitespace();
                    data.push(three(&mut it)?);
                }
                Some(_) => {}
                None => {}
            }
        }
        let want = if three_d {
            size.checked_pow(3)
        } else {
            Some(size)
        };
        if !(2..=256).contains(&size) || want != Some(data.len()) {
            return Err(format!(
                "not a .cube LUT (size {size}, {} entries)",
                data.len()
            ));
        }
        Ok(Cube {
            size,
            three_d,
            min,
            max,
            data,
        })
    }

    /// An RGB (0–1) through the LUT, trilinear (or each channel through a 1D one).
    fn map(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let pos = |i: usize| {
            let d = (self.max[i] - self.min[i]).max(1e-6);
            (((rgb[i] - self.min[i]) / d).clamp(0.0, 1.0) * (n - 1) as f32).min((n - 1) as f32)
        };
        if !self.three_d {
            let mut out = [0.0; 3];
            for (i, o) in out.iter_mut().enumerate() {
                let p = pos(i);
                let (a, t) = (p.floor() as usize, p.fract());
                let b = (a + 1).min(n - 1);
                *o = self.data[a][i] * (1.0 - t) + self.data[b][i] * t;
            }
            return out;
        }
        let (pr, pg, pb) = (pos(0), pos(1), pos(2));
        let (r0, g0, b0) = (
            pr.floor() as usize,
            pg.floor() as usize,
            pb.floor() as usize,
        );
        let (r1, g1, b1) = (
            (r0 + 1).min(n - 1),
            (g0 + 1).min(n - 1),
            (b0 + 1).min(n - 1),
        );
        let (tr, tg, tb) = (pr.fract(), pg.fract(), pb.fract());
        let at = |r: usize, g: usize, b: usize| self.data[r + n * (g + n * b)];
        let lerp = |a: [f32; 3], b: [f32; 3], t: f32| {
            [
                a[0] + (b[0] - a[0]) * t,
                a[1] + (b[1] - a[1]) * t,
                a[2] + (b[2] - a[2]) * t,
            ]
        };
        let c00 = lerp(at(r0, g0, b0), at(r1, g0, b0), tr);
        let c10 = lerp(at(r0, g1, b0), at(r1, g1, b0), tr);
        let c01 = lerp(at(r0, g0, b1), at(r1, g0, b1), tr);
        let c11 = lerp(at(r0, g1, b1), at(r1, g1, b1), tr);
        lerp(lerp(c00, c10, tg), lerp(c01, c11, tg), tb)
    }

    /// The LUT as a table by (Y, Cb/4, Cr/4) in the switcher's Y′CbCr (BT.709, limited),
    /// `amount` of it mixed with the input.
    fn ycc_table(&self, amount: f32) -> Vec<[u8; 3]> {
        let mut t = vec![[0u8; 3]; 256 * 64 * 64];
        let rows_each = 256 / 8;
        crate::par::scope(|s| {
            for (band, out) in t.chunks_mut(rows_each * 4096).enumerate() {
                s.spawn(move || {
                    for (i, o) in out.iter_mut().enumerate() {
                        let y = (band * rows_each + i / 4096) as f32;
                        let (cb, cr) = (
                            ((i / 64) % 64) as f32 * 4.0 + 1.5,
                            (i % 64) as f32 * 4.0 + 1.5,
                        );
                        let rgb = crate::frame::ycc_to_rgb(y, cb, cr).map(|v| v.clamp(0.0, 1.0));
                        let m = self.map(rgb);
                        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                        let c = Ycc::from_rgb(q(m[0]), q(m[1]), q(m[2]));
                        let mix = |a: f32, b: u8| (a + (b as f32 - a) * amount).round() as u8;
                        *o = [mix(y, c.0), mix(cb, c.1), mix(cr, c.2)];
                    }
                });
            }
        });
        t
    }

    /// The same table for 16-bit pictures, its values not rounded to 8 bits on the way: two
    /// words an entry, Y′ | Cb′ << 16 and Cr′.
    fn ycc_table16(&self, amount: f32) -> Vec<u32> {
        let ycc = idn_open_protocol::color::ColorConfig::default();
        let mut t = vec![0u32; 2 * 256 * 64 * 64];
        let rows_each = 256 / 8;
        crate::par::scope(|s| {
            for (band, out) in t.chunks_mut(2 * rows_each * 4096).enumerate() {
                s.spawn(move || {
                    for (i, o) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let from = [
                            (band * rows_each + i / 4096) as f32,
                            ((i / 64) % 64) as f32 * 4.0 + 1.5,
                            (i % 64) as f32 * 4.0 + 1.5,
                        ];
                        let rgb = crate::frame::ycc_to_rgb(from[0], from[1], from[2])
                            .map(|v| v.clamp(0.0, 1.0));
                        let to = ycc.rgb_to_ycbcr(self.map(rgb).map(|v| v.clamp(0.0, 1.0)));
                        let mix = |k: usize| word16(from[k] + (to[k] - from[k]) * amount);
                        *o = [mix(0) | mix(1) << 16, mix(2)];
                    }
                });
            }
        });
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_is_what_the_parser_takes() {
        let s = schema_json();
        let list = s["filters"].as_array().unwrap();
        assert_eq!(list.len(), 8);
        for f in list {
            // Each filter with no settings given: its defaults, as the schema says.
            let item = Item::from_json(&json!({"type": f["type"], "file": "x.cube"})).unwrap();
            let got = item.to_json();
            for st in f["settings"].as_array().unwrap() {
                let key = st["key"].as_str().unwrap();
                match st["kind"].as_str().unwrap() {
                    "number" => {
                        assert_eq!(got[key], st["default"], "{} {key}", f["type"]);
                        // Out of range: clamped to the schema's range.
                        let big =
                            Item::from_json(&json!({"type": f["type"], "file": "x", key: 1e6}))
                                .unwrap()
                                .to_json();
                        assert_eq!(big[key], st["max"], "{} {key}", f["type"]);
                    }
                    "check" => assert_eq!(got[key], st["default"]),
                    "colour" => assert_eq!(
                        got[key].as_str().unwrap().to_lowercase()[..3],
                        st["default"].as_str().unwrap()[..3]
                    ),
                    _ => {}
                }
            }
        }
    }

    fn chain(v: Value) -> Chain {
        Chain::new(items_from_json(&v).unwrap(), None).unwrap()
    }

    /// Green on the left half, a skin tone on the right.
    fn screen() -> Frame {
        let (w, h) = (64, 8);
        let mut f = Frame::solid(w, h, Ycc::from_rgb(0, 200, 0));
        let skin = Ycc::from_rgb(220, 170, 140);
        let [y, cb, cr] = f.planes_mut();
        for row in 0..h {
            for x in w / 2..w {
                y[row * w + x] = skin.0;
            }
            for c in w / 4..w / 2 {
                cb[row * (w / 2) + c] = skin.1;
                cr[row * (w / 2) + c] = skin.2;
            }
        }
        f
    }

    #[test]
    fn chroma_key_takes_out_the_green_only() {
        let f = chain(json!([{"type": "chroma_key"}])).apply(&screen(), 0.0);
        let a = f.a.as_ref().unwrap();
        assert_eq!(a[4 * 64 + 4], 0, "the screen");
        assert_eq!(a[4 * 64 + 50], 255, "the person");
        // Off: nothing changes.
        let off = chain(json!([{"type": "chroma_key", "on": false}]));
        assert!(off.is_empty());
        assert_eq!(off.apply(&screen(), 0.0), screen());
    }

    #[test]
    fn colour_and_luma_keys() {
        let f = chain(json!([{"type": "colour_key", "colour": "#00c800"}])).apply(&screen(), 0.0);
        assert_eq!(f.a.as_ref().unwrap()[4 * 64 + 4], 0);
        // Graphics on black: the black goes.
        let mut g = Frame::black(64, 8);
        for v in &mut g.y_mut()[..32] {
            *v = 235;
        }
        let f = chain(json!([{"type": "luma_key", "min": 0.1, "min_smooth": 0.05}])).apply(&g, 0.0);
        let a = f.a.as_ref().unwrap();
        assert_eq!((a[0], a[100]), (255, 0));
    }

    #[test]
    fn correction_moves_luma_and_chroma() {
        let grey = Frame::solid(16, 4, Ycc(126, 140, 120));
        let f = chain(json!([{"type": "correct", "brightness": 0.2}])).apply(&grey, 0.0);
        assert!(f.y()[0] > 160, "{}", f.y()[0]);
        let f = chain(json!([{"type": "correct", "saturation": 0.0}])).apply(&grey, 0.0);
        assert_eq!((f.cb()[0], f.cr()[0]), (128, 128));
        let f = chain(json!([{"type": "correct", "opacity": 0.5}])).apply(&grey, 0.0);
        assert_eq!(f.a.as_ref().unwrap()[0], 128);
    }

    #[test]
    fn a_cube_lut() {
        // An identity 2×2×2 LUT, then one that inverts.
        let dir = idn_common::testing::TempDir::new("idn-lut");
        let mut id = String::from("LUT_3D_SIZE 2\n");
        let mut inv = id.clone();
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    id += &format!("{r} {g} {b}\n");
                    inv += &format!("{} {} {}\n", 1 - r, 1 - g, 1 - b);
                }
            }
        }
        std::fs::write(dir.join("id.cube"), id).unwrap();
        std::fs::write(dir.join("inv.cube"), inv).unwrap();
        let pic = Frame::solid(16, 4, Ycc::from_rgb(200, 60, 30));
        let f = chain(json!([{"type": "lut", "file": dir.join("id.cube")}])).apply(&pic, 0.0);
        let close = |a: u8, b: u8| (a as i32 - b as i32).abs() <= 3;
        assert!(
            close(f.y()[0], pic.y()[0])
                && close(f.cb()[0], pic.cb()[0])
                && close(f.cr()[0], pic.cr()[0])
        );
        let f = chain(json!([{"type": "lut", "file": dir.join("inv.cube")}])).apply(&pic, 0.0);
        let want = Ycc::from_rgb(55, 195, 225);
        assert!(
            close(f.y()[0], want.0) && close(f.cb()[0], want.1) && close(f.cr()[0], want.2),
            "{:?}",
            (f.y()[0], f.cb()[0], f.cr()[0], want)
        );
        assert!(
            Chain::new(
                items_from_json(&json!([{"type": "lut", "file": dir.join("nope.cube")}])).unwrap(),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn mask_scroll_and_sharpen() {
        // A mask whose left half is white: only the left half shows.
        let mut m = Frame::black(32, 4);
        let my = m.y_mut();
        for row in 0..4 {
            for x in 0..16 {
                my[row * 32 + x] = 235;
            }
        }
        let load = move |_: &str| Ok(m.clone());
        let c = Chain::new(
            items_from_json(&json!([{"type": "mask", "file": "m.png"}])).unwrap(),
            Some(&load),
        )
        .unwrap();
        let f = c.apply(&Frame::solid(64, 8, Ycc::WHITE), 0.0);
        let a = f.a.as_ref().unwrap();
        assert_eq!((a[2], a[60]), (255, 0));
        // A quarter of a frame a second, after 1 s: column 0 is now column 16.
        let mut p = Frame::black(64, 2);
        p.y_mut()[0] = 200;
        let s = chain(json!([{"type": "scroll", "x": 0.25}]));
        assert!(s.animated());
        assert_eq!(s.apply(&p, 1.0).y()[16], 200);
        // Sharpening steepens an edge.
        let mut e = Frame::solid(16, 8, Ycc(100, 128, 128));
        let ey = e.y_mut();
        for row in 0..8 {
            for x in 8..16 {
                ey[row * 16 + x] = 150;
            }
        }
        let f = chain(json!([{"type": "sharpen", "amount": 1.0}])).apply(&e, 0.0);
        assert!(f.y()[4 * 16 + 7] < 100 && f.y()[4 * 16 + 8] > 150);
    }

    /// The tables for 16-bit pictures are the 8-bit ones with their fractions: each value
    /// within the rounding of its 8-bit one (a LUT's was rounded three times on its way).
    #[test]
    fn tables_for_16_bits_are_the_8_bit_ones_unrounded() {
        let dir = idn_common::testing::TempDir::new("idn-lut-16");
        let mut cube = String::from("LUT_3D_SIZE 2\n");
        for i in 0..8 {
            let (r, g, b) = ((i & 1) as f32, (i >> 1 & 1) as f32, (i >> 2) as f32);
            cube += &format!("{} {} {}\n", 1.0 - r, 0.2 + 0.6 * g, b * 0.9);
        }
        let file = dir.join("some.cube");
        std::fs::write(&file, cube).unwrap();
        let c = chain(json!([
            {"type": "correct", "gamma": 1.4, "contrast": 0.3, "saturation": 1.3, "hue": 20},
            {"type": "lut", "file": file, "amount": 0.7},
            {"type": "chroma_key", "similarity": 0.3, "smoothness": 0.2},
            {"type": "colour_key", "colour": "#3060a0", "smoothness": 0.2},
            {"type": "luma_key", "min": 0.2, "min_smooth": 0.3, "max": 0.9},
        ]));
        let (eight, sixteen) = (c.gpu_steps((8, 8), 0.0), c.gpu_steps16((8, 8), 0.0));
        assert_eq!((eight.len(), sixteen.len()), (5, 5));
        // Each word's values, in 8-bit levels.
        let bytes = |t: &[u32], n: usize| -> Vec<Vec<f64>> {
            t.iter()
                .map(|v| (0..n).map(|k| f64::from(v >> (8 * k) & 255)).collect())
                .collect()
        };
        let level = |v: u32| f64::from(v) / 256.0;
        let two = |v: &u32| vec![level(v & 0xffff), level(v >> 16)];
        let near = |a: &[Vec<f64>], b: &[Vec<f64>], by: f64, what: &str| {
            assert_eq!(a.len(), b.len(), "{what}");
            for (i, (p, q)) in a.iter().zip(b).enumerate() {
                assert_eq!(p.len(), q.len(), "{what}");
                let far = p.iter().zip(q).any(|(x, y)| (x - y).abs() > by);
                assert!(!far, "{what} {i}: {p:?} for {q:?}");
            }
        };
        let half = 0.502;
        let (e, s) = (&eight[0].table, &sixteen[0].table);
        let luma: Vec<_> = s[..256].iter().map(|&v| vec![level(v)]).collect();
        near(&luma, &bytes(&e[..256], 1), half, "corrected luma");
        let chroma: Vec<_> = s[256..].iter().map(two).collect();
        near(&chroma, &bytes(&e[256..], 2), half, "corrected chroma");
        let lut: Vec<_> = (sixteen[1].table.as_chunks::<2>().0.iter())
            .map(|[a, b]| vec![level(a & 0xffff), level(a >> 16), level(*b)])
            .collect();
        near(&lut, &bytes(&eight[1].table, 3), 1.6, "LUT");
        let (chromas, covers) = sixteen[2].table.split_at(65536);
        let keyed: Vec<_> = (covers.iter().zip(chromas))
            .map(|(&k, c)| vec![level(k), level(c & 0xffff), level(c >> 16)])
            .collect();
        near(&keyed, &bytes(&eight[2].table, 3), half, "chroma key");
        for (k, what) in [(3, "colour key"), (4, "luma key")] {
            let cover: Vec<_> = (sixteen[k].table.iter()).map(|&v| vec![level(v)]).collect();
            near(&cover, &bytes(&eight[k].table, 1), half, what);
        }
    }

    /// A mask and a scroll as the GPU gets them: the coverage at the picture's size (made
    /// once for it), turned over where the mask is, and the pixels moved by then.
    #[test]
    fn a_mask_and_a_scroll_for_the_gpu() {
        let mut m = Frame::black(6, 1);
        m.a = Some(vec![0, 1, 2, 3, 254, 255]);
        let load = move |_: &str| Ok(m.clone());
        let of = |invert: bool| {
            let v = json!([{"type": "mask", "file": "m.png", "invert": invert},
                           {"type": "scroll", "x": 0.5, "y": -0.25}]);
            Chain::new(items_from_json(&v).unwrap(), Some(&load)).unwrap()
        };
        let c = of(false);
        let at = |t| c.gpu_steps((6, 1), t);
        assert_eq!(at(0.0)[0].table[..], [0x0302_0100, 0xfffe]);
        assert!(Arc::ptr_eq(&at(0.0)[0].table, &at(1.0)[0].table));
        assert!(Arc::ptr_eq(
            &at(0.0)[0].table,
            &c.gpu_steps16((6, 1), 0.0)[0].table
        ));
        assert_eq!(
            of(true).gpu_steps((6, 1), 0.0)[0].table[..],
            [0xfcfd_feff, 0x0001]
        );
        assert_eq!(c.gpu_steps((100, 8), 0.0)[0].table.len(), 200);
        let moved = |t| c.gpu_steps((100, 8), t)[1].shift;
        assert_eq!((moved(0.0), moved(1.0)), ([0, 0], [50, 6]));
        assert!(at(0.0)[0].gives_alpha() && !at(0.0)[1].gives_alpha());
    }

    #[test]
    fn json_round_trip() {
        let v = json!([
            {"type": "chroma_key", "colour": "#0000ff", "similarity": 0.3, "on": false},
            {"type": "correct", "gamma": 1.2, "hue": 10},
            {"type": "scroll", "x": -0.1},
        ]);
        let items = items_from_json(&v).unwrap();
        let back: Vec<Value> = items.iter().map(Item::to_json).collect();
        assert_eq!(items_from_json(&Value::Array(back)).unwrap(), items);
        assert!(items_from_json(&json!([{"type": "blur"}])).is_err());
    }

    /// §S.2a: a 4:2:0 picture through the filters comes out 4:2:0, the filters on its 4:2:2
    /// form averaged down, to the bit: those sample by sample on its own rows (in bands in
    /// parallel: a picture large enough, an odd height), a chroma key and a scroll by way
    /// of 4:2:2.
    #[test]
    fn a_420_picture_filters_as_its_422_form() {
        let (w, h) = (1000, 405);
        let f = crate::frame::varied(w, h, 7, false).into_420();
        for v in [
            json!([
                {"type": "correct", "brightness": 0.1, "saturation": 1.4, "hue": 12},
                {"type": "luma_key", "min": 0.1, "min_smooth": 0.05},
                {"type": "sharpen", "amount": 0.5},
            ]),
            json!([
                {"type": "chroma_key", "colour": "#00ff00", "similarity": 0.3},
                {"type": "scroll", "x": 0.1, "y": 0.13},
            ]),
        ] {
            let c = chain(v);
            let got = c.apply(&f, 1.0);
            assert_eq!(got.sampling, Sampling::S420);
            assert_eq!(got, c.apply(&f.clone().into_422(), 1.0).into_420());
        }
    }
}
