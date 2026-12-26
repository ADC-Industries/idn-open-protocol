//! The phone's sound with AAudio in its low-latency mode: the mix played
//! ([`Output`]: a data callback that calls [`Receiver::render`], 48 kHz stereo float)
//! and the microphone taken for talkback ([`Mic`]: a data callback into
//! [`Talkback::talk_feed`]).
//!
//! The output asks for an exclusive stream (the shortest path to the DAC) and takes a
//! shared one where the device has none; its buffer starts at two bursts and grows by
//! one at each underrun (up to [`MAX_BURSTS`]). A stream the system ends (headphones
//! plugged in or out, a Bluetooth device, another app taking the device) is opened
//! again by the stream's own thread; one that can't be for [`LOST_SAID`] is told to the
//! app, until it is back. Each stream is made, kept and closed on a thread of
//! its own, so nothing here needs AAudio's objects to move between threads.

use idn_iem::receiver::Receiver;
use idn_iem::talkback::Talkback;
use std::sync::Arc;

/// The most bursts the output's buffer grows to after underruns.
pub const MAX_BURSTS: i32 = 8;

/// A stream lost this long is told of: changing from the speaker to headphones takes less.
#[cfg(any(target_os = "android", test))]
const LOST_SAID: std::time::Duration = std::time::Duration::from_secs(2);

/// A stream lost, and whether it was told of.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
struct Outage {
    since: Option<std::time::Instant>,
    said: bool,
}

#[cfg(any(target_os = "android", test))]
impl Outage {
    /// It couldn't be opened again at `now`: true when that is to be told, once.
    fn failed(&mut self, now: std::time::Instant) -> bool {
        let since = *self.since.get_or_insert(now);
        !self.said && now.duration_since(since) >= LOST_SAID && {
            self.said = true;
            true
        }
    }

    /// It is open again, or no longer wanted: true when it had been told of.
    fn over(&mut self) -> bool {
        self.since = None;
        std::mem::take(&mut self.said)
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
    use ndk::audio::{
        AudioCallbackResult, AudioContentType, AudioDirection, AudioFormat, AudioInputPreset,
        AudioPerformanceMode, AudioSharingMode, AudioStream, AudioStreamBuilder, AudioUsage,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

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
        /// look); a stream the system ended (`lost`) made again. `say`: why it can't be,
        /// once that has lasted, and `None` when it is over.
        fn start(
            name: &str,
            open: impl Fn(Arc<AtomicBool>) -> Result<AudioStream, String> + Send + 'static,
            mut look: impl FnMut(&AudioStream, bool) + Send + 'static,
            mut say: impl FnMut(Option<String>) + Send + 'static,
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
                    let mut outage = Outage::default();
                    while !st.load(Ordering::Relaxed) {
                        // (Both waits end at once when it is dropped: it is woken.)
                        std::thread::park_timeout(LOOK);
                        if st.load(Ordering::Relaxed) {
                            break;
                        }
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
                                    if outage.over() {
                                        say(None);
                                    }
                                }
                                Err(e) => {
                                    if outage.failed(Instant::now()) {
                                        say(Some(e));
                                    }
                                    std::thread::park_timeout(REOPEN_AFTER);
                                }
                            },
                        }
                    }
                    if outage.over() {
                        say(None);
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
                // (Waited for a sleep of up to 600 ms, on the app's thread.)
                t.thread().unpark();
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
            let said = rx.clone();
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
    use std::time::{Duration, Instant};

    /// A stream lost for a moment (headphones plugged in) isn't told of; one that stays
    /// away is, once, and its return too.
    #[test]
    fn a_stream_that_stays_lost_is_told_once() {
        let mut o = Outage::default();
        let t0 = Instant::now();
        assert!(!o.failed(t0));
        assert!(!o.over(), "back within the time: nothing to say");
        assert!(!o.failed(t0));
        assert!(!o.failed(t0 + LOST_SAID - Duration::from_millis(1)));
        assert!(o.failed(t0 + LOST_SAID));
        assert!(!o.failed(t0 + 2 * LOST_SAID), "once");
        assert!(o.over());
        assert!(!o.over());
    }
}
