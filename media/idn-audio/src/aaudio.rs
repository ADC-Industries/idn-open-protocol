//! Android's sound output with AAudio in its low-latency mode, for the libraries that run
//! inside an app: the display's and the in-ear mix's.
//!
//! [`open_output`] asks for the shortest path to the DAC and hands each block out to be
//! filled, with the time until it is heard, from the stream's own timestamps
//! ([`block_latency_ns`]). Its buffer starts at two bursts and grows by one at each
//! underrun, up to [`MAX_BURSTS`] ([`Buffer`]). A stream the system ends (headphones
//! plugged in or out, HDMI unplugged, another app taking the device) is opened again by
//! the stream's own thread ([`Kept`]); one that can't be for [`LOST_SAID`] is told of,
//! until it is back. Each stream is made, kept and closed on a thread of its own, so
//! nothing here needs AAudio's objects to move between threads.

/// The most bursts an output's buffer grows to after underruns.
pub const MAX_BURSTS: i32 = 8;

/// A stream lost this long is told of: changing from the speaker to headphones takes less.
pub const LOST_SAID: std::time::Duration = std::time::Duration::from_secs(2);

/// How long after `now` (ns of the clock of the stream's timestamps) the next frame written
/// is heard: `written` frames were given to the stream so far, and its frame `position` was
/// heard at `at`. Never before now.
fn until_heard(written: i64, position: i64, at: i64, now: i64, rate: i64) -> i64 {
    let queued = i128::from(written - position) * 1_000_000_000 / i128::from(rate.max(1));
    let left = i128::from(at) + queued - i128::from(now);
    left.clamp(0, i128::from(i64::MAX)) as i64
}

/// A stream lost, and whether it was told of.
#[derive(Default)]
struct Outage {
    since: Option<std::time::Instant>,
    said: bool,
}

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

/// What an output plays, as the system sorts its sounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content {
    Music,
    /// The sound of a picture.
    Movie,
}

#[cfg(target_os = "android")]
pub use imp::{Buffer, Fill, Kept, RATE, block_latency_ns, open_output};

#[cfg(target_os = "android")]
mod imp {
    use super::*;
    use idn_open_protocol::ptp::mono_ns;
    use ndk::audio::{
        AudioCallbackResult, AudioContentType, AudioDirection, AudioFormat, AudioPerformanceMode,
        AudioSharingMode, AudioStream, AudioStreamBuilder, AudioUsage, Clockid,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    /// The rate outputs are opened at.
    pub const RATE: i32 = 48_000;
    /// How often a stream's thread looks at it (underruns, the latency, a lost stream).
    const LOOK: Duration = Duration::from_millis(100);
    /// The wait before opening a lost stream again after a failed try.
    const REOPEN_AFTER: Duration = Duration::from_millis(500);

    /// How long from now until the first frame of the block being filled is heard, ns; in
    /// the stream's callback. Before the stream can tell (its first moments): what is
    /// written and not yet read by the device.
    pub fn block_latency_ns(s: &AudioStream) -> i64 {
        let rate = i64::from(s.sample_rate().max(1));
        let written = s.frames_written();
        match s.timestamp(Clockid::Monotonic) {
            Ok(t) => until_heard(
                written,
                t.frame_position,
                t.time_nanoseconds,
                mono_ns(),
                rate,
            ),
            Err(_) => (written - s.frames_read()).max(0) * 1_000_000_000 / rate,
        }
    }

    /// An output's buffer, grown by a burst at each underrun.
    #[derive(Default)]
    pub struct Buffer {
        xruns: i32,
    }

    impl Buffer {
        /// Looks at the stream (`fresh`: another one than at the last look, which counts
        /// from nothing). True if it ran out of sound since.
        pub fn look(&mut self, s: &AudioStream, fresh: bool) -> bool {
            if fresh {
                self.xruns = 0;
            }
            let n = s.x_run_count();
            if n <= self.xruns {
                return false;
            }
            self.xruns = n;
            let burst = s.frames_per_burst().max(1);
            let now = s.buffer_size_in_frames();
            if now < burst * MAX_BURSTS {
                let _ = s.set_buffer_size_in_frames(now + burst);
            }
            true
        }
    }

    /// Whether a stream's thread is to end, and whether its stream is wanted now.
    struct Asked {
        stop: AtomicBool,
        wanted: AtomicBool,
    }

    /// A stream kept on a thread of its own until dropped.
    pub struct Kept {
        asked: Arc<Asked>,
        thread: Option<JoinHandle<()>>,
    }

    impl Kept {
        /// `open` made and started on the thread (its first result returned here), then
        /// `look` called every 100 ms with it (and whether it is new since the last
        /// look); a stream the system ended (`open` is given where that is told) made
        /// again. `say`: why it can't be, once that has lasted, and `None` when it is over.
        pub fn start(
            name: &str,
            open: impl Fn(Arc<AtomicBool>) -> Result<AudioStream, String> + Send + 'static,
            look: impl FnMut(&AudioStream, bool) + Send + 'static,
            say: impl FnMut(Option<String>) + Send + 'static,
        ) -> Result<Kept, String> {
            let (tx, rx) = mpsc::channel::<Result<(), String>>();
            let kept = Kept::spawn(name, true, move |asked| {
                let lost = Arc::new(AtomicBool::new(false));
                match open(lost.clone()) {
                    Ok(s) => {
                        let _ = tx.send(Ok(()));
                        keep(&asked, lost, Some(s), open, look, say);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            })?;
            match rx.recv() {
                Ok(Ok(())) => Ok(kept),
                Ok(Err(e)) => Err(e),
                Err(_) => Err("the sound thread ended".into()),
            }
        }

        /// The same with nothing open until it is wanted ([`Kept::want`]): returns at once,
        /// and a stream that won't open is tried again and again, and told of.
        pub fn idle(
            name: &str,
            open: impl Fn(Arc<AtomicBool>) -> Result<AudioStream, String> + Send + 'static,
            look: impl FnMut(&AudioStream, bool) + Send + 'static,
            say: impl FnMut(Option<String>) + Send + 'static,
        ) -> Result<Kept, String> {
            Kept::spawn(name, false, move |asked| {
                let lost = Arc::new(AtomicBool::new(false));
                keep(&asked, lost, None, open, look, say);
            })
        }

        /// The stream wanted from now on, or not: opened or closed by its own thread.
        /// Waits for neither.
        pub fn want(&self, on: bool) {
            if self.asked.wanted.swap(on, Ordering::SeqCst) != on
                && let Some(t) = &self.thread
            {
                t.thread().unpark();
            }
        }

        fn spawn(
            name: &str,
            wanted: bool,
            f: impl FnOnce(Arc<Asked>) + Send + 'static,
        ) -> Result<Kept, String> {
            let asked = Arc::new(Asked {
                stop: AtomicBool::new(false),
                wanted: AtomicBool::new(wanted),
            });
            let a = asked.clone();
            let thread = std::thread::Builder::new()
                .name(name.into())
                .spawn(move || f(a))
                .map_err(|e| format!("a sound thread: {e}"))?;
            Ok(Kept {
                asked,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Kept {
        fn drop(&mut self) {
            self.asked.stop.store(true, Ordering::SeqCst);
            if let Some(t) = self.thread.take() {
                // (Waited for a sleep of up to 600 ms, on the app's thread.)
                t.thread().unpark();
                let _ = t.join();
            }
        }
    }

    /// A stream's thread, from its first stream `s` (or none yet) until it is to end.
    fn keep(
        asked: &Asked,
        lost: Arc<AtomicBool>,
        mut s: Option<AudioStream>,
        open: impl Fn(Arc<AtomicBool>) -> Result<AudioStream, String>,
        mut look: impl FnMut(&AudioStream, bool),
        mut say: impl FnMut(Option<String>),
    ) {
        let mut fresh = true;
        let mut outage = Outage::default();
        // (Every wait ends at once when it is dropped or wanted: it is woken.)
        let mut wait = if s.is_some() { LOOK } else { Duration::ZERO };
        while !asked.stop.load(Ordering::SeqCst) {
            if !asked.wanted.load(Ordering::SeqCst) {
                if let Some(old) = s.take() {
                    let _ = old.request_stop();
                }
                if outage.over() {
                    say(None);
                }
                wait = Duration::ZERO;
                std::thread::park();
                continue;
            }
            std::thread::park_timeout(wait);
            wait = LOOK;
            if asked.stop.load(Ordering::SeqCst) || !asked.wanted.load(Ordering::SeqCst) {
                continue;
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
                        wait = REOPEN_AFTER;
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
    }

    /// Fills a block of an output: two channels side by side, and on asking how long from
    /// now its first frame is heard, in nanoseconds. Called on the device's sound thread.
    pub type Fill = dyn Fn(&mut [f32], &dyn Fn() -> i64) + Send + Sync;

    /// An output of two float channels at [`RATE`], started, each block filled by `fill`.
    /// `alone`: an exclusive stream is tried first (the shortest path to the DAC), then one
    /// shared with other programs. `lost` is set when the system ends the stream.
    pub fn open_output(
        alone: bool,
        content: Content,
        fill: &Arc<Fill>,
        lost: &Arc<AtomicBool>,
    ) -> Result<AudioStream, String> {
        let mut why = String::new();
        for exclusive in [true, false] {
            if exclusive && !alone {
                continue;
            }
            let fill = fill.clone();
            let l = lost.clone();
            let built = AudioStreamBuilder::new()
                .map_err(|e| format!("AAudio: {e}"))?
                .direction(AudioDirection::Output)
                .format(AudioFormat::PCM_Float)
                .channel_count(2)
                .sample_rate(RATE)
                .performance_mode(AudioPerformanceMode::LowLatency)
                .sharing_mode(if exclusive {
                    AudioSharingMode::Exclusive
                } else {
                    AudioSharingMode::Shared
                })
                .usage(AudioUsage::Media)
                .content_type(match content {
                    Content::Music => AudioContentType::Music,
                    Content::Movie => AudioContentType::Movie,
                })
                .data_callback(Box::new(move |s, data, frames| {
                    let n = frames.max(0) as usize * 2;
                    // SAFETY: AAudio hands `frames` frames of the stream's format (two
                    // float channels, as checked below) to fill.
                    let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), n) };
                    fill(out, &|| block_latency_ns(s));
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// The next frame's time to the ear: what waits before it, less the time since the
    /// stream's last word, and never less than nothing.
    #[test]
    fn a_block_s_time_to_the_ear() {
        let ms = 1_000_000;
        // 480 frames wait; one was heard 3 ms ago.
        assert_eq!(until_heard(9_600, 9_120, 50 * ms, 53 * ms, 48_000), 7 * ms);
        // A word from the near future (the frame is on its way to the speaker).
        assert_eq!(until_heard(9_600, 9_600, 55 * ms, 53 * ms, 48_000), 2 * ms);
        assert_eq!(until_heard(9_600, 9_600, 50 * ms, 53 * ms, 48_000), 0);
        // After hours of playing.
        let day = 86_400 * 48_000;
        assert_eq!(until_heard(day + 48, day, 0, 0, 48_000), ms);
    }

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
