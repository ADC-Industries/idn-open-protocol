//! The effect's colours against the library's, without a GPU or OBS's renderer: the
//! effect's own text is worked out here on the CPU, one pixel at a time, and compared with
//! the library's conversion on the CPU for a table of colours.

use super::effect;
use crate::convert::ColorParams;
use idn_open_protocol::color::{self, AlphaMode, ColorConfig, Matrix, Primaries, Transfer};
use idn_open_protocol::shq::Plane;
use idn_plugin_kit::{ColorSpace, FrameFormat, PixelFormat, Range};
use std::collections::HashMap;

/// A number (one part) or a vector.
type Value = Vec<f32>;

/// The effect as text cut into words and signs, and where its functions are. It knows the
/// part of the language the pixel shaders are written in, and fails at anything else.
struct Effect {
    words: Vec<String>,
    /// By name: the parameters, and the first word of the body.
    functions: HashMap<String, (Vec<String>, usize)>,
    uniforms: HashMap<String, Value>,
}

impl Effect {
    fn new(text: &str) -> Effect {
        let words = words(text);
        let mut functions = HashMap::new();
        let mut at = 0;
        while at < words.len() {
            // `TYPE NAME(TYPE PARAMETER, …)`, then perhaps `: MEANING`, then the body.
            if words.get(at + 2).is_some_and(|w| w == "(") {
                let end = at + position(&words[at..], ")");
                let parameters = words[at + 3..end]
                    .split(|w| w == ",")
                    .filter_map(|p| p.get(1).cloned())
                    .collect();
                let body = end + position(&words[end..], "{");
                functions.insert(words[at + 1].clone(), (parameters, body + 1));
                at = after_block(&words, body);
            } else if words[at] == "{" {
                at = after_block(&words, at);
            } else {
                at += 1;
            }
        }
        Effect {
            words,
            functions,
            uniforms: HashMap::new(),
        }
    }

    fn set(&mut self, name: &str, value: &[f32]) {
        assert!(
            self.words.iter().any(|w| w == name),
            "the effect has no {name}"
        );
        self.uniforms.insert(name.into(), value.to_vec());
    }

    /// The pixel shader of technique `name`.
    fn pixel_shader(&self, name: &str) -> &str {
        let at = self
            .words
            .windows(2)
            .position(|w| w[0] == "technique" && w[1] == name)
            .unwrap_or_else(|| panic!("no technique {name}"));
        let at = at + position(&self.words[at..], "pixel_shader");
        &self.words[at + 2]
    }

    /// The effect's function `name`, or one of the language's own.
    fn call(&self, name: &str, given: Vec<Value>) -> Value {
        match (name, given.as_slice()) {
            ("float2" | "float3" | "float4", _) => given.concat(),
            ("dot", [a, b]) => {
                assert_eq!(a.len(), b.len(), "dot");
                vec![a.iter().zip(b).map(|(a, b)| a * b).sum()]
            }
            ("pow", [a, b]) => each(a, b, f32::powf),
            ("min", [a, b]) => each(a, b, f32::min),
            ("max", [a, b]) => each(a, b, f32::max),
            ("clamp", [v, low, high]) => each(&each(v, low, f32::max), high, f32::min),
            ("exp", [v]) => v.iter().map(|v| v.exp()).collect(),
            _ => {
                let (parameters, body) = self
                    .functions
                    .get(name)
                    .unwrap_or_else(|| panic!("the effect calls {name}, not known here"));
                assert_eq!(parameters.len(), given.len(), "{name}");
                let mut run = Run {
                    effect: self,
                    names: parameters.iter().cloned().zip(given).collect(),
                    at: *body,
                };
                loop {
                    if let Some(v) = run.statement() {
                        return v;
                    }
                }
            }
        }
    }

    /// The pixel technique `name` draws, in 8 bits.
    fn pixel(&self, name: &str) -> [u8; 3] {
        let out = self.call(self.pixel_shader(name), vec![vec![0.0, 0.0]]);
        assert_eq!((out.len(), out[3]), (4, 1.0), "opaque");
        [out[0], out[1], out[2]].map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8)
    }
}

/// The text's words, numbers and signs, without comments and spaces.
fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or_default();
        let mut rest = line.trim_start();
        while let Some(first) = rest.chars().next() {
            let number = first.is_ascii_digit();
            let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || (number && c == '.');
            let n = if word(first) {
                rest.find(|c: char| !word(c)).unwrap_or(rest.len())
            } else if ["<=", ">=", "==", "!="].iter().any(|s| rest.starts_with(s)) {
                2
            } else {
                first.len_utf8()
            };
            out.push(rest[..n].to_owned());
            rest = rest[n..].trim_start();
        }
    }
    out
}

fn position(words: &[String], word: &str) -> usize {
    words
        .iter()
        .position(|w| w == word)
        .unwrap_or_else(|| panic!("no {word:?} in the effect"))
}

/// The word after the block that opens at `open`.
fn after_block(words: &[String], open: usize) -> usize {
    let mut depth = 0;
    for (i, w) in words.iter().enumerate().skip(open) {
        match w.as_str() {
            "{" => depth += 1,
            "}" => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    panic!("a block without an end in the effect");
}

/// `f` part by part; a number goes with every part of a vector.
fn each(a: &[f32], b: &[f32], f: impl Fn(f32, f32) -> f32) -> Value {
    let n = a.len().max(b.len());
    let part = |v: &[f32], i: usize| if v.len() == 1 { v[0] } else { v[i] };
    (0..n).map(|i| f(part(a, i), part(b, i))).collect()
}

/// One call of a function of the effect, worked out as it is read.
struct Run<'a> {
    effect: &'a Effect,
    names: HashMap<String, Value>,
    at: usize,
}

impl<'a> Run<'a> {
    fn peek(&self) -> &'a str {
        let effect: &'a Effect = self.effect;
        &effect.words[self.at]
    }

    fn word(&mut self) -> &'a str {
        let w = self.peek();
        self.at += 1;
        w
    }

    fn expect(&mut self, word: &str) {
        let at = self.at;
        assert_eq!(self.word(), word, "word {at} of the effect");
    }

    /// One statement; the value, if it returned one.
    fn statement(&mut self) -> Option<Value> {
        match self.peek() {
            "return" => {
                self.at += 1;
                let v = self.expression();
                self.expect(";");
                return Some(v);
            }
            "if" => {
                self.at += 1;
                self.expect("(");
                let holds = self.expression()[0] != 0.0;
                self.expect(")");
                let block = self.peek() == "{";
                if !holds {
                    self.at = if block {
                        after_block(&self.effect.words, self.at)
                    } else {
                        self.at + position(&self.effect.words[self.at..], ";") + 1
                    };
                } else if block {
                    self.at += 1;
                    while self.peek() != "}" {
                        if let Some(v) = self.statement() {
                            return Some(v);
                        }
                    }
                    self.at += 1;
                } else {
                    return self.statement();
                }
            }
            first => {
                // `TYPE NAME = …;` or `NAME = …;`.
                if matches!(first, "float" | "float2" | "float3" | "float4") {
                    self.at += 1;
                }
                let name = self.word();
                self.expect("=");
                let v = self.expression();
                self.expect(";");
                self.names.insert(name.to_owned(), v);
            }
        }
        None
    }

    fn expression(&mut self) -> Value {
        let a = self.sum();
        let holds: fn(f32, f32) -> bool = match self.peek() {
            "<=" => |a, b| a <= b,
            ">=" => |a, b| a >= b,
            "<" => |a, b| a < b,
            ">" => |a, b| a > b,
            _ => return a,
        };
        self.at += 1;
        let b = self.sum();
        vec![f32::from(holds(a[0], b[0]))]
    }

    fn sum(&mut self) -> Value {
        let mut a = self.product();
        loop {
            let f: fn(f32, f32) -> f32 = match self.peek() {
                "+" => |a, b| a + b,
                "-" => |a, b| a - b,
                _ => return a,
            };
            self.at += 1;
            let b = self.product();
            a = each(&a, &b, f);
        }
    }

    fn product(&mut self) -> Value {
        let mut a = self.value();
        loop {
            let f: fn(f32, f32) -> f32 = match self.peek() {
                "*" => |a, b| a * b,
                "/" => |a, b| a / b,
                _ => return a,
            };
            self.at += 1;
            let b = self.value();
            a = each(&a, &b, f);
        }
    }

    fn value(&mut self) -> Value {
        let word = self.word();
        let mut v = if word == "-" {
            return self.value().iter().map(|v| -v).collect();
        } else if word == "(" {
            let v = self.expression();
            self.expect(")");
            v
        } else if word.starts_with(|c: char| c.is_ascii_digit()) {
            vec![word.parse::<f32>().expect("a number")]
        } else if self.peek() == "(" {
            let given = self.given();
            self.effect.call(word, given)
        } else {
            self.names
                .get(word)
                .or_else(|| self.effect.uniforms.get(word))
                .unwrap_or_else(|| panic!("the effect reads {word}, not set here"))
                .clone()
        };
        while self.peek() == "." {
            self.at += 1;
            match self.word() {
                // A texture is its one sample here, wherever it is read.
                "Sample" => {
                    self.given();
                }
                // (The pixel's place is all of its input that is used.)
                "uv" => {}
                part => {
                    let i = "rgba".find(part).expect("a part of a vector");
                    v = vec![v[i]];
                }
            }
        }
        v
    }

    /// What a call is given, its brackets read too.
    fn given(&mut self) -> Vec<Value> {
        self.expect("(");
        let mut out = Vec::new();
        loop {
            out.push(self.expression());
            match self.word() {
                "," => {}
                ")" => return out,
                other => panic!("{other:?} in a call of the effect"),
            }
        }
    }
}

/// The effect with one sample of each plane, and OBS's colour matrix (its rows) and ranges.
fn with_sample(sample: [u8; 3], rows: &[f32], low: [f32; 3], high: [f32; 3]) -> Effect {
    let mut fx = Effect::new(&effect());
    fx.set("def_sampler", &[0.0]);
    for (name, v) in ["tex_y", "tex_u", "tex_v"].iter().zip(sample) {
        fx.set(name, &[f32::from(v) / 255.0]);
    }
    for (r, name) in ["color_vec0", "color_vec1", "color_vec2"]
        .iter()
        .enumerate()
    {
        fx.set(name, &rows[4 * r..4 * r + 4]);
    }
    fx.set("color_range_min", &low);
    fx.set("color_range_max", &high);
    fx
}

/// The library's own matrix for `cfg` in the form OBS gives its own: a row for each of R',
/// G' and B', for samples from 0 to 1 and a 1.
fn library_rows(cfg: &ColorConfig) -> [f32; 12] {
    let zero = cfg.ycbcr_to_rgb(0.0, 0.0, 0.0);
    let one = [
        cfg.ycbcr_to_rgb(255.0, 0.0, 0.0),
        cfg.ycbcr_to_rgb(0.0, 255.0, 0.0),
        cfg.ycbcr_to_rgb(0.0, 0.0, 255.0),
    ];
    std::array::from_fn(|i| {
        let (row, column) = (i / 4, i % 4);
        match one.get(column) {
            Some(v) => v[row] - zero[row],
            None => zero[row],
        }
    })
}

/// The library's pixel for one colour (tone-mapped when `cfg` is HDR).
fn library_pixel(sample: [u8; 3], cfg: &ColorConfig) -> [u8; 3] {
    let planes: Vec<Plane> = sample
        .iter()
        .map(|&v| Plane {
            width: 2,
            height: 2,
            data: vec![v; 4],
        })
        .collect();
    let out = color::planes_to_rgba(&planes, 2, 2, AlphaMode::Opaque, cfg);
    [out[0], out[1], out[2]]
}

/// sRGB-encoded 8 bits to linear light (1.0: white).
fn linear(v: u8) -> f64 {
    let e = f64::from(v) / 255.0;
    if e <= 0.04045 {
        e / 12.92
    } else {
        ((e + 0.055) / 1.055).powf(2.4)
    }
}

/// Greys from black to white, then colours (Y', Cb, Cr), all inside limited range.
const COLOURS: [[u8; 3]; 19] = [
    [16, 128, 128],
    [24, 128, 128],
    [40, 128, 128],
    [64, 128, 128],
    [90, 128, 128],
    [128, 128, 128],
    [144, 128, 128],
    [180, 128, 128],
    [210, 128, 128],
    [235, 128, 128],
    [60, 110, 150],
    [100, 90, 160],
    [120, 150, 110],
    [150, 100, 140],
    [180, 140, 120],
    [81, 90, 240],
    [145, 54, 34],
    [41, 240, 110],
    [200, 128, 140],
];

/// The effect's tone map against the library's, each with the library's matrix: PQ and HLG,
/// BT.2020 and BT.709 primaries, both ranges, three SDR whites. Greys within two levels;
/// colours within 0.02 of white in linear light (the library's tables alone may be 0.015
/// from the exact sums, and near black, where the change of primaries all but cancels a
/// channel, that is many levels).
#[test]
fn hdr_is_tone_mapped_as_the_library_does() {
    for (transfer, technique) in [(Transfer::Pq, "DrawPQ"), (Transfer::Hlg, "DrawHLG")] {
        for primaries in [Primaries::Bt2020, Primaries::Bt709] {
            for limited in [true, false] {
                for white in [80.0f32, 203.0, 1000.0] {
                    let cfg = ColorConfig {
                        matrix: Matrix::Bt2020,
                        limited,
                        transfer,
                        primaries,
                        sdr_white_nits: white,
                        ..Default::default()
                    };
                    let rows = library_rows(&cfg);
                    for sample in COLOURS {
                        let mut fx = with_sample(sample, &rows, [0.0; 3], [1.0; 3]);
                        fx.set("hdr_white", &[white]);
                        let wide = primaries == Primaries::Bt2020;
                        fx.set("hdr_wide", &[f32::from(wide)]);
                        let (ours, theirs) = (fx.pixel(technique), library_pixel(sample, &cfg));
                        let grey = sample[1..] == [128, 128];
                        for (a, b) in ours.into_iter().zip(theirs) {
                            assert!(
                                (linear(a) - linear(b)).abs() <= 0.02
                                    && (!grey || a.abs_diff(b) <= 2),
                                "{transfer:?} {primaries:?} limited {limited} white {white}, \
                                 {sample:?}: {ours:?} in OBS, {theirs:?} in the library"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The effect's transfer functions have the standards' numbers in them.
#[test]
fn the_effect_has_the_standards_numbers() {
    let fx = Effect::new(&effect());
    for number in [
        // PQ: m1, m2, c1, c2, c3.
        "0.1593017578125",
        "78.84375",
        "0.8359375",
        "18.8515625",
        "18.6875",
        // HLG: a, b, c; BT.2020's red and blue weights.
        "0.17883277",
        "0.28466892",
        "0.55991073",
        "0.2627",
        "0.0593",
    ] {
        assert!(fx.words.iter().any(|w| w == number), "no {number}");
    }
    // Every name got its number.
    let named = |w: &str| w.contains('_') && w.chars().all(|c| !c.is_ascii_lowercase());
    let left: Vec<&String> = fx.words.iter().filter(|w| named(w.as_str())).collect();
    assert!(left.is_empty(), "{left:?}");
}

/// OBS's matrix through the effect against the library's: SDR pictures within two levels;
/// HDR's R'G'B', before the tone map, within 0.01 (room for a matrix OBS works out for more than
/// 8 bits).
#[test]
fn obs_matrices_give_the_librarys_colours() {
    let mut params = ColorParams::new();
    for (cs, matrix) in [
        (ColorSpace::Bt601, Matrix::Bt601),
        (ColorSpace::Bt709, Matrix::Bt709),
        (ColorSpace::Bt2100Pq, Matrix::Bt2020),
        (ColorSpace::Bt2100Hlg, Matrix::Bt2020),
    ] {
        for range in [Range::Partial, Range::Full] {
            params.update(&FrameFormat::sdr(PixelFormat::I444, cs, range));
            let cfg = ColorConfig {
                matrix,
                limited: range == Range::Partial,
                ..Default::default()
            };
            for sample in COLOURS {
                let fx = with_sample(sample, &params.matrix, params.range_min, params.range_max);
                if matrix == Matrix::Bt2020 {
                    let ours = fx.call("planes_rgb", vec![vec![0.0, 0.0]]);
                    let [y, cb, cr] = sample.map(f32::from);
                    let theirs = cfg.ycbcr_to_rgb(y, cb, cr);
                    assert!(
                        ours.len() == 3
                            && ours.iter().zip(theirs).all(|(a, b)| (a - b).abs() <= 0.01),
                        "{cs:?} {range:?} {sample:?}: {ours:?} in OBS, {theirs:?} in the library"
                    );
                } else {
                    let (ours, theirs) = (fx.pixel("Draw"), library_pixel(sample, &cfg));
                    assert!(
                        ours.iter().zip(theirs).all(|(a, b)| a.abs_diff(b) <= 2),
                        "{cs:?} {range:?} {sample:?}: {ours:?} in OBS, {theirs:?} in the library"
                    );
                }
            }
        }
    }
}
