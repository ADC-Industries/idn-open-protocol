//! An ASIO driver's samples to and from f32 (spec/extensions/asio-interface.md §A.1):
//! the little-endian types; one channel's buffer at a time, non-interleaved as ASIO keeps
//! them. The plain 16, 24 and 32-bit integers and 32-bit float are idn_common::pcm's
//! (one scaling everywhere); here only what it doesn't have: 64-bit float and the 32-bit
//! containers of 16 to 24 significant bits.

// Used by the ASIO host only (Windows and Linux, with `asio`); tested everywhere.
#![cfg_attr(
    not(all(any(windows, target_os = "linux"), feature = "asio")),
    allow(dead_code)
)]
// The interface's own names (ST_Int16LSB, kAsio…), as cwASIO spells them.
#![allow(non_upper_case_globals)]

use idn_asio_abi::*;
use idn_common::pcm::{self, Pcm};

/// Bytes a sample of `t` takes; `None`: a type not converted (big-endian, DSD).
pub fn size_of(t: SampleType) -> Option<usize> {
    match t {
        ST_Int16LSB => Some(2),
        ST_Int24LSB => Some(3),
        ST_Int32LSB | ST_Float32LSB | ST_Int32LSB16 | ST_Int32LSB18 | ST_Int32LSB20
        | ST_Int32LSB24 => Some(4),
        ST_Float64LSB => Some(8),
        _ => None,
    }
}

/// The type as one of idn_common::pcm's layouts, where it is one.
fn layout(t: SampleType) -> Option<Pcm> {
    match t {
        ST_Int16LSB => Some(Pcm::I16),
        ST_Int24LSB => Some(Pcm::I24),
        ST_Int32LSB => Some(Pcm::I32),
        ST_Float32LSB => Some(Pcm::F32),
        _ => None,
    }
}

/// The full scale of a 32-bit container type (its significant bits).
fn scale(t: SampleType) -> f32 {
    match t {
        ST_Int32LSB16 => 32_768.0,
        ST_Int32LSB18 => 131_072.0,
        ST_Int32LSB20 => 524_288.0,
        ST_Int32LSB24 => 8_388_608.0,
        _ => 2_147_483_648.0,
    }
}

/// The significant bits of a 32-bit container type.
fn bits(t: SampleType) -> u32 {
    match t {
        ST_Int32LSB16 => 16,
        ST_Int32LSB18 => 18,
        ST_Int32LSB20 => 20,
        ST_Int32LSB24 => 24,
        _ => 32,
    }
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// Sample `k` of buffer `b` (of type `t`) as f32.
pub fn read(t: SampleType, b: &[u8], k: usize) -> f32 {
    if let Some(fmt) = layout(t) {
        let n = fmt.bytes();
        // A driver's NaN or infinity: silence.
        return finite(pcm::read_one(fmt, false, &b[n * k..n * k + n]));
    }
    match t {
        ST_Float64LSB => {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[8 * k..8 * k + 8]);
            finite(f64::from_le_bytes(a) as f32)
        }
        _ => {
            let v = i32::from_le_bytes([b[4 * k], b[4 * k + 1], b[4 * k + 2], b[4 * k + 3]]);
            // A 32-bit container's N significant bits are at the bottom: the sign taken
            // from bit N-1 (a driver leaving the top bits zero isn't read as loud
            // positive values; bug run 2026-11-25).
            let n = bits(t);
            let v = if n < 32 {
                (v << (32 - n)) >> (32 - n)
            } else {
                v
            };
            v as f32 / scale(t)
        }
    }
}

/// `v` written as sample `k` of buffer `b` (of type `t`), clipped to full scale.
pub fn write(t: SampleType, b: &mut [u8], k: usize, v: f32) {
    let v = if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    if let Some(fmt) = layout(t) {
        let n = fmt.bytes();
        pcm::write_one(fmt, false, v, &mut b[n * k..n * k + n]);
        return;
    }
    match t {
        ST_Float64LSB => b[8 * k..8 * k + 8].copy_from_slice(&(v as f64).to_le_bytes()),
        _ => {
            let full = scale(t) as f64;
            let s = (v as f64 * full).round().clamp(-full, full - 1.0) as i32;
            b[4 * k..4 * k + 4].copy_from_slice(&s.to_le_bytes());
        }
    }
}

/// One channel's `frames` samples of buffer `b` (type `t`) as f32, into `dst` from `at`
/// every `stride` (an interleaved buffer's column): the type chosen once for the buffer,
/// not per sample, so each type's loop is a plain one.
pub fn read_channel(
    t: SampleType,
    b: &[u8],
    frames: usize,
    dst: &mut [f32],
    stride: usize,
    at: usize,
) {
    fn each(
        b: &[u8],
        n: usize,
        frames: usize,
        dst: &mut [f32],
        stride: usize,
        at: usize,
        conv: impl Fn(&[u8]) -> f32,
    ) {
        for (f, s) in b.chunks_exact(n).take(frames).enumerate() {
            dst[f * stride + at] = finite(conv(s));
        }
    }
    match t {
        ST_Int16LSB => each(b, 2, frames, dst, stride, at, |s| {
            pcm::read_one(Pcm::I16, false, s)
        }),
        ST_Int24LSB => each(b, 3, frames, dst, stride, at, |s| {
            pcm::read_one(Pcm::I24, false, s)
        }),
        ST_Int32LSB => each(b, 4, frames, dst, stride, at, |s| {
            pcm::read_one(Pcm::I32, false, s)
        }),
        ST_Float32LSB => each(b, 4, frames, dst, stride, at, |s| {
            pcm::read_one(Pcm::F32, false, s)
        }),
        // The rest (64-bit float, the 32-bit containers): as `read` has them.
        _ => {
            for f in 0..frames {
                dst[f * stride + at] = read(t, b, f);
            }
        }
    }
}

/// One channel's `frames` samples from `src` (from `at` every `stride`) written into
/// buffer `b` of type `t`, clipped to full scale: the type chosen once, as
/// [`read_channel`].
pub fn write_channel(
    t: SampleType,
    b: &mut [u8],
    frames: usize,
    src: &[f32],
    stride: usize,
    at: usize,
) {
    fn each(
        b: &mut [u8],
        n: usize,
        frames: usize,
        src: &[f32],
        stride: usize,
        at: usize,
        conv: impl Fn(f32, &mut [u8]),
    ) {
        for (f, s) in b.chunks_exact_mut(n).take(frames).enumerate() {
            let v = src[f * stride + at];
            conv(
                if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                },
                s,
            );
        }
    }
    match t {
        ST_Int16LSB => each(b, 2, frames, src, stride, at, |v, s| {
            pcm::write_one(Pcm::I16, false, v, s)
        }),
        ST_Int24LSB => each(b, 3, frames, src, stride, at, |v, s| {
            pcm::write_one(Pcm::I24, false, v, s)
        }),
        ST_Int32LSB => each(b, 4, frames, src, stride, at, |v, s| {
            pcm::write_one(Pcm::I32, false, v, s)
        }),
        ST_Float32LSB => each(b, 4, frames, src, stride, at, |v, s| {
            pcm::write_one(Pcm::F32, false, v, s)
        }),
        _ => {
            for f in 0..frames {
                write(t, b, f, src[f * stride + at]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A channel at a time is the same as a sample at a time, for every type.
    #[test]
    fn a_channel_at_once_matches_sample_by_sample() {
        let types = [
            ST_Int16LSB,
            ST_Int24LSB,
            ST_Int32LSB,
            ST_Float32LSB,
            ST_Float64LSB,
            ST_Int32LSB16,
            ST_Int32LSB18,
            ST_Int32LSB20,
            ST_Int32LSB24,
        ];
        let (frames, stride, at) = (37, 3, 1);
        let src: Vec<f32> = (0..frames * stride)
            .map(|i| ((i as f32) * 0.173).sin() * 1.2)
            .collect();
        for t in types {
            let n = size_of(t).unwrap();
            let (mut one, mut all) = (vec![0u8; frames * n], vec![0u8; frames * n]);
            for f in 0..frames {
                write(t, &mut one, f, src[f * stride + at]);
            }
            write_channel(t, &mut all, frames, &src, stride, at);
            assert_eq!(one, all, "write {t:?}");
            let mut got = vec![9.0f32; frames * stride];
            read_channel(t, &all, frames, &mut got, stride, at);
            for f in 0..frames {
                assert_eq!(
                    got[f * stride + at],
                    read(t, &all, f),
                    "read {t:?} frame {f}"
                );
                assert_eq!(got[f * stride], 9.0, "other columns untouched");
            }
        }
    }

    #[test]
    fn every_type_round_trips() {
        for t in [
            ST_Int16LSB,
            ST_Int24LSB,
            ST_Int32LSB,
            ST_Float32LSB,
            ST_Float64LSB,
            ST_Int32LSB16,
            ST_Int32LSB18,
            ST_Int32LSB20,
            ST_Int32LSB24,
        ] {
            let n = size_of(t).unwrap();
            let mut b = vec![0u8; n * 5];
            let vals = [0.0f32, 0.5, -0.5, 1.0, -1.0];
            for (k, v) in vals.iter().enumerate() {
                write(t, &mut b, k, *v);
            }
            for (k, v) in vals.iter().enumerate() {
                let got = read(t, &b, k);
                assert!((got - v).abs() < 1e-4, "type {t}: {v} came back {got}");
            }
            // Over full scale: clipped.
            write(t, &mut b, 0, 3.0);
            assert!(read(t, &b, 0) > 0.999, "type {t}");
        }
        // A 24-bit sample's bytes: low first, sign from the top byte.
        let mut b = [0u8; 3];
        write(ST_Int24LSB, &mut b, 0, -0.5);
        assert_eq!(b, [0x00, 0x00, 0xC0]);
        assert!(size_of(ST_Int16MSB).is_none());
        // A 16-bit container whose top bits a driver left zero: still negative.
        let b = 0x0000_C000u32.to_le_bytes();
        assert!((read(ST_Int32LSB16, &b, 0) + 0.5).abs() < 1e-4);
        // A NaN from a float driver: silence.
        assert_eq!(read(ST_Float32LSB, &f32::NAN.to_le_bytes(), 0), 0.0);
    }
}
