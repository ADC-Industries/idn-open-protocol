//! A stream's sound of three or more channels, sent as its own (`channels` of a stream input,
//! spec/extensions/idn-switcher.md §S.22), as the switcher itself plays it: mixed down to two.
//! Channels 1 and 2 alone, as any receiver that plays the first two has them, are a 5.1 stream
//! without its centre, which carries the speech. The source on the network keeps its channels.

use idn_common::sync::LockOk as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// 3 dB down: the centre into each side, and a channel at the back into its side.
const DOWN_3_DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// What six channels are taken for when the stream doesn't say: 5.1 in its usual order.
const USUAL_6: [&str; 6] = ["FL", "FR", "FC", "LFE", "SL", "SR"];

/// How one stream's sound is mixed down: what its program said of its channels.
#[derive(Debug)]
pub struct Downmix {
    on: AtomicBool,
    said: Mutex<Said>,
}

#[derive(Debug, Default)]
struct Said {
    /// The channels the stream has (`None`: not said yet).
    source: Option<u64>,
    /// How much of each channel sent goes to the left and to the right; `None`: not told what
    /// they are, or one of them is none this knows.
    weights: Option<Vec<[f32; 2]>>,
    /// It was told what they are.
    told: bool,
}

impl Default for Downmix {
    fn default() -> Self {
        Downmix {
            on: AtomicBool::new(true),
            said: Mutex::default(),
        }
    }
}

impl Downmix {
    /// Mixed down (the default), or channels 1 and 2 played alone.
    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    /// Whether it is mixed down.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// What the stream's program says: the channels the stream has, and what each one sent is
    /// (`FL`, `FR`, `FC`, `LFE`…; `None`: the stream doesn't tell).
    pub(crate) fn said(&self, source: Option<u64>, layout: Option<&[String]>) {
        *self.said.lock_ok() = Said {
            source,
            weights: layout.and_then(weights),
            told: layout.is_some(),
        };
    }

    /// `channels` mixed down to left and right. `None`: played as they are (mono, stereo, or
    /// channels nothing is known of, whose first two are heard).
    pub(crate) fn stereo(&self, channels: &[Vec<f32>]) -> Option<[Vec<f32>; 2]> {
        if channels.len() < 3 || !self.is_on() {
            return None;
        }
        let usual;
        let said = self.said.lock_ok();
        let weights = match &said.weights {
            Some(w) => w,
            // (Not the first six of more.)
            None if !said.told && channels.len() == 6 && said.source.is_none_or(|n| n == 6) => {
                usual = weights(&USUAL_6)?;
                &usual
            }
            None => return None,
        };
        // (Said a moment before or after the sound changed.)
        if weights.len() != channels.len() {
            return None;
        }
        let samples = channels[0].len();
        let mut out = [vec![0f32; samples], vec![0f32; samples]];
        for (side, to) in out.iter_mut().enumerate() {
            for (from, w) in channels.iter().zip(weights) {
                if w[side] != 0.0 {
                    for (o, v) in to.iter_mut().zip(from) {
                        *o += v * w[side];
                    }
                }
            }
        }
        Some(out)
    }
}

/// How much of each channel of `layout` goes to the left and to the right: the front ones
/// whole, the centre and those at the back or the sides 3 dB down, the bass (`LFE`) left out.
/// All scaled alike, so that full scale in every channel is full scale on the louder side:
/// nothing clips. `None` with a channel this doesn't know.
fn weights<S: AsRef<str>>(layout: &[S]) -> Option<Vec<[f32; 2]>> {
    let mut out = Vec::with_capacity(layout.len());
    for name in layout {
        out.push(match name.as_ref() {
            "FL" => [1.0, 0.0],
            "FR" => [0.0, 1.0],
            "FC" => [DOWN_3_DB, DOWN_3_DB],
            "LFE" => [0.0, 0.0],
            "BL" | "SL" | "FLC" => [DOWN_3_DB, 0.0],
            "BR" | "SR" | "FRC" => [0.0, DOWN_3_DB],
            // (Into both sides: 3 dB down once more.)
            "BC" => [0.5, 0.5],
            _ => return None,
        });
    }
    let sum = |side: usize| out.iter().map(|w: &[f32; 2]| w[side]).sum::<f32>();
    let most = sum(0).max(sum(1));
    if most > 1.0 {
        for w in &mut out {
            *w = w.map(|v| v / most);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` channels of one sample each: channel `k` at `level`, the others silent.
    fn only(n: usize, k: usize, level: f32) -> Vec<Vec<f32>> {
        (0..n)
            .map(|c| vec![if c == k { level } else { 0.0 }])
            .collect()
    }

    fn names(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| (*s).to_owned()).collect()
    }

    fn near(got: Option<[Vec<f32>; 2]>, want: [f32; 2]) {
        let got = got.expect("mixed down");
        for (g, w) in got.iter().zip(want) {
            assert!((g[0] - w).abs() < 1e-5, "{got:?} for {want:?}");
        }
    }

    /// Six channels nothing was said of are 5.1: the centre on both sides, the bass left out,
    /// full scale everywhere no more than full scale.
    #[test]
    fn six_channels_are_mixed_down_as_5_1() {
        let d = Downmix::default();
        let all = 1.0 + 2.0 * DOWN_3_DB;
        let half = DOWN_3_DB / all;
        near(d.stereo(&only(6, 0, 1.0)), [1.0 / all, 0.0]);
        near(d.stereo(&only(6, 1, 1.0)), [0.0, 1.0 / all]);
        near(d.stereo(&only(6, 2, 1.0)), [half, half]);
        near(d.stereo(&only(6, 3, 1.0)), [0.0, 0.0]);
        near(d.stereo(&only(6, 4, 1.0)), [half, 0.0]);
        near(d.stereo(&only(6, 5, 1.0)), [0.0, half]);
        near(d.stereo(&vec![vec![1.0]; 6]), [1.0, 1.0]);
        // Turned off: played as they are.
        d.set_on(false);
        assert!(d.stereo(&only(6, 2, 1.0)).is_none());
    }

    /// Other counts go by what the stream says its channels are, else they stay.
    #[test]
    fn other_counts_are_mixed_down_when_the_stream_says_what_they_are() {
        let d = Downmix::default();
        for n in [0, 1, 2, 3, 4, 5, 7, 8] {
            assert!(d.stereo(&vec![vec![1.0]; n]).is_none(), "{n}");
        }
        d.said(Some(3), Some(&names(&["FL", "FR", "FC"])));
        let part = DOWN_3_DB / (1.0 + DOWN_3_DB);
        near(d.stereo(&only(3, 2, 1.0)), [part, part]);
        assert!(d.stereo(&vec![vec![1.0]; 4]).is_none(), "not what was said");
        // Stereo and a bass: the two sides as they are.
        d.said(Some(3), Some(&names(&["FL", "FR", "LFE"])));
        near(d.stereo(&only(3, 0, 1.0)), [1.0, 0.0]);
        // Told, with one that isn't known; and the first six of eight.
        d.said(
            Some(6),
            Some(&names(&["FL", "FR", "FC", "LFE", "TFL", "TFR"])),
        );
        assert!(d.stereo(&vec![vec![1.0]; 6]).is_none());
        d.said(Some(8), None);
        assert!(d.stereo(&vec![vec![1.0]; 6]).is_none());
        d.said(Some(6), None);
        assert!(d.stereo(&vec![vec![1.0]; 6]).is_some());
    }
}
