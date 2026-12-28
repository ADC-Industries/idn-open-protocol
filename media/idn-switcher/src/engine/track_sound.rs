//! Sound-track recordings' sound: the program's and each chosen input's own, of the same
//! moment at the same sample. Each waited a time of its own on its way here, and a recording
//! gives all its tracks one time: the oldest sets it, the others are held back to it. (All were
//! given the program's: with its noise suppression on the inputs' tracks were 20 ms early
//! against it, without an input as the program's sound 30 to 45 ms late.)

use super::*;

/// A track moves only when its sound's age is off by more than this from what it was, 100 ns:
/// each move is a crossfade.
const NEAR: i64 = 20_000;

/// The tracks are held back this much more than the oldest needs at the start, 100 ns, so that
/// one that gets older (the program's noise suppression switched on) moves alone, and not the
/// time of them all.
const SPARE: i64 = 300_000;

/// The most a track is held back, ms.
const HELD_MOST_MS: u32 = 1000;

/// An input's own track.
pub(super) struct Stem {
    input: u32,
    /// Its lane's, alone on it.
    mixer: Arc<Mixer>,
    /// The last lags between its sound and its picture.
    lags: Lags,
    place: Place,
}

impl Stem {
    pub(super) fn new(input: u32, mixer: Arc<Mixer>) -> Stem {
        Stem {
            input,
            mixer,
            lags: Lags::default(),
            place: Place::default(),
        }
    }
}

/// Brings a recording's tracks to one age.
#[derive(Default)]
pub(super) struct TrackLines {
    /// How far from the picture they are all stamped (`None`: no sound yet). Only ever
    /// further back: a recording counts its samples, and takes seconds to follow a step.
    at: Option<i64>,
    tracks: Vec<TrackLine>,
}

/// One track: how far from the picture its sound belongs, and both its sides held back.
#[derive(Default)]
struct TrackLine {
    own: Option<i64>,
    sides: [HoldLine; 2],
}

impl TrackLines {
    /// The next block, two channels a track, each track's sound belonging `own` (100 ns) from
    /// the picture: held back in place, and how far from the picture they belong now, all.
    fn run(&mut self, channels: &mut [Vec<f32>], own: &[i64], rate: u32) -> i64 {
        self.tracks.resize_with(own.len(), TrackLine::default);
        for (t, &own) in self.tracks.iter_mut().zip(own) {
            if t.own.is_none_or(|was| (was - own).abs() > NEAR) {
                t.own = Some(own);
            }
        }
        let oldest = self.tracks.iter().filter_map(|t| t.own).min().unwrap_or(0);
        let at = self.at.map_or(oldest - SPARE, |at| at.min(oldest));
        self.at = Some(at);
        for (t, sides) in self.tracks.iter_mut().zip(channels.chunks_mut(2)) {
            let ms = (t.own.unwrap_or(at) - at) as f32 / 10_000.0;
            for (line, c) in t.sides.iter_mut().zip(sides) {
                line.run_within(c.iter_mut(), ms, HELD_MOST_MS, rate);
            }
        }
        at
    }
}

/// The program's sound of a frame as its recordings take it.
pub(super) struct ProgramTrack<'a> {
    pub(super) channels: &'a [Vec<f32>],
    /// How far from the picture it belongs (100 ns), and how far of that is its lead input's
    /// lag (0: none is).
    pub(super) own: i64,
    pub(super) lag: i64,
}

impl TracksReg {
    /// This frame's tracks: the program's, then each chosen input's, `pictures` the times of
    /// the inputs' pictures this frame. Stamped for the picture of `stamps`.
    pub(super) fn frame(
        &mut self,
        program: &ProgramTrack<'_>,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        pictures: &BTreeMap<u32, i64>,
        span: &Span,
        fps: (u32, u32),
        stamps: (i64, i64),
    ) {
        let mut tracks = program.channels.to_vec();
        let mut own = vec![program.own];
        for stem in &mut self.stems {
            let slot = inputs.get(&stem.input);
            // Its lane's next sample's time in the source.
            let front = slot.and_then(|slot| {
                let lanes = slot.sound.track_lanes.lock_ok();
                let (_, lane, latency_ms, tail) = lanes.iter().find(|l| l.0 == self.id)?;
                Some((lane_front(lane, (*tail)?), *latency_ms))
            });
            if span.extra == 0 {
                let picture = pictures.get(&stem.input).copied().unwrap_or(0);
                let lag = front.and_then(|(at, latency_ms)| lag_of(at, latency_ms, picture));
                stem.lags.add(picture, lag);
            }
            let skip = stem.place.step(front.map(|f| f.0), span);
            let mut buf = vec![0f32; span.n * 2];
            take_span(&stem.mixer, &mut buf, 2, span, skip);
            for c in 0..2 {
                tracks.push(buf.iter().skip(c).step_by(2).copied().collect());
            }
            // (Without pictures to go by: as the program's lead input.)
            let short = slot.map_or(0, |slot| input_lined_up(slot).stamp());
            own.push(stem.lags.middle().unwrap_or(program.lag) - short);
        }
        let at = self.lines.run(&mut tracks, &own, span.rate) - span.early();
        self.send(tracks, span.rate, fps, (stamps.0 + at, stamps.1 + at));
    }

    /// This frame's tracks to the recording's writer, stamped `at` (timecode, timestamp).
    /// A writer that is behind (a disk's hiccup) misses no sound ([`Owed`]).
    pub(super) fn send(
        &mut self,
        tracks: Vec<Vec<f32>>,
        rate: u32,
        fps: (u32, u32),
        at: (i64, i64),
    ) {
        use std::sync::mpsc::TrySendError;
        let (tracks, at) = self.owed.with(tracks, rate, at);
        let tf = idn_open_protocol::api::TappedFrame::sound(tracks, rate, fps, at.0, at.1);
        if let Err(TrySendError::Full(tf)) = self.tx.try_send(tf) {
            // (Its own again without a copy: nothing else holds it.)
            let tracks = idn_open_protocol::api::Samples::into_vecs(tf.audio);
            self.owed.keep(tracks, at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const FRAME: i64 = 1600;
    const MS: i64 = 10_000;

    /// Sound made to say its own time: the sample of the moment `t` (samples) is `t`. Frame
    /// `k`'s block of a track whose sound belongs `own` (100 ns) from the picture.
    fn block(k: i64, own: i64) -> Vec<f32> {
        let first = k * FRAME + own * 48 / MS;
        (first..first + FRAME).map(|t| t as f32).collect()
    }

    /// `k`'s frame of tracks that belong `own` through `lines`: how many samples off its stamp
    /// each track's last sample is, and the stamp against the picture.
    fn frame(lines: &mut TrackLines, k: i64, own: &[i64]) -> (Vec<i64>, i64) {
        let mut channels: Vec<Vec<f32>> = own
            .iter()
            .flat_map(|&own| [block(k, own), block(k, own)])
            .collect();
        let at = lines.run(&mut channels, own, RATE);
        let last = k * FRAME + at * 48 / MS + FRAME - 1;
        let off = channels
            .chunks(2)
            .map(|c| {
                assert_eq!(c[0], c[1]);
                c[0][FRAME as usize - 1] as i64 - last
            })
            .collect();
        (off, at)
    }

    /// The program's sound 55 ms old (20 of them its noise suppression's), one input's 35 and
    /// one's 40: all tracks have the moment their stamp says.
    #[test]
    fn tracks_of_different_ages_are_of_the_same_moment() {
        let mut lines = TrackLines::default();
        let own = [-55 * MS, -35 * MS, -40 * MS];
        for k in 10..20 {
            let (off, at) = frame(&mut lines, k, &own);
            assert_eq!(at, -85 * MS);
            if k > 13 {
                assert_eq!(off, [0, 0, 0], "frame {k}");
            }
        }
    }

    /// Without an input as the program's sound (a desk's, stamped as the picture) the inputs'
    /// own set the time, and the program's track is held back to them.
    #[test]
    fn without_a_lead_input_the_oldest_track_sets_the_time() {
        let mut lines = TrackLines::default();
        for k in 10..20 {
            let (off, at) = frame(&mut lines, k, &[0, -43 * MS]);
            assert_eq!(at, -73 * MS);
            if k > 13 {
                assert_eq!(off, [0, 0], "frame {k}");
            }
        }
    }

    /// Suppression switched on and off while recording: the recording's time stays as it was,
    /// so it has nothing to follow, and in the next frame every track is right again. An age
    /// that jitters by less than 2 ms moves nothing.
    #[test]
    fn a_change_moves_one_track_and_not_the_recordings_time() {
        let mut lines = TrackLines::default();
        let mut k = 10;
        for program in [-35, -55, -35, -55] {
            for n in 0..6 {
                let own = [program * MS, -35 * MS + (n % 2) * MS];
                let (off, at) = frame(&mut lines, k, &own);
                assert_eq!(at, -65 * MS);
                if k > 13 && n > 1 {
                    assert_eq!(off[0], 0, "frame {k}");
                    assert!(off[1].abs() <= 48, "frame {k}: {off:?}");
                }
                k += 1;
            }
        }
        // One older than there is room for: the time goes back to it, never forward again.
        for (own, want) in [(-90, -90), (-35, -90)] {
            let (_, at) = frame(&mut lines, k, &[own * MS, -35 * MS]);
            assert_eq!(at, want * MS);
            k += 1;
        }
    }

    /// An input's lag: the median of its last pictures', its delays meant, and none without a
    /// picture of the same clock.
    #[test]
    fn an_inputs_lag_is_the_median_of_the_last() {
        let picture = 1_000_000 * MS;
        assert_eq!(lag_of(picture - 35 * MS, 10, picture), Some(-35 * MS));
        assert_eq!(lag_of(picture - 135 * MS, 110, picture), Some(-35 * MS));
        assert_eq!(lag_of(picture, 10, 0), None);
        assert_eq!(lag_of(picture - 600 * MS, 10, picture), None);
        let mut lags = Lags::default();
        assert_eq!(lags.middle(), None);
        for k in 0..15 {
            lags.add(k, Some(if k % 3 == 0 { -68 * MS } else { -35 * MS }));
        }
        assert_eq!(lags.middle(), Some(-35 * MS));
        lags.add(15, None);
        assert_eq!(lags.middle(), None);
    }
}
