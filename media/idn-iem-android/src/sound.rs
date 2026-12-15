//! The phone's sound with AAudio in its low-latency mode: the mix played
//! ([`Output`]: a data callback that calls [`Receiver::render`], 48 kHz stereo float)
//! and the microphone taken for talkback ([`Mic`]: a data callback into
//! [`Talkback::talk_feed`]).
//!
//! The output asks for an exclusive stream (the shortest path to the DAC) and takes a
//! shared one where the device has none; its buffer starts at two bursts and grows by
//! one at each underrun (up to [`MAX_BURSTS`]). A stream the system ends (headphones
//! plugged in or out, a Bluetooth device, another app taking the device) is opened
//! again by the stream's own thread. Each stream is made, kept and closed on a thread of
//! its own, so nothing here needs AAudio's objects to move between threads.

use idn_iem::receiver::Receiver;
use idn_iem::talkback::Talkback;
use std::sync::Arc;

/// The most bursts the output's buffer grows to after underruns.
pub const MAX_BURSTS: i32 = 8;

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
    }

    /// No microphone here (Android only).
    pub struct Mic;

    impl Mic {
        pub fn start(_tb: Arc<Talkback>) -> Result<Mic, String> {
            Err("the library's own microphone is Android's (AAudio): feed it instead".into())
        }
    }
}

#[cfg(target_os = "android")]
mod imp {
    use super::*;
    use ndk::audio::{
        AudioCallbackResult, AudioContentType, AudioDirection, AudioFormat, AudioInputPreset,
        AudioPerformanceMode, AudioSharingMode, AudioStream, AudioStreamBuilder, AudioUsage,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    const RATE: i32 = 48_000;
    /// How often a stream's thread looks at it (underruns, the latency, a lost stream).
    const LOOK: Duration = Duration::from_millis(100);
    /// The wait before opening a lost stream again after a failed try.
    const REOPEN_AFTER: Duration = Duration::from_millis(500);

    /// A stream kept on a thread of its own until dropped.
    struct Kept {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Kept {
        /// `open` made and started on the thread (its first result returned here), then
        /// `look` called every [`LOOK`] with it (and whether it is new since the last
        /// look); a stream the system ended (`lost`) made again.
        fn start(
            name: &str,
            open: impl Fn(Arc<AtomicBool>) -> Result<AudioStream, String> + Send + 'static,
            mut look: impl FnMut(&AudioStream, bool) + Send + 'static,
        ) -> Result<Kept, String> {
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::channel::<Result<(), String>>();
            let st = stop.clone();
            let thread = std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    let lost = Arc::new(AtomicBool::new(false));
                    let mut s = match open(lost.clone()) {
                        Ok(s) => {
                            let _ = tx.send(Ok(()));
                            Some(s)
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };
                    let mut fresh = true;
                    while !st.load(Ordering::Relaxed) {
                        std::thread::sleep(LOOK);
                        if lost.swap(false, Ordering::SeqCst)
                            && let Some(old) = s.take()
                        {
                            let _ = old.request_stop();
                        }
                        match &s {
                            Some(stream) => {
                                look(stream, fresh);
                                fresh = false;
                            }
                            None => match open(lost.clone()) {
                                Ok(n) => {
                                    s = Some(n);
                                    fresh = true;
                                }
                                Err(_) => std::thread::sleep(REOPEN_AFTER),
                            },
                        }
                    }
                    if let Some(s) = s {
                        let _ = s.request_stop();
                    }
                })
                .map_err(|e| format!("a sound thread: {e}"))?;
            match rx.recv() {
                Ok(Ok(())) => Ok(Kept {
                    stop,
                    thread: Some(thread),
                }),
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("the sound thread ended".into())
                }
            }
        }
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// The mix playing on the device's output.
    pub struct Output {
        _kept: Kept,
    }

    impl Output {
        pub fn start(rx: Arc<Receiver>) -> Result<Output, String> {
            let r = rx.clone();
            let mut xruns = 0;
            let kept = Kept::start(
                "idn-iem-out",
                move |lost| open_output(r.clone(), lost),
                move |s, fresh| {
                    // An underrun: one burst more of buffer, up to MAX_BURSTS (a new
                    // stream counts from nothing).
                    if fresh {
                        xruns = 0;
                    }
                    let n = s.x_run_count();
                    if n > xruns {
                        xruns = n;
                        let burst = s.frames_per_burst().max(1);
                        let now = s.buffer_size_in_frames();
                        if now < burst * MAX_BURSTS {
                            let _ = s.set_buffer_size_in_frames(now + burst);
                        }
                    }
                    // The output's latency: the frames written and not yet heard.
                    let queued = match s.timestamp(ndk::audio::Clockid::Monotonic) {
                        Ok(t) => s.frames_written() - t.frame_position,
                        Err(_) => i64::from(s.buffer_size_in_frames()),
                    };
                    rx.set_output_latency_ms(queued.max(0) as f32 * 1000.0 / RATE as f32);
                },
            )?;
            Ok(Output { _kept: kept })
        }
    }

    fn open_output(rx: Arc<Receiver>, lost: Arc<AtomicBool>) -> Result<AudioStream, String> {
        let mut why = String::new();
        for sharing in [AudioSharingMode::Exclusive, AudioSharingMode::Shared] {
            let r = rx.clone();
            let l = lost.clone();
            let built = AudioStreamBuilder::new()
                .map_err(|e| format!("AAudio: {e}"))?
                .direction(AudioDirection::Output)
                .format(AudioFormat::PCM_Float)
                .channel_count(2)
                .sample_rate(RATE)
                .performance_mode(AudioPerformanceMode::LowLatency)
                .sharing_mode(sharing)
                .usage(AudioUsage::Media)
                .content_type(AudioContentType::Music)
                .data_callback(Box::new(move |_s, data, frames| {
                    let n = frames.max(0) as usize * 2;
                    // SAFETY: AAudio hands `frames` frames of the stream's format (two
                    // float channels, as checked below) to fill.
                    let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), n) };
                    r.render(out);
                    AudioCallbackResult::Continue
                }))
                .error_callback(Box::new(move |_s, _e| l.store(true, Ordering::SeqCst)))
                .open_stream();
            let s = match built {
                Ok(s) => s,
                Err(e) => {
                    why = format!("AAudio: {e}");
                    continue;
                }
            };
            // (Another rate or width would play at the wrong speed, or garbled.)
            if s.sample_rate() != RATE
                || s.channel_count() != 2
                || s.format() != AudioFormat::PCM_Float
            {
                why = format!(
                    "the output gives {} Hz, {} channels, {:?}",
                    s.sample_rate(),
                    s.channel_count(),
                    s.format()
                );
                continue;
            }
            let burst = s.frames_per_burst().max(1);
            let _ = s.set_buffer_size_in_frames(burst * 2);
            s.request_start()
                .map_err(|e| format!("AAudio start: {e}"))?;
            return Ok(s);
        }
        Err(format!("no sound output at 48 kHz stereo: {why}"))
    }

    /// The microphone into the talkback.
    pub struct Mic {
        _kept: Kept,
    }

    impl Mic {
        /// Needs the app's `RECORD_AUDIO` permission (granted by the user).
        pub fn start(tb: Arc<Talkback>) -> Result<Mic, String> {
            let kept = Kept::start(
                "idn-iem-mic",
                move |lost| open_mic(tb.clone(), lost),
                |_, _| {},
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
            .map_err(|e| format!("the microphone (RECORD_AUDIO granted?): {e}"))?;
        if s.format() != AudioFormat::PCM_Float {
            return Err(format!("the microphone gives {:?}", s.format()));
        }
        s.request_start()
            .map_err(|e| format!("the microphone's start: {e}"))?;
        Ok(s)
    }
}
