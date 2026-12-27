//! Edits of a lane's ring: channels placed, fades in and out, cuts and pads at quiet places.

use super::*;

/// Places a routed block's channels on the device's (see [`Lane::push`]).
pub(crate) fn route_channels_into<C: AsRef<[f32]>>(
    src: &[C],
    frames: usize,
    n: usize,
    map: &[(usize, u16)],
    out: &mut Vec<Vec<f32>>,
) {
    // Only the channels the routes feed (the resampler takes no others): the rest empty,
    // not a zeroed block each (16 stereo sources on a 32-channel desk allocated and zeroed
    // 32 channels a block each). The buffers are the caller's, kept between blocks.
    out.resize_with(n, Vec::new);
    out.truncate(n);
    for o in out.iter_mut() {
        o.clear();
    }
    for &(i, d) in map {
        if let (Some(s), Some(o)) = (src.get(i), out.get_mut(d as usize)) {
            if o.is_empty() {
                o.resize(frames, 0.0);
            }
            for (o, v) in o.iter_mut().zip(s.as_ref()) {
                *o += *v;
            }
        }
    }
}

/// Fades the interleaved ring's front in over `fade` frames. What it doesn't hold yet of
/// the fade is left in `left` for the frames that come next ([`fade_in_rest`]): faded
/// only over what it held, a start at a desk's low latency rose to half and jumped to
/// full level.
pub(crate) fn fade_in_front(
    ring: &mut VecDeque<f32>,
    rw: usize,
    fade: usize,
    left: &mut Option<(usize, usize)>,
) {
    let fade = fade.max(1);
    let n = (ring.len() / rw).min(fade);
    for (i, s) in ring.iter_mut().take(n * rw).enumerate() {
        *s *= (i / rw) as f32 / fade as f32;
    }
    *left = (n < fade).then_some((n, fade));
}

/// The rest of a fade-in begun by [`fade_in_front`], on `fresh` frames about to join the
/// ring.
pub(crate) fn fade_in_rest(fresh: &mut [f32], rw: usize, left: &mut Option<(usize, usize)>) {
    let Some((done, fade)) = *left else {
        return;
    };
    let n = (fresh.len() / rw).min(fade - done);
    for (i, s) in fresh.iter_mut().take(n * rw).enumerate() {
        *s *= (done + i / rw) as f32 / fade as f32;
    }
    *left = (done + n < fade).then_some((done + n, fade));
}

/// Removes `cut` samples from the front of the interleaved ring, crossfading the sound
/// just before the cut into the sound just after it over `fade` frames so the join
/// doesn't click. Returns the frames removed.
pub(crate) fn cut_front(ring: &mut VecDeque<f32>, cut: usize, dev_ch: usize, fade: usize) -> usize {
    let cut = cut / dev_ch * dev_ch;
    if cut == 0 {
        return 0;
    }
    let fade_s = (fade * dev_ch).min(cut).min(ring.len() - cut);
    let old: Vec<f32> = ring.iter().take(fade_s).copied().collect();
    ring.drain(..cut);
    let fade_frames = (fade_s / dev_ch).max(1) as f32;
    for (i, s) in ring.iter_mut().take(fade_s).enumerate() {
        let t = (i / dev_ch) as f32 / fade_frames;
        *s = old[i] * (1.0 - t) + *s * t;
    }
    cut / dev_ch
}

/// Makes the interleaved ring `n` frames longer at its front without a gap: its first
/// frames are played, then played again from the start, the first pass crossfaded into
/// the second over up to `fade` frames so the join doesn't click. Sound that is steady
/// stays sound all through (silence put in its place was heard as a short dropout).
/// False, and nothing done, when the ring holds too little to repeat.
pub(crate) fn repeat_front(ring: &mut VecDeque<f32>, n: usize, dev_ch: usize, fade: usize) -> bool {
    let have = ring.len() / dev_ch.max(1);
    if n == 0 || dev_ch == 0 || have <= n {
        return false;
    }
    let f = fade.max(1).min(have - n);
    // (The first pass: the frames repeated, and those it fades out over.)
    let first: Vec<f32> = ring.iter().take((n + f) * dev_ch).copied().collect();
    for (i, s) in ring.iter_mut().take(f * dev_ch).enumerate() {
        let t = (i / dev_ch + 1) as f32 / (f + 1) as f32;
        *s = first[n * dev_ch + i] * (1.0 - t) + *s * t;
    }
    pad_front(ring, n * dev_ch);
    for (s, &v) in ring.iter_mut().zip(&first[..n * dev_ch]) {
        *s = v;
    }
    true
}

/// Puts `n` samples of silence before the ring's front, in one go (a sample at a time, up
/// to 2 s of them kept the callback out of the ring).
pub(crate) fn pad_front(ring: &mut VecDeque<f32>, n: usize) {
    ring.reserve(n);
    ring.resize(ring.len() + n, 0.0);
    ring.rotate_right(n);
}

/// Fades channels `chans` of the interleaved ring out over its last `frames` frames (or
/// all it holds): a route taken away ends without a step.
pub(crate) fn fade_tail(ring: &mut VecDeque<f32>, dev_ch: usize, chans: &[usize], frames: usize) {
    if chans.is_empty() || dev_ch == 0 {
        return;
    }
    let have = ring.len() / dev_ch;
    let n = frames.min(have).max(1);
    for j in 0..n.min(have) {
        let g = 1.0 - (j + 1) as f32 / n as f32;
        let at = (have - n + j) * dev_ch;
        for &c in chans.iter().filter(|&&c| c < dev_ch) {
            ring[at + c] *= g;
        }
    }
}

/// Under this on every channel (-54 dBFS) a stretch of sound is quiet: a cut or added
/// silence there isn't heard.
pub(crate) const QUIET: f32 = 0.002;

/// The first frame of the first run of `need` quiet frames in the interleaved ring.
pub(crate) fn quiet_run(
    ring: &VecDeque<f32>,
    dev_ch: usize,
    need: usize,
    from: usize,
) -> Option<usize> {
    let mut run = 0;
    for f in from..ring.len() / dev_ch {
        if (0..dev_ch).all(|c| ring[f * dev_ch + c].abs() < QUIET) {
            run += 1;
            if run >= need {
                return Some(f + 1 - need);
            }
        } else {
            run = 0;
        }
    }
    None
}

/// Where to look for a quiet stretch of `need` frames: the whole ring, or, when the ring
/// was looked through after the last push and had none, only what could end in the
/// `recent` frames pushed since (the whole ring was scanned under
/// its lock on every push, for up to 5 s after a start).
pub(crate) fn quiet_from(
    ring: &VecDeque<f32>,
    dev_ch: usize,
    need: usize,
    recent: Option<usize>,
) -> usize {
    recent.map_or(0, |r| (ring.len() / dev_ch).saturating_sub(r + need))
}

/// Removes `n` frames from a quiet stretch of the ring (with `margin` quiet frames kept
/// either side), if it has one.
pub(crate) fn cut_quiet(
    ring: &mut VecDeque<f32>,
    n: usize,
    dev_ch: usize,
    margin: usize,
    recent: Option<usize>,
) -> bool {
    let need = n + 2 * margin;
    let Some(f) = quiet_run(ring, dev_ch, need, quiet_from(ring, dev_ch, need, recent)) else {
        return false;
    };
    let at = (f + margin) * dev_ch;
    ring.drain(at..at + n * dev_ch);
    true
}

/// Puts `n` frames of silence into a quiet stretch of the ring, if it has one.
pub(crate) fn pad_quiet(
    ring: &mut VecDeque<f32>,
    n: usize,
    dev_ch: usize,
    margin: usize,
    recent: Option<usize>,
) -> bool {
    let need = 2 * margin;
    let Some(f) = quiet_run(ring, dev_ch, need, quiet_from(ring, dev_ch, need, recent)) else {
        return false;
    };
    let tail = ring.split_off((f + margin) * dev_ch);
    ring.extend(std::iter::repeat_n(0.0, n * dev_ch));
    ring.extend(tail);
    true
}

#[cfg(test)]
mod repeat_tests {
    use std::collections::VecDeque;

    /// Silence put in front, what the ring held after it as it was, wherever its storage
    /// begins.
    #[test]
    fn silence_goes_in_front_in_one_go() {
        for turned in [0, 3] {
            let mut ring: VecDeque<f32> = VecDeque::with_capacity(8);
            ring.extend([9.0; 3].iter().take(turned));
            ring.drain(..turned);
            ring.extend([1.0, 2.0, 3.0, 4.0, 5.0]);
            super::pad_front(&mut ring, 2);
            assert_eq!(ring, [0.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0]);
            super::pad_front(&mut ring, 0);
            assert_eq!(ring.len(), 7);
        }
    }

    /// A ring made longer at its front holds sound all through: nothing silent, no step
    /// larger than the sound's own, the sound after the join as it was.
    #[test]
    fn a_front_made_longer_repeats_sound_and_holds_no_silence() {
        let tone = |i: usize| (i as f32 * 0.0576).sin() * 0.5;
        let mut ring: VecDeque<f32> = (0..2000).flat_map(|i| [tone(i), -tone(i)]).collect();
        // (As it was, to hold against: the same values, not made again.)
        let was: Vec<f32> = ring.iter().step_by(2).copied().collect();
        assert!(super::repeat_front(&mut ring, 62, 2, 240));
        assert_eq!(ring.len(), (2000 + 62) * 2);
        let left: Vec<f32> = ring.iter().step_by(2).copied().collect();
        let step = left
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f32::max);
        assert!(step < 0.5 * 0.0576 * 1.5, "{step}");
        // (No run of near-silence as long as the frames put in.)
        let quiet = left.windows(40).any(|w| w.iter().all(|v| v.abs() < 1e-3));
        assert!(!quiet);
        assert_eq!(left[..62], was[..62]);
        assert_eq!(left[62 + 240..], was[240..]);
        for (l, r) in ring.iter().step_by(2).zip(ring.iter().skip(1).step_by(2)) {
            assert_eq!(*l, -*r);
        }
        // Too little held to repeat: nothing done.
        let mut short: VecDeque<f32> = (0..60).map(|i| i as f32).collect();
        assert!(!super::repeat_front(&mut short, 62, 1, 240));
        assert_eq!(short.len(), 60);
    }
}
