//! The phone's sound with AAudio in its low-latency mode: the mix played
//! ([`Output`]: a data callback that calls [`Receiver::render_timed`], 48 kHz stereo float,
//! each block with its own time to the ear) and the microphone taken for talkback
//! ([`Mic`]: a data callback into [`Talkback::talk_feed`]).
//!
//! The output asks for an exclusive stream (the shortest path to the DAC) and takes a
//! shared one where the device has none. How a stream is opened, kept and opened again
//! after the system ended it, and what each block's time to the ear is: `idn_audio::aaudio`,
//! which the display library uses too. One that can't be opened again for a while is told
//! to the app, until it is back.

use idn_iem::receiver::Receiver;
use idn_iem::talkback::Talkback;
use std::sync::Arc;

#[cfg(target_os = "android")]
pub use imp::{Mic, Output};

#[cfg(not(target_os = "android"))]
pub use none::{Mic, Output};

#[cfg(not(target_os = "android"))]
mod none {
    use super::*;

    /// No sound output here (Android only).
    pub struct Output;

    impl Output {
        pub fn unsupported() -> String {
            "the library's own sound output is Android's (AAudio); render the mix instead".into()
        }

        pub fn start(_rx: Arc<Receiver>) -> Result<Output, String> {
            Err(Self::unsupported())
        }

        pub fn playing(&self) -> bool {
            false
        }
    }

    /// No microphone here (Android only).
    pub struct Mic;

    impl Mic {
        pub fn start(
            _tb: Arc<Talkback>,
            _say: impl FnMut(Option<String>) + Send + 'static,
        ) -> Result<Mic, String> {
            Err("the library's own microphone is Android's (AAudio): feed it instead".into())
        }
    }
}

#[cfg(target_os = "android")]
mod imp {
    use super::*;
    use idn_audio::aaudio::{self, Buffer, Content, Fill, Kept};
    use ndk::audio::{
        AudioCallbackResult, AudioDirection, AudioFormat, AudioInputPreset, AudioPerformanceMode,
        AudioStream, AudioStreamBuilder,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The mix playing on the device's output.
    pub struct Output {
        _kept: Kept,
    }

    impl Output {
        pub fn start(rx: Arc<Receiver>) -> Result<Output, String> {
            let r = rx.clone();
            let fill: Arc<Fill> = Arc::new(move |out: &mut [f32], latency: &dyn Fn() -> i64| {
                r.render_timed(out, latency());
            });
            let said = rx.clone();
            let mut buffer = Buffer::default();
            let kept = Kept::start(
                "idn-iem-out",
                move |lost| aaudio::open_output(true, Content::Music, &fill, &lost),
                move |s, fresh| {
                    // An underrun: its frames are heard later by a burst, and the engine
                    // finds its clock again.
                    if buffer.look(s, fresh) {
                        rx.note_output_error();
                    }
                },
                move |why| said.set_output_error(why),
            )?;
            Ok(Output { _kept: kept })
        }

        /// True while there is one, a lost stream's too: it is opened again by itself, and
        /// `say` told why it can't be yet.
        pub fn playing(&self) -> bool {
            true
        }
    }

    /// The microphone into the talkback.
    pub struct Mic {
        _kept: Kept,
    }

    impl Mic {
        /// Needs the app's `RECORD_AUDIO` permission (granted by the user). `say`: why the
        /// microphone is lost, once that has lasted, and `None` when it is back.
        pub fn start(
            tb: Arc<Talkback>,
            say: impl FnMut(Option<String>) + Send + 'static,
        ) -> Result<Mic, String> {
            let kept = Kept::start(
                "idn-iem-mic",
                move |lost| open_mic(tb.clone(), lost),
                |_, _| {},
                say,
            )?;
            Ok(Mic { _kept: kept })
        }
    }

    fn open_mic(tb: Arc<Talkback>, lost: Arc<AtomicBool>) -> Result<AudioStream, String> {
        let t = tb.clone();
        let s = AudioStreamBuilder::new()
            .map_err(|e| format!("AAudio: {e}"))?
            .direction(AudioDirection::Input)
            .format(AudioFormat::PCM_Float)
            .channel_count(1)
            .performance_mode(AudioPerformanceMode::LowLatency)
            // (Live performance: the lowest latency, no processing that delays the voice.)
            .input_preset(AudioInputPreset::VoicePerformance)
            .data_callback(Box::new(move |s, data, frames| {
                let ch = s.channel_count().max(1) as usize;
                let rate = s.sample_rate().max(1) as u32;
                let n = frames.max(0) as usize * ch;
                // SAFETY: AAudio hands `frames` frames of the stream's format (float,
                // checked below) to read.
                let pcm = unsafe { std::slice::from_raw_parts(data.cast::<f32>(), n) };
                let _ = t.talk_feed(pcm, rate, ch as u16);
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(move |_s, _e| lost.store(true, Ordering::SeqCst)))
            .open_stream()
            .map_err(|e| format!("AAudio (RECORD_AUDIO granted?): {e}"))?;
        if s.format() != AudioFormat::PCM_Float {
            return Err(format!("it gives {:?}", s.format()));
        }
        s.request_start()
            .map_err(|e| format!("AAudio start: {e}"))?;
        Ok(s)
    }
}
