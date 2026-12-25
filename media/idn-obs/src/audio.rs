//! Sound handed to OBS, the same for every source here: OBS's source pointer as the
//! receiving threads hold it, and a block of the kit's as OBS's.

use crate::ffi;
use idn_plugin_kit::AudioFrame;

/// The OBS source pointer, handed to threads and the registry (OBS keeps it valid
/// until `destroy`, which ends those threads and takes it off the registry first).
#[derive(Clone, Copy)]
pub(crate) struct SourcePtr(pub(crate) *mut ffi::obs_source_t);
// SAFETY: libobs's source calls used with it (output video and sound, active, name) may be
// made from any thread; that the source is still alive is each use's to show.
unsafe impl Send for SourcePtr {}

/// OBS's speaker layout for `n` channels, and how many of them it reads (a count without
/// a layout of its own: stereo, the first two).
fn layout(n: usize) -> (ffi::speaker_layout, usize) {
    match n {
        1 => (ffi::speaker_layout_SPEAKERS_MONO, 1),
        3 => (ffi::speaker_layout_SPEAKERS_2POINT1, 3),
        4 => (ffi::speaker_layout_SPEAKERS_4POINT0, 4),
        5 => (ffi::speaker_layout_SPEAKERS_4POINT1, 5),
        6 => (ffi::speaker_layout_SPEAKERS_5POINT1, 6),
        8 => (ffi::speaker_layout_SPEAKERS_7POINT1, 8),
        _ => (ffi::speaker_layout_SPEAKERS_STEREO, 2),
    }
}

/// A block of sound handed to OBS: its channels in OBS's speaker layout for their count.
///
/// # Safety
/// `source` is OBS's, alive for the call.
pub(crate) unsafe fn output(source: SourcePtr, a: &AudioFrame<'_>) {
    let (speakers, take) = layout(a.channels.len());
    // The shortest channel's length: OBS reads that many from every one.
    let mut audio = ffi::obs_source_audio {
        frames: a.frames() as u32,
        speakers,
        format: ffi::audio_format_AUDIO_FORMAT_FLOAT_PLANAR,
        samples_per_sec: a.sample_rate,
        timestamp: a.timestamp_ns,
        ..Default::default()
    };
    for (plane, ch) in audio.data.iter_mut().zip(a.channels.iter().take(take)) {
        *plane = ch.as_ptr() as *const u8;
    }
    // SAFETY: the caller's source; one plane per channel the layout reads, each at least
    // `frames` long, alive through the call; OBS copies them.
    unsafe { ffi::obs_source_output_audio(source.0, &audio) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each channel count OBS has a layout for gets it, all its channels read; another is
    /// stereo.
    #[test]
    fn channel_counts_have_obs_layouts() {
        assert_eq!(layout(1), (ffi::speaker_layout_SPEAKERS_MONO, 1));
        assert_eq!(layout(6), (ffi::speaker_layout_SPEAKERS_5POINT1, 6));
        assert_eq!(layout(8), (ffi::speaker_layout_SPEAKERS_7POINT1, 8));
        for n in [2, 7, 9] {
            assert_eq!(layout(n), (ffi::speaker_layout_SPEAKERS_STEREO, 2));
        }
    }
}
