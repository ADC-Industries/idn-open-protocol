//! PCM samples as bytes and back: integers of 16, 24 (packed) or 32 bits, or 32-bit
//! float, little- or big-endian. One convention everywhere (a sound card's buffers, AES67,
//! WAV files, the site link): an integer of n bits reads as v / 2^(n−1), and a sample is
//! written as round(x · 2^(n−1)), clamped to the integer's range.

/// A sample layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pcm {
    /// 16-bit integers.
    I16,
    /// 24-bit integers, three bytes each.
    I24,
    /// 32-bit integers (also 24 bits left-justified in 32).
    I32,
    /// 32-bit float.
    F32,
}

impl Pcm {
    /// A layout from its bits and whether they are float (a WAVEFORMAT's), if one of these.
    pub fn of(bits: usize, float: bool) -> Option<Pcm> {
        match (float, bits) {
            (true, 32) => Some(Pcm::F32),
            (false, 16) => Some(Pcm::I16),
            (false, 24) => Some(Pcm::I24),
            (false, 32) => Some(Pcm::I32),
            _ => None,
        }
    }

    /// Bytes per sample.
    pub fn bytes(self) -> usize {
        match self {
            Pcm::I16 => 2,
            Pcm::I24 => 3,
            Pcm::I32 | Pcm::F32 => 4,
        }
    }
}

/// The highest level a sample taken from outside is held to (+36 dBFS).
pub const CLEAN_MOST: f32 = 64.0;

/// `samples` made safe to sum and filter, in place: one that is no number or infinite
/// becomes silence, the rest are held to ±[`CLEAN_MOST`] (a value within keeps its bits).
/// For sound taken from outside (another program, the network, a file) before it is
/// mixed: one such sample in a sum is the whole sum's, and no gain takes it out again
/// (it times zero is still no number).
#[inline]
pub fn clean(samples: &mut [f32]) {
    for s in samples {
        // (Written so that it is done several samples at a time.)
        let v = *s;
        *s = if v.is_finite() {
            v.clamp(-CLEAN_MOST, CLEAN_MOST)
        } else {
            0.0
        };
    }
}

/// `x` as a left-justified 32-bit integer by the convention above: rounded to the nearest,
/// a half away from zero, held to the integer's range; what is no number, or infinite, is
/// silence. (24-bit and 16-bit sound comes out as it went in.)
#[inline]
pub fn to_i32(x: f32) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let v = f64::from(x) * 2_147_483_648.0;
    // (Half a step on and cut, which is `round` without its call: this runs for every
    // sample of up to 64 channels on the sound's own thread. `as` holds it to the range.)
    (v + 0.5f64.copysign(v)) as i32
}

/// `x` as a 16-bit integer, by the same rule.
#[inline]
pub fn to_i16(x: f32) -> i16 {
    if x.is_finite() {
        to_int(x, 32_768.0) as i16
    } else {
        0
    }
}

fn to_int(x: f32, full: f64) -> i64 {
    ((x as f64) * full).round().clamp(-full, full - 1.0) as i64
}

#[inline]
fn i16_of(b: [u8; 2], big: bool) -> f32 {
    (if big {
        i16::from_be_bytes(b)
    } else {
        i16::from_le_bytes(b)
    }) as f32
        / 32_768.0
}

#[inline]
fn i24_of(b: [u8; 3], big: bool) -> f32 {
    let v = if big {
        i32::from_be_bytes([b[0], b[1], b[2], 0])
    } else {
        i32::from_le_bytes([0, b[0], b[1], b[2]])
    };
    (v >> 8) as f32 / 8_388_608.0
}

#[inline]
fn i32_of(b: [u8; 4], big: bool) -> f32 {
    (if big {
        i32::from_be_bytes(b)
    } else {
        i32::from_le_bytes(b)
    }) as f64 as f32
        / 2_147_483_648.0
}

#[inline]
fn f32_of(b: [u8; 4], big: bool) -> f32 {
    if big {
        f32::from_be_bytes(b)
    } else {
        f32::from_le_bytes(b)
    }
}

#[inline]
fn i16_bytes(x: f32, big: bool) -> [u8; 2] {
    let v = to_i16(x);
    if big {
        v.to_be_bytes()
    } else {
        v.to_le_bytes()
    }
}

#[inline]
fn i24_bytes(x: f32, big: bool) -> [u8; 3] {
    let v = (to_int(x, 8_388_608.0) as i32).to_le_bytes();
    if big {
        [v[2], v[1], v[0]]
    } else {
        [v[0], v[1], v[2]]
    }
}

#[inline]
fn i32_bytes(x: f32, big: bool) -> [u8; 4] {
    let v = to_i32(x);
    if big {
        v.to_be_bytes()
    } else {
        v.to_le_bytes()
    }
}

#[inline]
fn f32_bytes(x: f32, big: bool) -> [u8; 4] {
    if big {
        x.to_be_bytes()
    } else {
        x.to_le_bytes()
    }
}

/// `bytes` read as samples (`big`: big-endian), appended to `out`. A partial sample at
/// the end is left out.
pub fn read(fmt: Pcm, big: bool, bytes: &[u8], out: &mut Vec<f32>) {
    out.reserve(bytes.len() / fmt.bytes());
    match fmt {
        Pcm::I16 => out.extend(bytes.as_chunks::<2>().0.iter().map(|b| i16_of(*b, big))),
        Pcm::I24 => out.extend(bytes.as_chunks::<3>().0.iter().map(|b| i24_of(*b, big))),
        Pcm::I32 => out.extend(bytes.as_chunks::<4>().0.iter().map(|b| i32_of(*b, big))),
        Pcm::F32 => out.extend(bytes.as_chunks::<4>().0.iter().map(|b| f32_of(*b, big))),
    }
}

/// One sample from its bytes (`b` at least [`Pcm::bytes`] long): a sound card's buffer
/// read in place, a sample at a time.
pub fn read_one(fmt: Pcm, big: bool, b: &[u8]) -> f32 {
    match fmt {
        Pcm::I16 => i16_of([b[0], b[1]], big),
        Pcm::I24 => i24_of([b[0], b[1], b[2]], big),
        Pcm::I32 => i32_of([b[0], b[1], b[2], b[3]], big),
        Pcm::F32 => f32_of([b[0], b[1], b[2], b[3]], big),
    }
}

/// `samples` written as bytes (`big`: big-endian), appended to `out`. A sample that isn't
/// a number is written as silence; integers are clamped to their range.
pub fn write(fmt: Pcm, big: bool, samples: &[f32], out: &mut Vec<u8>) {
    out.reserve(samples.len() * fmt.bytes());
    let finite = |x: f32| if x.is_finite() { x } else { 0.0 };
    for &x in samples {
        let x = finite(x);
        match fmt {
            Pcm::I16 => out.extend_from_slice(&i16_bytes(x, big)),
            Pcm::I24 => out.extend_from_slice(&i24_bytes(x, big)),
            Pcm::I32 => out.extend_from_slice(&i32_bytes(x, big)),
            Pcm::F32 => out.extend_from_slice(&f32_bytes(x, big)),
        }
    }
}

/// One sample written into its bytes (`out` at least [`Pcm::bytes`] long), as [`write`]
/// writes it: a sound card's buffer filled in place.
pub fn write_one(fmt: Pcm, big: bool, x: f32, out: &mut [u8]) {
    let x = if x.is_finite() { x } else { 0.0 };
    match fmt {
        Pcm::I16 => out[..2].copy_from_slice(&i16_bytes(x, big)),
        Pcm::I24 => out[..3].copy_from_slice(&i24_bytes(x, big)),
        Pcm::I32 => out[..4].copy_from_slice(&i32_bytes(x, big)),
        Pcm::F32 => out[..4].copy_from_slice(&f32_bytes(x, big)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is no number becomes silence, what is too loud is held, the rest keeps its
    /// bits (a zero its sign too).
    #[test]
    fn samples_from_outside_are_made_safe() {
        let mut v = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            1e38,
            -1e38,
            60.0,
            -64.0,
            0.1,
            -0.0,
            f32::MIN_POSITIVE / 2.0,
        ];
        let before = v;
        clean(&mut v);
        assert_eq!(v[..5], [0.0, 0.0, 0.0, 64.0, -64.0]);
        for (a, b) in v[5..].iter().zip(&before[5..]) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    /// One rule for float to 32-bit: rounded, held to the range, silence for what is no
    /// number or infinite; every 16-bit value and a spread of 24-bit ones unchanged.
    #[test]
    fn floats_as_left_justified_integers() {
        let step24 = 1.0 / 8_388_608.0f32;
        for (x, want) in [
            (f32::NAN, 0),
            (f32::INFINITY, 0),
            (f32::NEG_INFINITY, 0),
            (1.0, i32::MAX),
            (-1.0, i32::MIN),
            (0.5, 1_073_741_824),
            (step24, 256),
            (100.0 * step24, 25_600),
            (-step24, -256),
            (1.5 / 2_147_483_648.0, 2),
            (-1.5 / 2_147_483_648.0, -2),
            (0.499_999_97 / 2_147_483_648.0, 0),
            (0.0, 0),
            (-0.0, 0),
            (2.0, i32::MAX),
            (1e38, i32::MAX),
            (-1e38, i32::MIN),
        ] {
            assert_eq!(to_i32(x), want, "{x}");
            let mut b = [0u8; 4];
            write_one(Pcm::I32, false, x, &mut b);
            assert_eq!(i32::from_le_bytes(b), want, "{x} written");
        }
        for v in i16::MIN..=i16::MAX {
            let x = f32::from(v) / 32_768.0;
            assert_eq!(to_i32(x), i32::from(v) << 16);
            assert_eq!(to_i16(x), v);
        }
        for v in (-8_388_608i32..8_388_608).step_by(997) {
            assert_eq!(to_i32(v as f32 / 8_388_608.0), v << 8);
        }
        assert_eq!((to_i16(2.0), to_i16(-2.0)), (i16::MAX, i16::MIN));
        assert_eq!((to_i16(f32::NAN), to_i16(f32::INFINITY)), (0, 0));
    }

    #[test]
    fn every_layout_round_trips() {
        let xs = [0.0f32, 0.5, -0.5, 0.999, -1.0, 1.0, 1.5, -2.0, f32::NAN];
        for fmt in [Pcm::I16, Pcm::I24, Pcm::I32, Pcm::F32] {
            for big in [false, true] {
                let mut b = Vec::new();
                write(fmt, big, &xs, &mut b);
                assert_eq!(b.len(), xs.len() * fmt.bytes());
                let mut back = Vec::new();
                read(fmt, big, &b, &mut back);
                let step = match fmt {
                    Pcm::I16 => 1.0 / 32_768.0,
                    Pcm::I24 => 1.0 / 8_388_608.0,
                    _ => 1e-6,
                };
                for (x, y) in xs.iter().zip(&back) {
                    let want = if x.is_nan() {
                        0.0
                    } else if fmt == Pcm::F32 {
                        *x
                    } else {
                        x.clamp(-1.0, 1.0)
                    };
                    assert!((want - y).abs() <= step, "{fmt:?} big={big}: {x} → {y}");
                }
            }
        }
        // Full scale: −1.0 is the integer's minimum, +1.0 one step under.
        let mut b = Vec::new();
        write(Pcm::I24, true, &[-1.0, 1.0], &mut b);
        assert_eq!(b, [0x80, 0, 0, 0x7f, 0xff, 0xff]);
        // A sample at a time, in place, as the whole buffer.
        let mut one = [0u8; 4];
        for fmt in [Pcm::I16, Pcm::I24, Pcm::I32, Pcm::F32] {
            let mut all = Vec::new();
            write(fmt, false, &[-0.25], &mut all);
            write_one(fmt, false, -0.25, &mut one);
            assert_eq!(&one[..fmt.bytes()], &all[..], "{fmt:?}");
            assert_eq!(read_one(fmt, false, &one), -0.25, "{fmt:?}");
        }
    }
}
