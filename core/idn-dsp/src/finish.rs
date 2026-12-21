//! Finishing sound into a file, the part both the desk's export and IDN Voice's export
//! take: the gain that brings a loudness to a target, a look-ahead limiter that holds the
//! peaks under a ceiling, and chapters written as comments (`CHAPTER001=HH:MM:SS.mmm`,
//! `CHAPTER001NAME=…`), the way players read them from Ogg and FLAC files.

use std::collections::VecDeque;

/// A level as dB (−144 for silence).
pub fn db(x: f32) -> f32 {
    if x > 1e-7 { 20.0 * x.log10() } else { -144.0 }
}

/// dB as a level.
pub fn lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// The gain that brings sound of loudness `lufs` to `target_lufs`, held to ±`most_db`;
/// `None` for silence ([`crate::loudness::SILENCE_LUFS`] or below: nothing to bring up).
pub fn gain_to(lufs: f32, target_lufs: f32, most_db: f32) -> Option<f32> {
    if lufs <= crate::loudness::SILENCE_LUFS {
        return None;
    }
    let most = most_db.abs();
    Some((target_lufs - lufs).clamp(-most, most))
}

/// The limiter's look-ahead and release, seconds.
const LOOK_S: f64 = 0.005;
const RELEASE_S: f64 = 0.100;

/// A look-ahead limiter over all channels together: frames go in, and come out `look`
/// frames later with no sample over the ceiling, the gain moving smoothly to each peak
/// before it comes. [`flush`](Limiter::flush) gives the frames still waiting, so as many
/// frames come out as went in.
pub struct Limiter {
    ceiling: f32,
    look: usize,
    channels: usize,
    /// The frames waiting, interleaved.
    delay: VecDeque<f32>,
    /// The gain each frame asks for, after the release (never more than it asks).
    release: f32,
    last: f32,
    /// The lowest asked over the last `look + 1` frames: (frame number, gain), rising.
    mins: VecDeque<(u64, f32)>,
    /// Those lows over the last `look` frames, and their sum.
    lows: VecDeque<f32>,
    sum: f64,
    /// Frames in, and out.
    n: u64,
    out: u64,
}

impl Limiter {
    /// A limiter holding sample peaks under `ceiling_db` dBFS, for `channels` at `rate`.
    pub fn new(ceiling_db: f32, rate: u32, channels: usize) -> Limiter {
        let look = ((LOOK_S * f64::from(rate)) as usize).max(1);
        let channels = channels.max(1);
        Limiter {
            ceiling: lin(ceiling_db),
            look,
            channels,
            delay: VecDeque::with_capacity((look + 8192) * channels),
            release: (1.0 - (-1.0 / (RELEASE_S * f64::from(rate))).exp()) as f32,
            last: 1.0,
            mins: VecDeque::new(),
            lows: VecDeque::with_capacity(look + 1),
            sum: 0.0,
            n: 0,
            out: 0,
        }
    }

    /// One frame in (its channels' samples); one out into `out` once `look` frames are in.
    pub fn frame(&mut self, f: &[f32], out: &mut Vec<f32>) {
        let peak = f.iter().fold(0f32, |m, x| m.max(x.abs()));
        let ask = if peak > self.ceiling {
            self.ceiling / peak
        } else {
            1.0
        };
        // Back up slowly after a peak; down at once (the window below smooths that).
        let g = ask.min(self.last + (1.0 - self.last) * self.release);
        self.last = g;
        while self.mins.back().is_some_and(|&(_, m)| m >= g) {
            self.mins.pop_back();
        }
        self.mins.push_back((self.n, g));
        while self
            .mins
            .front()
            .is_some_and(|&(k, _)| k + (self.look as u64) < self.n)
        {
            self.mins.pop_front();
        }
        let low = self.mins.front().map_or(1.0, |&(_, m)| m);
        self.lows.push_back(low);
        self.sum += f64::from(low);
        if self.lows.len() > self.look
            && let Some(old) = self.lows.pop_front()
        {
            self.sum -= f64::from(old);
        }
        self.delay.extend(f.iter().copied());
        self.n += 1;
        if self.n > self.look as u64 {
            let gain = (self.sum / self.lows.len() as f64) as f32;
            for _ in 0..self.channels {
                let x = self.delay.pop_front().unwrap_or(0.0);
                out.push(x * gain);
            }
            self.out += 1;
        }
    }

    /// The frames still waiting, out.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        let silent = vec![0f32; self.channels];
        let all = self.n;
        while self.out < all {
            self.frame(&silent, out);
        }
    }
}

/// A chapter: where it starts in the file (seconds) and its name.
#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub at_s: f64,
    pub name: String,
}

/// `HH:MM:SS.mmm`, as chapter comments give a time.
pub fn clock(seconds: f64) -> String {
    let ms = (seconds.max(0.0) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// The chapters inside `seconds` of sound as comments (`CHAPTERnnn=HH:MM:SS.mmm`,
/// `CHAPTERnnnNAME=…`), the way players and `ffmpeg` read them from FLAC and Ogg files.
pub fn chapter_comments(chapters: &[Chapter], seconds: f64) -> Vec<String> {
    chapters
        .iter()
        .filter(|c| c.at_s >= 0.0 && c.at_s < seconds)
        .enumerate()
        .flat_map(|(i, c)| {
            [
                format!("CHAPTER{:03}={}", i + 1, clock(c.at_s)),
                format!("CHAPTER{:03}NAME={}", i + 1, c.name),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_db() {
        assert!((db(1.0)).abs() < 1e-6);
        assert!((db(0.5) + 6.0206).abs() < 1e-3);
        assert_eq!(db(0.0), -144.0);
        assert!((lin(-6.0206) - 0.5).abs() < 1e-4);
        assert!((lin(db(0.25)) - 0.25).abs() < 1e-6);
    }

    /// The gain to a target: held to its range, none for silence.
    #[test]
    fn gain_to_a_target() {
        assert_eq!(gain_to(-26.0, -20.0, 12.0), Some(6.0));
        assert_eq!(gain_to(-14.0, -20.0, 12.0), Some(-6.0));
        assert_eq!(gain_to(-45.0, -20.0, 12.0), Some(12.0));
        assert_eq!(gain_to(-2.0, -20.0, 12.0), Some(-12.0));
        assert_eq!(gain_to(-70.0, -20.0, 12.0), None);
        assert_eq!(gain_to(-144.0, -20.0, 40.0), None);
    }

    /// Nothing over its ceiling; as many frames out as in; sound far from a peak as it
    /// went in.
    #[test]
    fn the_limiter_holds_its_ceiling() {
        let rate = 48_000;
        let mut x: Vec<f32> = (0..rate as usize)
            .map(|i| 0.1 * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / rate as f32).sin())
            .collect();
        for (k, s) in x.iter_mut().enumerate().skip(24_000).take(480) {
            *s = if k % 2 == 0 { 0.9 } else { -0.9 };
        }
        let ceiling = lin(-12.0);
        let mut l = Limiter::new(-12.0, rate, 1);
        let mut y = Vec::new();
        for s in &x {
            l.frame(std::slice::from_ref(s), &mut y);
        }
        l.flush(&mut y);
        assert_eq!(y.len(), x.len());
        assert!(y.iter().all(|s| s.abs() <= ceiling * 1.0001));
        assert_eq!(y[..23_000], x[..23_000]);
        assert!(y[24_100].abs() > ceiling * 0.9);
        // Two channels, shorter than the look-ahead: all of it out.
        let mut l = Limiter::new(-12.0, rate, 2);
        let mut y = Vec::new();
        l.frame(&[0.1, 0.2], &mut y);
        l.flush(&mut y);
        assert_eq!(y, [0.1, 0.2]);
    }

    /// Times as chapter comments write them; chapters past the end left out, the rest
    /// numbered from 1.
    #[test]
    fn chapters_as_comments() {
        assert_eq!(clock(3_661.5), "01:01:01.500");
        assert_eq!(clock(-1.0), "00:00:00.000");
        let ch = [
            Chapter {
                at_s: 0.0,
                name: "Welcome".into(),
            },
            Chapter {
                at_s: 500.0,
                name: "past the end".into(),
            },
            Chapter {
                at_s: 13.891,
                name: "Song one".into(),
            },
        ];
        assert_eq!(
            chapter_comments(&ch, 120.0),
            [
                "CHAPTER001=00:00:00.000",
                "CHAPTER001NAME=Welcome",
                "CHAPTER002=00:00:13.891",
                "CHAPTER002NAME=Song one",
            ]
        );
    }
}
