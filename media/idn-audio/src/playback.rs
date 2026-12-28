//! A source's sound on a sound card's output. The buffering, drift correction and
//! mixing of several sources are the library's ([`idn_open_protocol::audio`]); this opens
//! the device and feeds its callback from a mixer.

use cpal::traits::{DeviceTrait, StreamTrait};
use idn_open_protocol::audio::{LaneConfig, Mixer};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub use idn_open_protocol::audio::Lane;
/// Counters and the drift correction, from [`Playback::stats`] and [`Lane::stats`].
pub use idn_open_protocol::audio::LaneStats as PlaybackStats;

/// How to play.
#[derive(Debug, Clone)]
pub struct PlaybackConfig {
    /// The device's name or identifier ([`crate::devices`]), or the default playback
    /// device.
    pub device: Option<String>,
    /// Sound held before the device, in milliseconds: the network's timing jitter must
    /// fit in it. Default 60 (10 in the low-latency mode). The device is asked for a
    /// buffer of about a quarter of it.
    pub latency_ms: u32,
    /// The largest drift correction, in parts per million (0 switches it off).
    pub max_correction_ppm: f64,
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
            max_correction_ppm: 1000.0,
            device_buffer: None,
            sample_rate: None,
            channels: None,
        }
    }
}

impl PlaybackConfig {
    fn lane(&self) -> LaneConfig {
        LaneConfig {
            latency_ms: self.latency_ms,
            max_correction_ppm: self.max_correction_ppm,
            ..Default::default()
        }
    }
}

/// What plays the mixer: a cpal stream, or Windows' low-latency shared mode.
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
    mixer: Arc<Mixer>,
    lane_cfg: LaneConfig,
    /// The lane [`Playback::push`] plays on.
    main: Lane,
    /// Its errors' words and its progress, for [`Playback::status`].
    health: crate::health::SharedHealth,
}

/// Makes [`Lane`]s on a playback's device, from [`Playback::lanes`]. Lanes play while the
/// playback runs.
#[derive(Clone)]
pub struct LaneMaker {
    mixer: Arc<Mixer>,
    cfg: LaneConfig,
}

impl LaneMaker {
    /// A new lane (see [`Playback::lane`]).
    pub fn lane(&self) -> Lane {
        self.mixer.lane(&self.cfg)
    }

    /// A new lane that adapts to its path (roadmap R.30), starting at `start_ms` (the
    /// path's, [`idn_common::net::Path::start_ms`]), in line with the device's other
    /// adapting lanes.
    pub fn lane_adaptive(&self, start_ms: u32) -> Lane {
        self.mixer.lane(&LaneConfig {
            latency_ms: start_ms,
            adaptive: true,
            ..self.cfg.clone()
        })
    }

    /// A new lane holding `latency_ms` whatever the playback's (not adapted): for sound
    /// made on this machine in blocks the playback's latency may be too small for (the
    /// identify beeps, `crate::identify`).
    pub fn lane_at(&self, latency_ms: u32) -> Lane {
        self.mixer.lane(&LaneConfig {
            latency_ms,
            adaptive: false,
            ..self.cfg.clone()
        })
    }

    /// The device's channel count.
    pub fn device_channels(&self) -> u16 {
        self.mixer.channels()
    }

    /// The mixer its lanes play on (for a receiver's sync with the site, §A.14).
    pub fn mixer(&self) -> Arc<Mixer> {
        self.mixer.clone()
    }

    /// The device's clock (frames played, when, its nominal rate): see
    /// [`idn_open_protocol::audio::Mixer::clock`].
    pub fn clock(&self) -> Option<(u64, i64, u32)> {
        self.mixer.clock()
    }
}

impl Playback {
    /// Opens the device and starts; sound starts once [`push`](Self::push) has filled the
    /// buffer to its target.
    pub fn start(cfg: &PlaybackConfig) -> io::Result<Playback> {
        crate::said::ready();
        let device = crate::find_device(cfg.device.as_deref(), false)?;
        let default = device.default_output_config().map_err(crate::cpal_err)?;
        let (dev_rate, dev_ch) =
            crate::pick_format(&device, false, &default, cfg.sample_rate, cfg.channels);
        let mixer = Mixer::new(dev_rate, dev_ch, &crate::name_of(&device));
        let health = crate::health::SharedHealth::default();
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
                    mixer.clone(),
                    want,
                    {
                        let (mixer, health) = (mixer.clone(), health.clone());
                        move |why| {
                            mixer.note_error();
                            health.error(why);
                        }
                    },
                )
            });
            match low {
                Ok(l) => {
                    let lane_cfg = cfg.lane();
                    let main = mixer.lane(&lane_cfg);
                    return Ok(Playback {
                        _stream: Out::Low { _l: l },
                        mixer,
                        lane_cfg,
                        main,
                        health,
                    });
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
            let (err_mixer, err_health) = (mixer.clone(), health.clone());
            let faults = crate::said::Faults::new(
                "audio playback",
                (frames, dev_rate),
                hint,
                timing.clone(),
                move |e| err_health.error_of(e),
            );
            let on_err = move |e: cpal::Error| {
                err_mixer.note_error();
                faults.tell(e);
            };
            let r = match fmt {
                cpal::SampleFormat::I16 => build::<i16>(&device, config, &mixer, &timing, on_err),
                cpal::SampleFormat::I32 => build::<i32>(&device, config, &mixer, &timing, on_err),
                cpal::SampleFormat::U16 => build::<u16>(&device, config, &mixer, &timing, on_err),
                _ => build::<f32>(&device, config, &mixer, &timing, on_err),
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
        let lane_cfg = cfg.lane();
        let main = mixer.lane(&lane_cfg);
        Ok(Playback {
            _stream: Out::Cpal { _s: stream },
            mixer,
            lane_cfg,
            main,
            health,
        })
    }

    /// Queues a block of planar f32 sound (an `AudioIn`'s `channels` at its
    /// `header.sample_rate`). Channels map one to one onto the device's; a mono source
    /// plays on the first two. Never blocks for long.
    pub fn push(&self, sample_rate: u32, channels: &[Vec<f32>]) {
        self.main.push_all(sample_rate, channels);
    }

    /// [`push`](Self::push) with the block's site time (`idn_open_protocol::audio::
    /// site_time`): played by time while this machine's site clock is usable and the
    /// source is on the same grandmaster (spec/extensions/idn-clock.md §C.4).
    pub fn push_timed(&self, sample_rate: u32, channels: &[Vec<f32>], site_ns: Option<i128>) {
        self.main.push_timed(sample_rate, channels, None, site_ns);
    }

    /// How long after the device asks for a block it is heard (its buffer and output
    /// latency, from its callback timestamps; zero until the first). A lane's
    /// [`latency`](idn_open_protocol::audio::mixer::Lane::latency) and
    /// [`heard_at`](idn_open_protocol::audio::mixer::Lane::heard_at) count it in: when a
    /// sample pushed now is heard.
    pub fn output_delay(&self) -> std::time::Duration {
        self.mixer.output_delay()
    }

    /// The device's health: running, failing (recent errors) or lost (it stopped taking
    /// sound), with why.
    pub fn status(&self) -> crate::DeviceStatus {
        self.health.status(
            self.mixer.clock().map_or(0, |c| c.0),
            self.mixer.errors(),
            None,
        )
    }

    /// Calls `f` from a thread of its own with the status at once and at each change of
    /// state (polled every 250 ms), until this playback is dropped: to reopen a device
    /// that was lost, and show why.
    pub fn on_status(&self, f: impl Fn(&crate::DeviceStatus) + Send + 'static) {
        let (health, mixer) = (Arc::downgrade(&self.health), self.mixer.clone());
        crate::health::watch(
            move || {
                let h = health.upgrade()?;
                Some(h.status(mixer.clock().map_or(0, |c| c.0), mixer.errors(), None))
            },
            f,
        );
    }

    /// Counters and the drift correction (of what [`push`](Self::push) plays).
    pub fn stats(&self) -> PlaybackStats {
        self.main.stats()
    }

    /// A new lane for another source on this device (audio routing): its own buffer and
    /// servo at this playback's latency.
    pub fn lane(&self) -> Lane {
        self.lanes().lane()
    }

    /// Makes lanes on this device from any thread (the playback itself stays where it
    /// was started: some audio systems tie the device stream to its thread).
    pub fn lanes(&self) -> LaneMaker {
        LaneMaker {
            mixer: self.mixer.clone(),
            cfg: self.lane_cfg.clone(),
        }
    }

    /// The device's channel count.
    pub fn device_channels(&self) -> u16 {
        self.mixer.channels()
    }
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
            if new {
                idn_common::rt::flush_denormals();
            }
            if new && idn_common::switches::on("IDN_CARD_REALTIME") {
                idn_common::rt::audio_this_thread_from_callback();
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

/// The output stream, its callback pulling from the mixer in the device's sample format.
fn build<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mixer: &Arc<Mixer>,
    timing: &Arc<Timing>,
    on_err: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error> {
    let mixer = mixer.clone();
    let mut called = Called::new(timing, config.sample_rate);
    let channels = usize::from(config.channels.max(1));
    // The callback's own mixing buffer, so it doesn't allocate after the first block.
    let mut mix: Vec<f32> = Vec::new();
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            // How long after this callback its block is heard: lanes playing by time
            // count it in (spec/extensions/idn-clock.md §C.4).
            let began = called.begin(data.len() / channels);
            let ts = info.timestamp();
            mixer.set_output_delay(ts.playback.duration_since(ts.callback));
            mix.resize(data.len(), 0.0);
            mixer.fill(&mut mix);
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
