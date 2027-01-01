//! A source's sound on a sound card's output. This opens the device; what plays there is
//! placed and mixed by the sound engine's ends ([`crate::timed`], [`crate::timed_recv`]),
//! which the device's callback asks for each block.

use crate::card_side::CardSide;
use cpal::traits::{DeviceTrait, StreamTrait};
use idn_common::sync::LockOk as _;
use idn_sound::counted::Counted;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// How to play.
#[derive(Debug, Clone)]
pub struct PlaybackConfig {
    /// The device's name or identifier ([`crate::devices`]), or the default playback
    /// device.
    pub device: Option<String>,
    /// About how long the sound may take to be heard, in milliseconds: the device is asked
    /// for a buffer of about a quarter of it (at least 5 ms). Default 60. (The delay sound
    /// is played at is its receiver's: [`crate::timed_recv::DelayMode`].)
    pub latency_ms: u32,
    /// The device's buffer in frames, instead of a quarter of the latency (at least
    /// 5 ms); for the ultra-low mode (idn-routing.md §A.12) on a device that keeps up.
    pub device_buffer: Option<u32>,
    /// The rate to run the device at where it offers it (the rate its sound comes at:
    /// then nothing is converted); default: the device's own.
    pub sample_rate: Option<u32>,
    /// The channels to open the device with where it offers them at its rate (a
    /// multichannel card whose default is stereo); default: the device's own.
    pub channels: Option<u16>,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        PlaybackConfig {
            device: None,
            latency_ms: 60,
            device_buffer: None,
            sample_rate: None,
            channels: None,
        }
    }
}

/// A playback's device and what it asked for so far, from [`Playback::stats`]. How each
/// source is played is on the state of the end that plays it
/// ([`crate::timed_recv::Receiver::playout`], [`Playback::timed_line`]).
#[derive(Debug, Clone, Default)]
pub struct PlaybackStats {
    /// The device's name.
    pub device: String,
    /// The rate it runs at.
    pub device_rate: u32,
    /// The channels it is open with.
    pub device_channels: u16,
    /// The largest block it asked for in the last 10 to 20 seconds, in frames (0 before the
    /// first).
    pub device_block: u32,
    /// Frames it asked for (silence included).
    pub frames_out: u64,
    /// Errors the audio system reported.
    pub errors: u64,
    /// The latency asked for ([`PlaybackConfig::latency_ms`]).
    pub target_ms: u32,
}

/// What plays: a cpal stream, or Windows' low-latency shared mode.
enum Out {
    Cpal {
        _s: cpal::Stream,
    },
    #[cfg(windows)]
    Low {
        _l: crate::wasapi_low::LowLatency,
    },
}

/// A running playback; drop it to stop.
pub struct Playback {
    _stream: Out,
    /// What the card's callback fills first, and counts.
    card: Arc<CardSide>,
    /// The latency asked for, ms.
    latency_ms: u32,
    /// What [`Playback::push`] plays on: the engine's receiving side and the count of the
    /// samples, made at the first block.
    pushed: Mutex<Option<(crate::timed::TimedIn, Counted)>>,
    /// Its errors' words and its progress, for [`Playback::status`].
    health: crate::health::SharedHealth,
    /// What plays on the sound engine's ends, shared with the card's thread.
    timed: Arc<crate::timed::Shared>,
    device_rate: u32,
}

impl Playback {
    /// Opens the device and starts it, silent until something plays: sources given to
    /// [`receiver`](Self::receiver), or one to [`timed`](Self::timed) or
    /// [`push`](Self::push).
    pub fn start(cfg: &PlaybackConfig) -> io::Result<Playback> {
        crate::said::ready();
        let device = crate::find_device(cfg.device.as_deref(), false)?;
        let default = device.default_output_config().map_err(crate::cpal_err)?;
        let (dev_rate, dev_ch) =
            crate::pick_format(&device, false, &default, cfg.sample_rate, cfg.channels);
        let name = crate::name_of(&device);
        let card = Arc::new(CardSide::new(dev_rate, dev_ch, &name));
        let health = crate::health::SharedHealth::default();
        let timed = Arc::new(crate::timed::Shared::default());
        // A device buffer of about a quarter of the latency: ALSA otherwise opens some
        // devices with their largest (hundreds of ms), which the latency can't cover. At
        // least 5 ms: at 10 ms latency a 2.5 ms one (120 frames) underran about 30 times a
        // second on the lab host (ALSA loopback), 5 ms none.
        let want = cfg.device_buffer.map_or(
            (dev_rate as u64 * cfg.latency_ms.max(4) as u64 / 4000)
                .max(dev_rate as u64 / 200)
                .clamp(64, 1 << 16) as u32,
            |f| f.clamp(16, 1 << 16),
        );
        // Windows: under the shared engine's 10 ms, its low-latency mode (R.30 step 6),
        // when the device's mix format is what cpal reports (it is: cpal opens WASAPI in it).
        #[cfg(windows)]
        if crate::wasapi_low::wanted(want, dev_rate) {
            let low = crate::wasapi_low::mix_format(
                cfg.device
                    .as_deref()
                    .map(|_| crate::name_of(&device))
                    .as_deref(),
            )
            .and_then(|(r, c)| {
                if (r, c) != (dev_rate, dev_ch) {
                    return Err(io::Error::other(format!(
                        "mix format {r} Hz {c} ch, cpal {dev_rate} Hz {dev_ch} ch"
                    )));
                }
                crate::wasapi_low::start(
                    cfg.device
                        .as_deref()
                        .map(|_| crate::name_of(&device))
                        .as_deref(),
                    card.clone(),
                    timed.clone(),
                    want,
                    {
                        let (card, health, timed) = (card.clone(), health.clone(), timed.clone());
                        move |why| {
                            card.note_error();
                            timed.card_fault();
                            health.error(why);
                        }
                    },
                    {
                        let (card, timed) = (card.clone(), timed.clone());
                        let ran_empty = crate::said::RanEmpty::new(health.clone());
                        move || {
                            card.note_error();
                            timed.card_fault();
                            ran_empty.tell();
                        }
                    },
                )
            });
            match low {
                Ok(l) => {
                    let out = Out::Low { _l: l };
                    return Ok(Self::running(out, card, cfg.latency_ms, health, timed));
                }
                Err(e) => idn_open_protocol::log::log(&format!(
                    "audio playback: {e}; using the shared engine"
                )),
            }
        }
        let buffer = crate::fixed_buffer(default.buffer_size(), want);
        let fmt = default.sample_format();
        let mut stream = None;
        for size in [
            buffer.map(cpal::BufferSize::Fixed),
            Some(cpal::BufferSize::Default),
        ]
        .into_iter()
        .flatten()
        {
            let config = cpal::StreamConfig {
                channels: dev_ch,
                sample_rate: dev_rate,
                buffer_size: size,
            };
            let timing = Arc::new(Timing::default());
            let frames = match size {
                cpal::BufferSize::Fixed(n) => Some(n),
                cpal::BufferSize::Default => None,
            };
            // Counted here, on the stream's own thread; its words into the health and the
            // log on another ([`crate::said`]).
            let hint = frames.map_or(String::new(), |n| {
                format!(
                    " (a {n}-frame device buffer: if these keep coming, a larger --device-buffer)"
                )
            });
            let (err_card, err_health) = (card.clone(), health.clone());
            let faults = crate::said::Faults::new(
                "audio playback",
                (frames, dev_rate),
                hint,
                timing.clone(),
                move |e| err_health.error_of(e),
            );
            let err_timed = timed.clone();
            let on_err = move |e: cpal::Error| {
                err_card.note_error();
                err_timed.card_fault();
                faults.tell(e);
            };
            let r = match fmt {
                cpal::SampleFormat::I16 => {
                    build::<i16>(&device, config, &card, &timed, &timing, on_err)
                }
                cpal::SampleFormat::I32 => {
                    build::<i32>(&device, config, &card, &timed, &timing, on_err)
                }
                cpal::SampleFormat::U16 => {
                    build::<u16>(&device, config, &card, &timed, &timing, on_err)
                }
                _ => build::<f32>(&device, config, &card, &timed, &timing, on_err),
            };
            match r {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) if matches!(size, cpal::BufferSize::Fixed(_)) => {
                    idn_open_protocol::log::log(&format!(
                        "audio playback: device buffer of {want} frames refused ({e}); using the default"
                    ));
                }
                Err(e) => return Err(crate::cpal_err(e)),
            }
        }
        let stream = stream.expect("built or returned");
        // (An attempt given up on that ended later isn't this stream's end.)
        health.clear_ended();
        stream.play().map_err(crate::cpal_err)?;
        let out = Out::Cpal { _s: stream };
        Ok(Self::running(out, card, cfg.latency_ms, health, timed))
    }

    /// The playback of the stream `out`, which plays what `card` and `timed` give it.
    fn running(
        out: Out,
        card: Arc<CardSide>,
        latency_ms: u32,
        health: crate::health::SharedHealth,
        timed: Arc<crate::timed::Shared>,
    ) -> Playback {
        Playback {
            _stream: out,
            pushed: Mutex::default(),
            device_rate: card.rate(),
            card,
            latency_ms,
            health,
            timed,
        }
    }

    /// The receiving side of the sound engine's playing end on this device: blocks that
    /// arrive with an account (`AudioIn::account`) go in there, and are played by their
    /// numbers, however the device was opened.
    pub fn timed(&self) -> crate::timed::TimedIn {
        crate::timed::TimedIn::new(self.timed.clone(), self.device_rate, self.device_channels())
    }

    /// This device as a receiver's on the sound engine (`crate::timed_recv`): blocks that
    /// arrive with an account go in there, from any number of sources, each played by its
    /// numbers at a delay of its own. Once for each playback started: a second one is not
    /// played.
    pub fn receiver(
        &self,
        settings: crate::timed_recv::ReceiveSettings,
    ) -> crate::timed_recv::Receiver {
        let (receiver, out) =
            crate::timed_recv::ends(self.device_rate, self.device_channels(), settings);
        self.timed.play_receiver(out);
        receiver
    }

    /// What plays by [`timed`](Self::timed) or [`push`](Self::push), for a status line.
    /// `None` while nothing does.
    pub fn timed_line(&self) -> Option<String> {
        self.timed.line()
    }

    /// Queues a block of planar f32 sound (an `AudioIn`'s `channels` at its
    /// `header.sample_rate`). Channels map one to one onto the device's; a mono source
    /// plays on the first two. Never blocks for long. (It takes the place of
    /// [`timed`](Self::timed): one of the two, not both.)
    pub fn push(&self, sample_rate: u32, channels: &[Vec<f32>]) {
        self.push_timed(sample_rate, channels, None);
    }

    /// [`push`](Self::push) with the block's site time (`idn_open_protocol::audio::
    /// site_time`). When its samples are played says a count of them, held to that time or to
    /// when they arrive (`idn_sound::counted`).
    pub fn push_timed(&self, sample_rate: u32, channels: &[Vec<f32>], site_ns: Option<i128>) {
        let (now, clock) = crate::timed::now();
        let len = channels.iter().map(Vec::len).min().unwrap_or(0);
        let mut pushed = self.pushed.lock_ok();
        let (sound, counted) = pushed.get_or_insert_with(|| (self.timed(), Counted::default()));
        let account = counted.account(site_ns, sample_rate, len, now);
        sound.arrived_at(&account, channels, now, clock);
    }

    /// The source of what is [pushed](Self::push_timed) was connected to again: it may be
    /// another program by now. Its count begins anew, unless its sound goes on without a gap.
    /// To be said before the first block over the new connection.
    pub fn another_connection(&self) {
        if let Some((_, counted)) = &mut *self.pushed.lock_ok() {
            counted.another_connection();
        }
    }

    /// How long after the device asks for a block it is heard (its buffer and output
    /// latency, from its callback timestamps; zero until the first).
    pub fn output_delay(&self) -> std::time::Duration {
        self.card.output_delay()
    }

    /// The device's clock as its callbacks show it: frames played, when the last were asked
    /// for (`idn_open_protocol::ptp::mono_ns`), and its nominal rate. `None` before the
    /// first.
    pub fn clock(&self) -> Option<(u64, i64, u32)> {
        self.card.clock()
    }

    /// The device's health: running, failing (recent errors) or lost (it stopped taking
    /// sound), with why.
    pub fn status(&self) -> crate::DeviceStatus {
        self.health
            .status(self.card.frames(), self.card.errors(), None)
    }

    /// Calls `f` from a thread of its own with the status at once and at each change of
    /// state (polled every 250 ms), until this playback is dropped: to reopen a device
    /// that was lost, and show why.
    pub fn on_status(&self, f: impl Fn(&crate::DeviceStatus) + Send + 'static) {
        let (health, card) = (Arc::downgrade(&self.health), self.card.clone());
        crate::health::watch(
            move || {
                let h = health.upgrade()?;
                Some(h.status(card.frames(), card.errors(), None))
            },
            f,
        );
    }

    /// The device's own figures and the latency asked for.
    pub fn stats(&self) -> PlaybackStats {
        PlaybackStats {
            device: self.card.name().to_owned(),
            device_rate: self.card.rate(),
            device_channels: self.card.channels(),
            device_block: self.card.block(),
            frames_out: self.card.frames(),
            errors: self.card.errors(),
            target_ms: self.latency_ms,
        }
    }

    /// The device's channel count.
    pub fn device_channels(&self) -> u16 {
        self.card.channels()
    }
}

/// Whether a device's buffer of `buffer` frames ran empty: nothing was `queued` in it when it
/// was filled again, `since` after it was last filled, and by then all it held was played. (One
/// found empty sooner had its last frames just taken, and nothing is lost yet.)
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn ran_empty(queued: usize, since: std::time::Duration, buffer: u32, rate: u32) -> bool {
    queued == 0 && since.as_secs_f64() * f64::from(rate) >= f64::from(buffer)
}

/// How long after it is written a block is heard, in nanoseconds, where the system's own
/// mixing takes a `period` at a time out of the device's buffer: after what is `queued` there,
/// and the period taken last, which is being played.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn heard_in_ns(queued: usize, period: u32, rate: u32) -> i64 {
    (queued as i64 + i64::from(period)) * 1_000_000_000 / i64::from(rate.max(1))
}

/// The callbacks' timing since the last device error: the longest wait between two and
/// the longest one took, for the error's line. A buffer that ran empty after a long wait
/// had its thread kept from running; after a long callback, the mixing held it; after
/// neither, the device ran out by itself.
#[derive(Default)]
pub(crate) struct Timing {
    /// The longest time from one callback's start to the next's, µs.
    gap_us: AtomicU64,
    /// The longest a callback took, µs.
    took_us: AtomicU64,
}

impl Timing {
    /// A callback that began at `began` and ends now, the one before it at `before`.
    fn note(&self, before: Option<Instant>, began: Instant) {
        if let Some(b) = before {
            let gap = began.duration_since(b).as_micros() as u64;
            self.gap_us.fetch_max(gap, Ordering::Relaxed);
        }
        self.took_us
            .fetch_max(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    /// The longest wait and the longest callback (µs) since the last error (or the start);
    /// counted anew from here.
    pub(crate) fn take(&self) -> (u64, u64) {
        (
            self.gap_us.swap(0, Ordering::Relaxed),
            self.took_us.swap(0, Ordering::Relaxed),
        )
    }

    /// For an error's line: what [`take`](Self::take) gave, beside the device buffer's
    /// length.
    pub(crate) fn words((gap, took): (u64, u64), frames: Option<u32>, rate: u32) -> String {
        let (gap, took) = (gap as f64 / 1000.0, took as f64 / 1000.0);
        let buffer = frames.map_or(String::new(), |n| {
            format!(
                ", the device buffer {:.1} ms",
                n as f64 * 1000.0 / rate.max(1) as f64
            )
        });
        format!(
            " [since the last: longest wait between callbacks {gap:.1} ms, longest callback {took:.1} ms{buffer}]"
        )
    }
}

/// A device stream's callbacks, on the device's own thread: their [`Timing`] kept, and
/// the thread asked to be real-time at its first (`IDN_CARD_REALTIME`): late by a few
/// ms, a card's buffer runs empty (playing) or over (capturing). A driver stopped and run
/// again may call from another thread: that one is asked too, and the pause isn't counted
/// as a wait. A device with no clock, which calls without a break, is not kept real-time.
pub(crate) struct Called {
    timing: Arc<Timing>,
    last: Option<Instant>,
    /// The thread of the last callback ([`this_thread`]).
    thread: u64,
    speed: Speed,
}

/// A number for the calling thread, its own, not 0; and whether this is the first ask on it.
/// (No allocation, on a thread a driver made too.)
fn this_thread() -> (u64, bool) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local!(static ME: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
    ME.with(|me| match me.get() {
        0 => {
            me.set(NEXT.fetch_add(1, Ordering::Relaxed));
            (me.get(), true)
        }
        n => (n, false),
    })
}

/// Whether a device asks for sound far faster than its rate, a second at a time.
struct Speed {
    rate: u32,
    /// The second being counted: its start and the frames since. The first isn't judged
    /// (a device fills its buffer in one go).
    second: Option<Instant>,
    frames: u64,
    first: bool,
}

impl Speed {
    fn new(rate: u32) -> Speed {
        Speed {
            rate,
            second: None,
            frames: 0,
            first: true,
        }
    }

    /// A callback for `frames` at `now`: true at the end of a second with over four times
    /// the device's rate in it.
    fn too_fast(&mut self, now: Instant, frames: usize) -> bool {
        let from = *self.second.get_or_insert(now);
        self.frames += frames as u64;
        let took = now.duration_since(from).as_secs_f64();
        if took < 1.0 {
            return false;
        }
        let fast = self.frames as f64 > 4.0 * f64::from(self.rate.max(1)) * took;
        let judged = !std::mem::replace(&mut self.first, false);
        (self.second, self.frames) = (Some(now), 0);
        judged && fast
    }
}

impl Called {
    /// Of a device at `rate`.
    pub(crate) fn new(timing: &Arc<Timing>, rate: u32) -> Self {
        Called {
            timing: timing.clone(),
            last: None,
            thread: 0,
            speed: Speed::new(rate),
        }
    }

    /// At the start of a callback for `frames`; gives what [`end`](Self::end) takes.
    pub(crate) fn begin(&mut self, frames: usize) -> Instant {
        let (thread, new) = this_thread();
        if thread != self.thread {
            self.thread = thread;
            self.last = None;
            if new && idn_common::switches::on("IDN_CARD_REALTIME") {
                idn_common::rt::sound_thread(idn_common::rt::Ask::Card);
            } else if new {
                idn_common::rt::flush_denormals();
            }
        }
        let now = Instant::now();
        // (No clock: at real-time priority its thread took a CPU for itself. Said each
        // second: RealtimeKit may answer the ask late.)
        if self.speed.too_fast(now, frames) {
            idn_common::rt::normal_this_thread();
        }
        now
    }

    /// At a callback's end.
    pub(crate) fn end(&mut self, began: Instant) {
        self.timing.note(self.last.replace(began), began);
    }
}

/// The output stream, its callback pulling from `card` and `timed` in the device's sample
/// format.
fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    card: &Arc<CardSide>,
    timed: &Arc<crate::timed::Shared>,
    timing: &Arc<Timing>,
    on_err: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error> {
    let card = card.clone();
    let mut timed = crate::timed::TimedOut::new(timed.clone());
    let mut called = Called::new(timing, config.sample_rate);
    let channels = usize::from(config.channels.max(1));
    // The callback's own mixing buffer, its room made here, so the callback takes no memory.
    let mut mix: Vec<f32> = Vec::with_capacity(crate::timed::ROOM_FRAMES * channels);
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            // How long after this callback its block is heard: what is played by its
            // numbers counts it in.
            let began = called.begin(data.len() / channels);
            let ts = info.timestamp();
            let latency = ts.playback.duration_since(ts.callback);
            card.set_output_delay(latency);
            mix.resize(data.len(), 0.0);
            card.fill(&mut mix);
            let latency_ns = latency.as_nanos().min(1_000_000_000) as i64;
            timed.add(&mut mix, channels, latency_ns);
            for (d, s) in data.iter_mut().zip(&mix) {
                *d = T::from_sample(*s);
            }
            called.end(began);
        },
        on_err,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A buffer found empty has lost sound only once the time it held is over; when a block
    /// is heard follows from what is still in it.
    #[test]
    fn an_empty_buffer_is_a_fault_when_its_time_is_over() {
        let ms = Duration::from_millis;
        // 480 frames: 10 ms.
        assert!(!ran_empty(0, ms(9), 480, 48_000));
        assert!(ran_empty(0, ms(11), 480, 48_000));
        assert!(!ran_empty(1, ms(30), 480, 48_000), "still playing");
        assert_eq!(heard_in_ns(0, 480, 48_000), 10_000_000);
        // Called a period (10 ms) late, a period less is in it: heard at the same moment.
        let (on_time, late) = (heard_in_ns(480, 480, 48_000), heard_in_ns(0, 480, 48_000));
        assert_eq!(on_time, late + 10_000_000);
    }

    /// Another thread calling (a driver run again) starts the waits' count afresh; the same
    /// one goes on.
    #[test]
    fn a_new_driver_thread_counts_no_wait() {
        let timing = Arc::new(Timing::default());
        let mut called = Called::new(&timing, 48_000);
        let t = called.begin(480);
        called.end(t);
        std::thread::sleep(Duration::from_millis(30));
        let mut called = std::thread::spawn(move || {
            let t = called.begin(480);
            called.end(t);
            called
        })
        .join()
        .unwrap();
        assert_eq!(timing.take().0, 0, "the pause isn't a wait");
        std::thread::sleep(Duration::from_millis(5));
        called.thread = this_thread().0;
        let t = called.begin(480);
        called.end(t);
        assert!(timing.take().0 >= 5_000);
        assert_eq!(this_thread(), (this_thread().0, false));
    }

    /// A card's thread has very small floats as zero from its first callback on.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn a_cards_thread_flushes_very_small_floats() {
        use std::hint::black_box;
        let half = || black_box(black_box(f32::MIN_POSITIVE) * black_box(0.5));
        std::thread::spawn(move || {
            assert!(half() != 0.0, "before");
            let mut called = Called::new(&Arc::default(), 48_000);
            let t = called.begin(480);
            assert_eq!(half(), 0.0);
            called.end(t);
        })
        .join()
        .unwrap();
    }

    /// A device with no clock is found out; a full buffer asked for at the start isn't one,
    /// nor is a device at its rate.
    #[test]
    fn a_device_without_a_clock_is_too_fast() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut s = Speed::new(48_000);
        // Four seconds' sound at once, then its rate.
        assert!(!s.too_fast(t, 4 * 48_000));
        for k in 1..400 {
            assert!(!s.too_fast(t + ms(10 * k), 480), "{k}");
        }
        let mut s = Speed::new(48_000);
        let found = (0..2_500).filter(|&k| s.too_fast(t + ms(k), 480)).count();
        assert_eq!(found, 1, "the second whole second");
    }
}
