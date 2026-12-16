//! Where the kit's receiving thread hands a source's pictures and sound: OBS's async
//! video and audio (`obs_source_output_video`, `obs_source_output_audio`), or the GPU
//! view's textures for "IDN Source (GPU)".

use super::SourcePtr;
use crate::convert::{self, ColorParams};
use crate::ffi;
use crate::gpu_view::GpuView;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::shq::Picture;
use idn_plugin_kit::{AudioFrame, FrameFormat, Range, SourceSink, ToneMap, VideoFrame};
use std::sync::Arc;

/// One OBS source as the kit's sink. Lives on the receiving thread, which `destroy`
/// joins before OBS frees the source.
pub(super) struct ObsSink {
    source: SourcePtr,
    /// "IDN Source (GPU)"'s view; `None` for "IDN Source".
    gpu: Option<Arc<GpuView>>,
    /// OBS's colour matrix for what is handed over.
    params: ColorParams,
}

impl ObsSink {
    pub(super) fn new(source: SourcePtr, gpu: Option<Arc<GpuView>>) -> Self {
        ObsSink {
            source,
            gpu,
            params: ColorParams::new(),
        }
    }
}

impl SourceSink for ObsSink {
    /// The picture handed to OBS as samples: its planes, or the RGBA it was tone-mapped
    /// into, with OBS's colour matrix for its colour space. OBS copies them before
    /// returning.
    fn video(&mut self, f: &VideoFrame<'_>) {
        self.params.update(&f.format);
        let mut frame = ffi::obs_source_frame {
            width: f.width,
            height: f.height,
            timestamp: f.timestamp_ns,
            format: convert::format(f.format.format),
            color_matrix: self.params.matrix,
            full_range: f.format.range == Range::Full,
            color_range_min: self.params.range_min,
            color_range_max: self.params.range_max,
            trc: convert::trc(f.format.trc) as u8,
            ..Default::default()
        };
        for (i, p) in f
            .planes()
            .iter()
            .take(ffi::MAX_AV_PLANES as usize)
            .enumerate()
        {
            frame.data[i] = p.data.as_ptr() as *mut u8;
            frame.linesize[i] = p.stride;
        }
        // SAFETY: the source lives until `destroy`, which joins this thread first; the
        // planes are laid out as the format says (the kit's choice from the picture's
        // layout) and outlive the call.
        unsafe { ffi::obs_source_output_video(self.source.0, &frame) };
    }

    /// A block of sound handed to OBS: its channels in OBS's speaker layout for their
    /// count.
    fn audio(&mut self, a: &AudioFrame<'_>) {
        let n = a.channels.len();
        let speakers = match n {
            1 => ffi::speaker_layout_SPEAKERS_MONO,
            2 => ffi::speaker_layout_SPEAKERS_STEREO,
            3 => ffi::speaker_layout_SPEAKERS_2POINT1,
            4 => ffi::speaker_layout_SPEAKERS_4POINT0,
            5 => ffi::speaker_layout_SPEAKERS_4POINT1,
            6 => ffi::speaker_layout_SPEAKERS_5POINT1,
            8 => ffi::speaker_layout_SPEAKERS_7POINT1,
            _ => ffi::speaker_layout_SPEAKERS_STEREO,
        };
        // The shortest channel's length: OBS reads that many from every one.
        let mut audio = ffi::obs_source_audio {
            frames: a.frames() as u32,
            speakers,
            format: ffi::audio_format_AUDIO_FORMAT_FLOAT_PLANAR,
            samples_per_sec: a.sample_rate,
            timestamp: a.timestamp_ns,
            ..Default::default()
        };
        let take = if speakers == ffi::speaker_layout_SPEAKERS_STEREO {
            n.min(2)
        } else {
            n
        };
        for (i, ch) in a
            .channels
            .iter()
            .take(take.min(ffi::MAX_AV_PLANES as usize))
            .enumerate()
        {
            audio.data[i] = ch.as_ptr() as *const u8;
        }
        // SAFETY: the source as above; one plane per channel the layout reads, each at least
        // `frames` long, alive through the call.
        unsafe { ffi::obs_source_output_audio(self.source.0, &audio) };
    }

    fn gpu(&self) -> Option<GpuHandIn> {
        self.gpu.as_ref().map(|g| g.hand.clone())
    }

    /// Into the textures OBS draws, with OBS's colour matrix for the picture's colour
    /// space.
    fn video_gpu(
        &mut self,
        pic: &Picture,
        on_gpu: Option<&GpuPicture>,
        format: FrameFormat,
        tone: Option<ToneMap>,
    ) -> Result<(), String> {
        let Some(view) = &self.gpu else {
            return Err("no GPU view".into());
        };
        self.params.update(&format);
        view.put(
            pic,
            on_gpu,
            self.params.matrix,
            self.params.range_min,
            self.params.range_max,
            tone,
        )
    }
}
