//! The feed's sound for the device's output (HDMI, stereo): the screen's channels picked,
//! its level applied, and the timing against the picture.

/// How a block of sound fits the output's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// Play it as it is.
    Play,
    /// Leave out this many frames at its start (it would be heard late).
    Skip(usize),
    /// Play this many frames of silence first (it would be heard early).
    Pad(usize),
}

/// The drift sound may have from its moment before it is corrected, in nanoseconds: a
/// fraction of a frame of video, below what is noticed.
pub const TOLERANCE_NS: i64 = 20_000_000;

/// How long before its moment synced sound is handed to the output: more than a TV
/// device's output latency over HDMI (typically 30–100 ms), the rest padded with silence
/// once so it is heard on time.
pub const AUDIO_LEAD: std::time::Duration = std::time::Duration::from_millis(250);

/// How a block meant to be heard `ahead_ns` after the output's next frame plays fits:
/// later than the tolerance is padded with silence, earlier is cut.
pub fn fit(ahead_ns: i64, rate: u32) -> Fit {
    let frames = |ns: i64| (ns.unsigned_abs() as u128 * rate as u128 / 1_000_000_000) as usize;
    if ahead_ns > TOLERANCE_NS {
        Fit::Pad(frames(ahead_ns))
    } else if ahead_ns < -TOLERANCE_NS {
        Fit::Skip(frames(ahead_ns))
    } else {
        Fit::Play
    }
}

/// Planar `block` as interleaved stereo for the output, appended to `out`: the screen's
/// `pick` channels (the first on the left, the second on the right; one picked, or a
/// mono feed, on both; a channel the feed hasn't, silent), times `gain`. `skip` frames
/// are left out at the start.
pub fn stereo(block: &[Vec<f32>], pick: &[u16], gain: f32, skip: usize, out: &mut Vec<f32>) {
    let frames = block.iter().map(Vec::len).max().unwrap_or(0);
    let chan = |i: usize| -> Option<&Vec<f32>> {
        let c = *pick.get(i).or(pick.first())? as usize;
        // A mono feed on both sides.
        block.get(c).or(if block.len() == 1 {
            block.first()
        } else {
            None
        })
    };
    let (l, r) = (chan(0), chan(1));
    out.reserve(2 * frames.saturating_sub(skip));
    for f in skip..frames {
        let s = |c: Option<&Vec<f32>>| c.and_then(|c| c.get(f)).copied().unwrap_or(0.0) * gain;
        out.push(s(l));
        out.push(s(r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_within_the_tolerance_plays_else_is_padded_or_cut() {
        assert_eq!(fit(0, 48_000), Fit::Play);
        assert_eq!(fit(TOLERANCE_NS, 48_000), Fit::Play);
        assert_eq!(fit(100_000_000, 48_000), Fit::Pad(4800));
        assert_eq!(fit(-50_000_000, 48_000), Fit::Skip(2400));
    }

    #[test]
    fn the_picked_channels_go_left_and_right_with_the_gain() {
        let block = vec![vec![1.0, 2.0], vec![3.0, 4.0], vec![5.0, 6.0]];
        let mut out = Vec::new();
        stereo(&block, &[2, 0], 0.5, 0, &mut out);
        assert_eq!(out, [2.5, 0.5, 3.0, 1.0]);
        // One picked: on both sides; skipping the first frame.
        out.clear();
        stereo(&block, &[1], 1.0, 1, &mut out);
        assert_eq!(out, [4.0, 4.0]);
        // A mono feed on both sides, whatever is picked; a missing channel is silent.
        out.clear();
        stereo(&[vec![1.0]], &[0, 1], 1.0, 0, &mut out);
        assert_eq!(out, [1.0, 1.0]);
        out.clear();
        stereo(&block, &[0, 9], 1.0, 0, &mut out);
        assert_eq!(out, [1.0, 0.0, 2.0, 0.0]);
    }
}
