//! The phone's sound with AAudio in its low-latency mode: the mix played
//! ([`Output`]: a data callback that calls [`Receiver::render_timed`], 48 kHz stereo float,
//! each block with its own time to the ear) and the microphone taken for talkback
//! ([`Mic`]: a data callback into [`Talkback::talk_feed`]).
//!
//! The output asks for an exclusive stream (the shortest path to the DAC) and takes a
//! shared one where the device has none. How a stream is opened, kept and opened again
//! after the system ended it, and what each block's time to the ear is: `idn_audio::aaudio`,
//! which the display library uses too. One that can't be opened again for a while is told
//! to the app, until it is back. What the device really gave (older phones often refuse the
//! exclusive or the low-latency mode without an error) is [`Output::given`].

use idn_iem::receiver::Receiver;
use idn_iem::talkback::Talkback;
use serde_json::{Value, json};
use std::sync::Arc;

/// How the device plays a stream: AAudio's performance mode, as given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Performance {
    LowLatency,
    /// Neither of the others: the device's ordinary, slower way.
    Ordinary,
    PowerSaving,
}

/// What the device gave when the output was opened, which may be less than was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Given {
    /// A stream of its own (the shortest path), not one mixed with other programs'.
    pub exclusive: bool,
    pub performance: Performance,
    /// Frames the device takes at once, and frames its buffer is filled to now.
    pub burst: i32,
    pub buffer: i32,
    /// Frames a second.
    pub rate: i32,
}

impl Given {
    /// No low-latency output: the musician hears the mix clearly later than on other phones.
    pub fn slow(&self) -> bool {
        self.performance != Performance::LowLatency
    }

    /// As the status has it (`output`).
    pub fn to_json(&self) -> Value {
        let ms = |frames: i32| {
            (f64::from(frames) * 10_000.0 / f64::from(self.rate.max(1))).round() / 10.0
        };
        json!({
            "sharing": if self.exclusive { "exclusive" } else { "shared" },
            "performance": match self.performance {
                Performance::LowLatency => "low_latency",
                Performance::Ordinary => "none",
                Performance::PowerSaving => "power_saving",
            },
            "slow": self.slow(),
            "burst_frames": self.burst,
            "burst_ms": ms(self.burst),
            "buffer_ms": ms(self.buffer),
        })
    }
}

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

        pub fn given(&self) -> Option<Given> {
            None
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
        AudioSharingMode, AudioStream, AudioStreamBuilder,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError};

    /// What the device gave for `s`, asked of the open stream.
    fn given(s: &AudioStream) -> Given {
        Given {
            exclusive: matches!(s.sharing_mode(), AudioSharingMode::Exclusive),
            performance: match s.performance_mode() {
                AudioPerformanceMode::LowLatency => Performance::LowLatency,
                AudioPerformanceMode::PowerSaving => Performance::PowerSaving,
                _ => Performance::Ordinary,
            },
            burst: s.frames_per_burst(),
            buffer: s.buffer_size_in_frames(),
            rate: s.sample_rate(),
        }
    }

    /// The mix playing on the device's output.
    pub struct Output {
        _kept: Kept,
        /// Written by the thread that keeps the stream, never by the device's sound thread.
        given: Arc<Mutex<Option<Given>>>,
    }

    impl Output {
        pub fn start(rx: Arc<Receiver>) -> Result<Output, String> {
            let r = rx.clone();
            let fill: Arc<Fill> = Arc::new(move |out: &mut [f32], latency: &dyn Fn() -> i64| {
                r.render_timed(out, latency());
            });
            let said = rx.clone();
            let mut buffer = Buffer::default();
            let shown: Arc<Mutex<Option<Given>>> = Arc::default();
            let (seen, gone) = (shown.clone(), shown.clone());
            let kept = Kept::start(
                "idn-iem-out",
                move |lost| aaudio::open_output(true, Content::Music, &fill, &lost),
                move |s, fresh| {
                    // An underrun: its frames are heard later by a burst, and the engine
                    // finds its clock again.
                    if buffer.look(s, fresh) {
                        rx.note_output_error();
                    }
                    // (After the look, which may have grown the buffer.)
                    *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(given(s));
                },
                move |why| {
                    if why.is_some() {
                        *gone.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    }
                    said.set_output_error(why);
                },
            )?;
            Ok(Output {
                _kept: kept,
                given: shown,
            })
        }

        /// True while there is one, a lost stream's too: it is opened again by itself, and
        /// `say` told why it can't be yet.
        pub fn playing(&self) -> bool {
            true
        }

        /// What the device gave: `None` in the first tenth of a second, and while a lost
        /// output can't be opened again.
        pub fn given(&self) -> Option<Given> {
            *self.given.lock().unwrap_or_else(PoisonError::into_inner)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The status says what the device gave, in the words the app developer's guide has.
    #[test]
    fn what_the_device_gave_as_the_status_has_it() {
        let fast = Given {
            exclusive: true,
            performance: Performance::LowLatency,
            burst: 96,
            buffer: 192,
            rate: 48_000,
        };
        assert_eq!(
            fast.to_json(),
            json!({"sharing": "exclusive", "performance": "low_latency", "slow": false,
                "burst_frames": 96, "burst_ms": 2.0, "buffer_ms": 4.0})
        );
    }

    /// Only a phone without a low-latency output is called slow: a shared stream isn't by
    /// itself.
    #[test]
    fn a_phone_without_low_latency_is_slow() {
        let shared = Given {
            exclusive: false,
            performance: Performance::LowLatency,
            burst: 240,
            buffer: 480,
            rate: 48_000,
        };
        assert!(!shared.slow());
        assert_eq!(shared.to_json()["sharing"], "shared");
        for (performance, name) in [
            (Performance::Ordinary, "none"),
            (Performance::PowerSaving, "power_saving"),
        ] {
            let v = Given {
                performance,
                burst: 962,
                ..shared
            }
            .to_json();
            assert_eq!(
                (&v["performance"], &v["slow"]),
                (&json!(name), &json!(true))
            );
            assert_eq!(v["burst_ms"], 20.0);
        }
    }
}
