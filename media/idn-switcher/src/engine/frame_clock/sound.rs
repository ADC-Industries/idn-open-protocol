//! The frame's sound: made for the frame, held with it while the GPU's pipeline has its
//! picture, and sent to the program and the mixes.

use super::*;
use idn_open_protocol::api::AudioOptions;

/// One frame's sound, as it goes out with the picture that came out this frame.
pub(super) struct FrameSound {
    /// The samples this frame carries.
    pub(super) span: Span,
    /// The program's sound (none for the first frame out of the GPU's pipeline).
    pub(super) audio: Option<AudioBlock>,
    /// The stamps (timecode, timestamp) of the picture going out.
    pub(super) stamps: (i64, i64),
    /// How much earlier than the picture the sound is stamped (100 ns).
    pub(super) offset: i64,
    /// This frame's own stamps (pipelined, `stamps` are the held frame's): the mixes, the
    /// ISO taps and the mixes' own feeds are made now.
    pub(super) now: (i64, i64),
    /// The sound of each mix with a feed of its own, and its offset from those stamps.
    pub(super) mix_sound: BTreeMap<u32, (AudioBlock, i64)>,
    /// The sound held for a frame the GPU's pipeline lost (it failed), with its stamps and
    /// offset: sent before this frame's.
    pub(super) lost: Option<(AudioBlock, (i64, i64), i64)>,
}

impl Clock {
    /// This frame's share of the program's sound (and the mixes' and the monitor's),
    /// stamped `stamps`. Pipelined, the frame that came out is the last one: so is its
    /// sound, held a frame.
    pub(super) fn frame_sound(
        &mut self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        stamps: (i64, i64),
        pipelined: bool,
    ) -> FrameSound {
        let span = Span::of(sh.rate(), (self.num, self.den), self.k, self.samples_sent);
        self.samples_sent += (span.gone + span.n) as u64;
        if span.gone > 0 {
            sh.clock
                .late_sound
                .fetch_add(span.gone as u64, Ordering::Relaxed);
            self.lost_said.log(
                &format!(
                    "switcher: the frame clock stood still for over a second: {} ms of sound not sent",
                    span.time(span.gone) / 10_000
                ),
                "such",
            );
        }
        let Sound {
            channels,
            offset,
            mix_sound,
        } = self.sound.frame(sh, s, inputs, scene_defs, &span, stamps);
        let audio = AudioBlock::new(sh.rate(), channels);
        let now = stamps;
        // Pipelined, the frame that came out is the last one: so is its sound.
        let (audio, stamps, offset, lost) = if pipelined {
            match self.held_audio.replace((audio, stamps.0, stamps.1, offset)) {
                Some((a, tc, ts, off)) => (Some(a), (tc, ts), off, None),
                None => (None, stamps, 0, None),
            }
        } else {
            // The pipeline given up (the GPU failed): the sound held for its lost frame
            // goes first, with its own stamps (a frame's sound was never sent).
            let lost = self
                .held_audio
                .take()
                .map(|(a, tc, ts, off)| (a, (tc, ts), off));
            (Some(audio), stamps, offset, lost)
        };
        FrameSound {
            span,
            audio,
            stamps,
            offset,
            now,
            mix_sound,
            lost,
        }
    }
}

/// Lanes an earlier run of this clock made (it restarted after a panic) dropped: this
/// run knows only its own, and an input left with one went on being mixed into the
/// program (and the monitor) for good. The Preview output's too:
/// a new run's preview follows only its own.
pub(in crate::engine) fn drop_earlier_lanes(sh: &Shared) {
    for slot in sh.inputs.lock_ok().values() {
        *slot.sound.lane.lock_ok() = None;
        *slot.sound.monitor_lane.lock_ok() = None;
        *slot.sound.preview_lane.lock_ok() = None;
    }
}

/// The frame's sound sent: to each mix (its own feed, or the program's) and the program,
/// stamped with its own time plus `offset`. The mixes with a feed of their own (in
/// `mix_sound`, each with its own offset) are stamped with `fed`, this frame's stamps (made
/// now, as their pictures are); without it they are left out: theirs went with this frame
/// already. `audio` is none for the first frame of the GPU's pipeline: the mixes' own feeds go
/// all the same (that frame of theirs was lost).
pub(super) fn send_audio(
    sh: &Shared,
    audio: Option<AudioBlock>,
    mix_sound: &BTreeMap<u32, (AudioBlock, i64)>,
    stamps: (i64, i64),
    offset: i64,
    fed: Option<(i64, i64)>,
) {
    let program = audio.as_ref().map(|a| (a, (stamps, offset)));
    // The mixes carry the stream's sound too, or their own feed (§S.26).
    let outs: Vec<(u32, Arc<Output>)> = sh
        .outs
        .mix_outs
        .lock_ok()
        .iter()
        .map(|(id, o)| (*id, o.clone()))
        .collect();
    for (id, o) in &outs {
        if let Some((block, at)) = sound_of_mix(mix_sound.get(id), fed, program) {
            let _ = o.send_audio(block.clone(), stamped(at));
        }
    }
    if let Some(a) = audio {
        let _ = sh.outs.program_out.send_audio(a, stamped((stamps, offset)));
    }
}

/// The stamps (timecode, timestamp) sound goes out with, and how far from them.
type Stamps = ((i64, i64), i64);

/// Sound sent as taken at `at`.
fn stamped((at, offset): Stamps) -> AudioOptions {
    AudioOptions {
        timecode: Some(at.0 + offset),
        timestamp: Some(at.1 + offset),
        ..Default::default()
    }
}

/// What a mix is sent, and with which stamps: its `own` feed and offset, made now (`fed`;
/// without it, that went already: nothing), else the program's sound, where there is any
/// this frame.
fn sound_of_mix<'a>(
    own: Option<&'a (AudioBlock, i64)>,
    fed: Option<(i64, i64)>,
    program: Option<(&'a AudioBlock, Stamps)>,
) -> Option<(&'a AudioBlock, Stamps)> {
    match own {
        Some((own, offset)) => fed.map(|at| (own, (at, *offset))),
        None => program,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mix with a feed of its own gets it on every frame, the first of the GPU's pipeline
    /// too (the program has no sound to send then); the others get the program's.
    #[test]
    fn a_mix_keeps_its_own_feed_without_the_programs_sound() {
        let (own, program) = (
            (AudioBlock::new(48_000, vec![vec![0.1; 4]]), -1),
            AudioBlock::new(48_000, vec![vec![0.2; 4]]),
        );
        let (fed, held) = ((20, 21), ((10, 11), -2));
        let now = (fed, -1);
        let got = |own, fed, program| {
            sound_of_mix(own, fed, program).map(|(b, at)| (b.channels[0][0], at))
        };
        let with = Some((&program, held));
        assert_eq!(got(Some(&own), Some(fed), None), Some((0.1, now)));
        assert_eq!(got(Some(&own), Some(fed), with), Some((0.1, now)));
        assert_eq!(got(None, Some(fed), None), None);
        assert_eq!(got(None, Some(fed), with), Some((0.2, held)));
        // A lost frame's sound, sent late: a mix's own feed has gone already.
        assert_eq!(got(Some(&own), None, with), None);
        assert_eq!(got(None, None, with), Some((0.2, held)));
    }
}
