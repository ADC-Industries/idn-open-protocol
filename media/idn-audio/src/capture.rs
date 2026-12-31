//! A sound card's input, as planar f32 blocks for an IDN output.

mod pacer;
mod work;

pub(crate) use pacer::Verdict;
pub(crate) use work::Work;

use cpal::traits::{DeviceTrait, StreamTrait};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::AudioBlock;
use idn_open_protocol::audio::resample::Rate;
use idn_open_protocol::audio::servo::Servo;
use pacer::too_fast_text;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where captured blocks go: the block, its timecode and the time since the last one.
type BlockSink = Box<dyn FnMut(&mut AudioBlock, i64, Duration) + Send>;

/// Where blocks numbered on the sample timeline go: the block, its account, and how long
/// ago its first sample was taken.
pub(crate) type TimedSink =
    Box<dyn FnMut(&mut AudioBlock, idn_sound::time::Account, Duration) + Send>;

thread_local! {
    /// The capture being started on this thread is to lead ([`Capture::start_leading`]).
    static LEADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A word for the leading card's clock: no other clock's, and another at every start
/// (the card's count begins again).
fn name_of_lead(cfg: &CaptureConfig) -> u64 {
    let at = idn_open_protocol::ptp::mono_ns().to_le_bytes();
    let device = cfg.device.as_deref().unwrap_or("").as_bytes();
    // (FNV-1a: a name, not a secret.)
    at.iter()
        .chain(device)
        .fold(0xCBF2_9CE4_8422_2325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01B3)
        })
}

/// How to capture.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// The device's name ([`crate::devices`]), or the default capture device.
    pub device: Option<String>,
    /// Channels to send (the device's first ones; more than it has are silent). Default:
    /// the device's.
    pub channels: Option<u16>,
    /// The rate to send at; the device's rate is converted when it differs. Default 48000.
    pub sample_rate: u32,
    /// Block length to send, in milliseconds: the device's period nearest it (a power
    /// of two: 10 → 512 samples at 48 kHz, 2 → 128), each sent as it comes; the length
    /// itself (10 → 480) only with `device_buffer` set too. 0 (the
    /// default): the device's period, each as it comes: packets as small as the
    /// card's own (a receiver's buffer can't be smaller than one packet: 10 ms blocks were
    /// 31 ms from card to card on one machine, 128-frame ones 9).
    pub block_ms: u32,
    /// The largest drift correction, in parts per million (0 switches it off). Sound
    /// cards are usually within ±100.
    pub max_correction_ppm: f64,
    /// Capture what a playback device plays (`device` names a playback device; `None`:
    /// the system's): this computer's own sound, with no virtual sound card (Windows:
    /// WASAPI loopback; Linux: the default output's monitor, recorded by the sound
    /// server's `parec` in a child process, `device` must be `None`).
    pub loopback: bool,
    /// Capture one program's sound only: its executable's name (`spotify.exe`, `Spotify`)
    /// or its process id, with its child processes (Windows 10 2004 and later: process
    /// loopback). `device` is ignored; the sound comes at 48 kHz stereo.
    pub app: Option<String>,
    /// The device's period in frames (32, 64, 128, 256, 512, 1024 …), as audio programs
    /// offer it. Default: 128 with `block_ms` 0; else the power of two nearest the block
    /// (960 → 1024, 480 → 512), which lines up with sound servers' cycles (PipeWire's is
    /// 1024), and the blocks sent are those periods. Set with `block_ms`: the blocks
    /// sent are `block_ms` whatever the period.
    pub device_buffer: Option<u32>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        CaptureConfig {
            device: None,
            channels: None,
            sample_rate: 48000,
            // The device's period (10 ms before, 20 before R.30 step 3):
            // a block's length is latency at every receiver, two or three times over.
            block_ms: 0,
            max_correction_ppm: 1000.0,
            loopback: false,
            app: None,
            device_buffer: None,
        }
    }
}

/// Counters and the drift correction, from [`Capture::stats`].
#[derive(Debug, Clone, Default)]
pub struct CaptureStats {
    /// The device in use.
    pub device: String,
    /// The device's rate and channels.
    pub device_rate: u32,
    pub device_channels: u16,
    /// What is sent: rate and channels.
    pub sample_rate: u32,
    pub channels: u16,
    /// Frames read from the device.
    pub frames_in: u64,
    /// Blocks handed to the sink.
    pub blocks_out: u64,
    /// The resampling correction in use, in ppm: how much faster than its label the
    /// device's clock runs, as measured against this machine's.
    pub correction_ppm: f64,
    /// How far the sent samples lead the clock, in ms (smoothed; near zero when settled).
    pub lead_ms: f64,
    /// Device errors reported by the audio system.
    pub errors: u64,
    /// Times the lead jumped by more than [`RESYNC_MS`] (input lost or held back, not
    /// drift) and the servo started again from there.
    pub resyncs: u64,
    /// The capture has ended for good (one program's sound: the program exited).
    pub ended: Option<String>,
    /// A standing problem, for people (`None` while there is none): the device delivers
    /// clearly faster than its rate ([`TOO_FAST`]; no clock, as ALSA's `null`), and what
    /// is sent is paced to its rate here.
    pub problem: Option<String>,
}

/// A capture delivering more than this much faster than its rate over two
/// [`FAST_WINDOW_S`] in a row has no clock (ALSA's `null` hands out sound as fast as it is
/// read) or a broken one, not drift: real cards are within a few hundred ppm. It is said (the
/// log, [`CaptureStats::problem`], [`Capture::status`]) and what is sent is paced to the
/// rate (a sender on `null` sent many times real time at 99% CPU, its
/// receivers dropping seconds of sound a second, nothing said). Sound that an ASIO driver
/// or Windows' low-latency mode delivers is judged and said, not paced: a wait there would
/// hold up the driver itself.
pub const TOO_FAST: f64 = 0.02;
/// The device's rate is judged over windows this long, in seconds, back to back ...
pub const FAST_WINDOW_S: f64 = 3.0;
/// ... the first starting this long after the first sound (seconds): a burst of sound
/// buffered at the start is not judged.
pub const FAST_SETTLE_S: f64 = 1.0;
/// Sound further ahead of real time than this (seconds) waits, judged or not: a device
/// with no clock sends at most this much extra before it is found out. A device with a
/// clock is never this far ahead, so its own (real-time) callback never waits.
pub const MAX_AHEAD_S: f64 = 1.0;

/// A lead change this large is lost or delayed input (an overrun, a stalled device), not
/// clock drift, which moves it by well under a millisecond a second: steering it away at
/// the correction's limit would only run the lead off further.
pub const RESYNC_MS: f64 = 30.0;

pub(crate) struct State {
    /// What is set once (the device, its format) and `ended`; the counters and the
    /// correction are in `live`.
    pub(crate) stats: Mutex<CaptureStats>,
    /// What the audio thread updates each period: atomics, so the device's real-time
    /// callback takes no lock for them (a status read held the lock against it).
    pub(crate) live: Live,
    /// Its errors' words and its progress, for [`Capture::status`].
    pub(crate) health: crate::health::Health,
}

/// [`CaptureStats`]' counters and correction, written by the audio thread without a lock.
#[derive(Default)]
pub(crate) struct Live {
    pub(crate) frames_in: AtomicU64,
    pub(crate) blocks_out: AtomicU64,
    pub(crate) errors: AtomicU64,
    pub(crate) resyncs: AtomicU64,
    /// `f64` bits (0 is 0.0).
    correction_ppm: AtomicU64,
    lead_ms: AtomicU64,
}

impl State {
    /// The stats, `live`'s values filled in.
    pub(crate) fn stats(&self) -> CaptureStats {
        let mut s = self.stats.lock_ok().clone();
        let l = &self.live;
        s.frames_in = l.frames_in.load(Ordering::Relaxed);
        s.blocks_out = l.blocks_out.load(Ordering::Relaxed);
        s.errors = l.errors.load(Ordering::Relaxed);
        s.resyncs = l.resyncs.load(Ordering::Relaxed);
        s.correction_ppm = f64::from_bits(l.correction_ppm.load(Ordering::Relaxed));
        s.lead_ms = f64::from_bits(l.lead_ms.load(Ordering::Relaxed));
        s
    }

    pub(crate) fn error(&self) {
        self.live.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// The device found too fast (`held`: its blocks held to its rate from here), or back
    /// within its rate: kept as the capture's problem (its stats, its status) while it
    /// lasts; the log's line.
    pub(crate) fn rate_judged(&self, v: Verdict, held: bool) -> String {
        let (text, line) = {
            let mut s = self.stats.lock_ok();
            let (text, line) = match v {
                Verdict::Fast(ratio) => {
                    let t = too_fast_text(&s.device, ratio, s.device_rate, held);
                    (Some(t.clone()), t)
                }
                Verdict::Back => (
                    None,
                    format!("the device '{}' delivers sound at its rate again", s.device),
                ),
            };
            s.problem = text.clone();
            (text, line)
        };
        self.health.set_problem(text);
        line
    }
}

/// What delivers the samples: a sound card's stream, or a thread of ours (one program's
/// sound), stopped when dropped.
enum Feed {
    Stream {
        _s: cpal::Stream,
    },
    /// Windows' low-latency shared mode (R.30 step 6).
    #[cfg(windows)]
    Low {
        _l: crate::wasapi_low::LowLatency,
    },
    /// What the Linux desktop plays, from a child process (stopped when dropped).
    #[cfg(target_os = "linux")]
    Desktop {
        _d: crate::virtual_dev::DesktopSound,
    },
    // (Made for one program's sound, which is Windows' only.)
    #[cfg_attr(not(windows), allow(dead_code))]
    Thread(
        Arc<std::sync::atomic::AtomicBool>,
        Option<std::thread::JoinHandle<()>>,
    ),
}

impl Drop for Feed {
    fn drop(&mut self) {
        if let Feed::Thread(stop, t) = self {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(t) = t.take() {
                let _ = t.join();
            }
        }
    }
}

/// A running capture; drop it to stop.
pub struct Capture {
    _feed: Feed,
    state: Arc<State>,
}

impl Capture {
    /// Opens the device and starts: `sink` gets each block with its timecode (100 ns
    /// since the Unix epoch, counted in samples from the start so it doesn't jitter,
    /// whatever size the device delivers in; moved by the time lost when input is lost,
    /// [`RESYNC_MS`]; pass it to `Output::send_audio` as `AudioOptions::timecode`), and
    /// how long ago its first sample was taken, counted in samples too (for
    /// `AudioOptions::timestamp`, as `timestamp_ago`: a stamp of the moment the block
    /// is sent moves with every change in when the device delivers, and a receiver
    /// playing by time then moves its sound for nothing). It
    /// runs on the audio thread and must not block — `Output::send_audio` doesn't.
    ///
    /// The block is the capture's own, refilled in place for the next one: a sink that
    /// only reads it allocates nothing. To keep it (to send it), take it with
    /// `std::mem::take(block)`; its channels are made anew for the next block.
    pub fn start(
        cfg: &CaptureConfig,
        sink: impl FnMut(&mut AudioBlock, i64, Duration) + Send + 'static,
    ) -> io::Result<Capture> {
        Capture::start_with(cfg, Box::new(sink), None)
    }

    /// As [`start`](Self::start) for a sound card, on the sound engine's taking end:
    /// each block comes with its account (its place on the site's sample timeline, the
    /// card's rate and drift already evened out) for `AudioOptions::account`, and how
    /// long ago its first sample was taken. Not for one program's sound or a loopback.
    pub fn start_timed(
        cfg: &CaptureConfig,
        sink: impl FnMut(&mut AudioBlock, idn_sound::time::Account, Duration) + Send + 'static,
    ) -> io::Result<Capture> {
        if cfg.app.is_some() || cfg.loopback {
            return Err(io::Error::other(
                "the sound engine's taking end: sound cards only",
            ));
        }
        Capture::start_with(cfg, Box::new(|_, _, _| {}), Some(Box::new(sink)))
    }

    /// As [`start_timed`](Self::start_timed) for the card that leads this program's
    /// timeline while there is no site clock (a desk's input card): its own count of
    /// frames numbers its sound then, with no converter, and everything else in the
    /// program is timed by it. With a site clock, and for a card that does not run at
    /// the rate asked, as `start_timed`.
    pub fn start_leading(
        cfg: &CaptureConfig,
        sink: impl FnMut(&mut AudioBlock, idn_sound::time::Account, Duration) + Send + 'static,
    ) -> io::Result<Capture> {
        LEADS.with(|l| l.set(true));
        let made = Capture::start_timed(cfg, sink);
        LEADS.with(|l| l.set(false));
        made
    }

    fn start_with(
        cfg: &CaptureConfig,
        sink: BlockSink,
        timed: Option<TimedSink>,
    ) -> io::Result<Capture> {
        crate::said::ready();
        if let Some(app) = &cfg.app {
            return Capture::start_app(cfg, app, sink);
        }
        // Linux: what the desktop plays, the default output's monitor, recorded by the
        // sound server's own tool in a child process (no device named: the computer's own
        // sound). Nothing in this process's environment changes.
        #[cfg(target_os = "linux")]
        if cfg.loopback {
            if cfg.device.is_some() {
                return Err(io::Error::other(
                    "on Linux, loopback captures the desktop's default output; for another device capture its monitor (idn audio devices lists it)",
                ));
            }
            return Capture::start_desktop(cfg, sink);
        }
        if cfg.loopback && !cfg!(windows) {
            return Err(io::Error::other("loopback capture: Windows and Linux only"));
        }
        // Windows' loopback: a playback device, opened for capture in its own format.
        let loopback = cfg.loopback;
        let device = crate::find_device(cfg.device.as_deref(), !loopback)?;
        let default = if loopback {
            device.default_output_config()
        } else {
            device.default_input_config()
        }
        .map_err(crate::cpal_err)?;
        let send_ch = cfg
            .channels
            .unwrap_or(default.channels().max(1))
            .clamp(1, 256);
        let out_rate = if cfg.sample_rate == 0 {
            48000
        } else {
            cfg.sample_rate
        };
        // The device opens with the channels asked for and at the rate sent when it
        // offers them (a multichannel interface, Dante Virtual Soundcard; a card at the
        // desk's rate, its sound then passed through); otherwise at its default, and the
        // stream pads with silence or takes the first channels, its rate converted.
        let (dev_rate, dev_ch) = if loopback {
            (default.sample_rate(), default.channels().max(1))
        } else {
            crate::pick_format(&device, true, &default, Some(out_rate), Some(send_ch))
        };
        let (period, chunk) = period_and_chunk(cfg, dev_rate);
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats {
                device: crate::name_of(&device),
                device_rate: dev_rate,
                device_channels: dev_ch,
                sample_rate: out_rate,
                channels: send_ch,
                ..Default::default()
            }),
        });
        let rate = chain(cfg, dev_rate, out_rate, send_ch as usize, chunk)?;
        let mut work = Work::new(
            rate,
            Servo::new(cfg.max_correction_ppm),
            dev_ch as usize,
            send_ch as usize,
            out_rate,
            sink,
            state.clone(),
        );
        if let Some(timed) = timed {
            work.timed(dev_rate, timed)?;
            if LEADS.with(|l| l.get()) {
                work.leads(dev_rate, name_of_lead(cfg));
            }
        }
        if crate::by_asio() {
            work.never_waits();
        }
        let buffer = crate::fixed_buffer(default.buffer_size(), period);
        let work = Arc::new(Mutex::new(work));
        // Windows: a card's input under the shared engine's 10 ms in its low-latency mode
        // (R.30 step 6), in the mix format cpal would open.
        #[cfg(windows)]
        if !loopback && crate::wasapi_low::wanted(period, dev_rate) {
            let name = cfg.device.as_deref().map(|_| crate::name_of(&device));
            let low = crate::wasapi_low::capture_format(name.as_deref()).and_then(|(r, c)| {
                if (r, c) != (dev_rate, dev_ch) {
                    return Err(io::Error::other(format!(
                        "mix format {r} Hz {c} ch, cpal {dev_rate} Hz {dev_ch} ch"
                    )));
                }
                let (w, st) = (work.clone(), state.clone());
                crate::wasapi_low::start_capture(
                    name.as_deref(),
                    period,
                    move |d: &[f32]| w.lock_ok().feed(d),
                    move |why| {
                        st.error();
                        st.health.error(why);
                    },
                )
            });
            match low {
                Ok(l) => {
                    // (Nothing waits before its first second is over.)
                    work.lock_ok().never_waits();
                    return Ok(Capture {
                        _feed: Feed::Low { _l: l },
                        state,
                    });
                }
                Err(e) => idn_open_protocol::log::log(&format!(
                    "audio capture: {e}; using the shared engine"
                )),
            }
        }
        let fmt = default.sample_format();
        let mut stream = None;
        for size in [buffer, None] {
            let Some(size) = size
                .map(cpal::BufferSize::Fixed)
                .or_else(|| size.is_none().then_some(cpal::BufferSize::Default))
            else {
                continue;
            };
            let config = cpal::StreamConfig {
                channels: dev_ch,
                sample_rate: dev_rate,
                buffer_size: size,
            };
            let timing = Arc::new(crate::playback::Timing::default());
            let frames = match size {
                cpal::BufferSize::Fixed(n) => Some(n),
                cpal::BufferSize::Default => None,
            };
            // Counted here, on the stream's own thread; its words into the health and the
            // log on another ([`crate::said`]).
            let (err_state, noted) = (state.clone(), state.clone());
            let faults = crate::said::Faults::new(
                "audio capture",
                (frames, dev_rate),
                String::new(),
                timing.clone(),
                move |e| noted.health.error_of(e),
            );
            let on_err = move |e: cpal::Error| {
                err_state.error();
                faults.tell(e);
            };
            let w = work.clone();
            let mut called = crate::playback::Called::new(&timing, dev_rate);
            let ch = usize::from(dev_ch.max(1));
            let r = match fmt {
                cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
                    config,
                    move |d, info| {
                        let began = called.begin(d.len() / ch);
                        w.lock_ok().feed_from(d, info);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
                cpal::SampleFormat::I32 => device.build_input_stream::<i32, _, _>(
                    config,
                    move |d, info| {
                        let began = called.begin(d.len() / ch);
                        w.lock_ok().feed_from(d, info);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
                cpal::SampleFormat::U16 => device.build_input_stream::<u16, _, _>(
                    config,
                    move |d, info| {
                        let began = called.begin(d.len() / ch);
                        w.lock_ok().feed_from(d, info);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
                _ => device.build_input_stream::<f32, _, _>(
                    config,
                    move |d, info| {
                        let began = called.begin(d.len() / ch);
                        w.lock_ok().feed_from(d, info);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
            };
            match r {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) if matches!(size, cpal::BufferSize::Fixed(_)) => {
                    idn_open_protocol::log::log(&format!(
                        "audio capture: device buffer of {period} frames refused ({e}); using the default"
                    ));
                }
                Err(e) => return Err(crate::cpal_err(e)),
            }
        }
        let stream = stream.expect("built or returned");
        // (An attempt given up on that ended later isn't this stream's end.)
        state.health.clear_ended();
        stream.play().map_err(crate::cpal_err)?;
        Ok(Capture {
            _feed: Feed::Stream { _s: stream },
            state,
        })
    }

    /// One program's sound (Windows process loopback): 48 kHz stereo float from Windows,
    /// through the same rate conversion, drift correction and timecodes as a card's.
    fn start_app(cfg: &CaptureConfig, app: &str, sink: BlockSink) -> io::Result<Capture> {
        #[cfg(not(windows))]
        {
            let _ = (cfg, app, sink);
            Err(io::Error::other(
                "one program's sound is Windows' (process loopback)",
            ))
        }
        #[cfg(windows)]
        {
            let pid = crate::app::find_process(app)?;
            let (dev_rate, dev_ch) = (48_000u32, 2usize);
            let send_ch = cfg.channels.unwrap_or(2).clamp(1, 256) as usize;
            let out_rate = if cfg.sample_rate == 0 {
                48000
            } else {
                cfg.sample_rate
            };
            // (Process loopback hands over 10 ms at a time: its blocks with `block_ms` 0.)
            let ms = if cfg.block_ms == 0 {
                10
            } else {
                cfg.block_ms.clamp(1, 1000)
            };
            let chunk = (dev_rate as usize * ms as usize / 1000).max(32);
            let state = Arc::new(State {
                health: Default::default(),
                live: Default::default(),
                stats: Mutex::new(CaptureStats {
                    device: format!("{app} (process {pid})"),
                    device_rate: dev_rate,
                    device_channels: dev_ch as u16,
                    sample_rate: out_rate,
                    channels: send_ch as u16,
                    ..Default::default()
                }),
            });
            let work = Work::new(
                chain(cfg, dev_rate, out_rate, send_ch, chunk)?,
                Servo::new(cfg.max_correction_ppm),
                dev_ch,
                send_ch,
                out_rate,
                sink,
                state.clone(),
            );
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread = crate::app::start(pid, work, stop.clone(), state.clone())?;
            Ok(Capture {
                _feed: Feed::Thread(stop, Some(thread)),
                state,
            })
        }
    }

    /// What the Linux desktop plays: the default output's monitor, recorded by the sound
    /// server's `parec` in a child process ([`crate::virtual_dev::DesktopSound`]) at the
    /// rate and channels sent, through the same drift correction, site clock fitting and
    /// timecodes as a card's, in blocks as a card's.
    #[cfg(target_os = "linux")]
    fn start_desktop(cfg: &CaptureConfig, sink: BlockSink) -> io::Result<Capture> {
        let out_rate = if cfg.sample_rate == 0 {
            48000
        } else {
            cfg.sample_rate
        };
        let send_ch = cfg.channels.unwrap_or(2).clamp(1, 256);
        // The sound server converts to what is asked: the rate sent and the channels sent
        // (at most its 32; more are silent).
        let (dev_rate, dev_ch) = (out_rate, send_ch.min(32));
        let (period, chunk) = period_and_chunk(cfg, dev_rate);
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats {
                device: "the desktop's sound (the default output's monitor)".into(),
                device_rate: dev_rate,
                device_channels: dev_ch,
                sample_rate: out_rate,
                channels: send_ch,
                ..Default::default()
            }),
        });
        let rate = chain(cfg, dev_rate, out_rate, send_ch as usize, chunk)?;
        let work = Work::new(
            rate,
            Servo::new(cfg.max_correction_ppm),
            dev_ch as usize,
            send_ch as usize,
            out_rate,
            sink,
            state.clone(),
        );
        let d =
            crate::virtual_dev::DesktopSound::start(dev_rate, dev_ch, period, work, state.clone())?;
        Ok(Capture {
            _feed: Feed::Desktop { _d: d },
            state,
        })
    }

    /// Counters and the drift correction.
    pub fn stats(&self) -> CaptureStats {
        self.state.stats()
    }

    /// The device's health: running, failing (recent errors) or lost (no sound for a
    /// second, or ended), with why.
    pub fn status(&self) -> crate::DeviceStatus {
        status_of(&self.state)
    }

    /// Calls `f` from a thread of its own with the status at once and at each change of
    /// state (polled every 250 ms), until this capture is dropped.
    pub fn on_status(&self, f: impl Fn(&crate::DeviceStatus) + Send + 'static) {
        let state = Arc::downgrade(&self.state);
        crate::health::watch(move || state.upgrade().map(|s| status_of(&s)), f);
    }
}

fn status_of(st: &State) -> crate::DeviceStatus {
    let s = st.stats();
    st.health.status(s.frames_in, s.errors, s.ended.as_deref())
}

/// The rate conversion from the device's `dev_rate` to the `out_rate` sent, for blocks of
/// `chunk` frames, with room for the drift correction. The device at the rate asked and no
/// drift correction (the consumer corrects, or the card is its clock): its samples pass
/// through, not through a filter that changes nothing but costs time and a 1.4 ms delay.
fn chain(
    cfg: &CaptureConfig,
    dev_rate: u32,
    out_rate: u32,
    channels: usize,
    chunk: usize,
) -> io::Result<Rate> {
    let mut rate = Rate::new(
        dev_rate,
        out_rate,
        channels,
        chunk,
        0.002 + cfg.max_correction_ppm * 1e-6,
    )?;
    if dev_rate == out_rate && cfg.max_correction_ppm == 0.0 {
        rate.allow_through(true);
        rate.set_through(true);
    }
    Ok(rate)
}

/// The device period and the blocks sent, in frames at `dev_rate`. A device period of
/// about a block (a power of two unless asked): ALSA otherwise opens some devices with
/// their largest (hundreds of ms), which arrives in bursts. Blocks of the period itself
/// with `block_ms` 0 (128 frames unless asked).
fn period_and_chunk(cfg: &CaptureConfig, dev_rate: u32) -> (u32, usize) {
    let period = cfg
        .device_buffer
        .map(|f| f.clamp(16, 1 << 16))
        .unwrap_or(if cfg.block_ms == 0 {
            128
        } else {
            nearest_pow2((dev_rate as usize * cfg.block_ms.clamp(1, 1000) as usize / 1000) as u32)
        });
    // The blocks sent are the device's periods, each as it comes, with a block
    // length asked too (10 ms: 512 frames, 10.7 ms). Cut to the length itself (480
    // from periods of 512), up to a block waited for the next: a block's length of
    // lateness, back and forth, which every receiver held as buffer. Only with the
    // device's period asked as well are the blocks the length asked.
    let chunk = if cfg.block_ms == 0 || cfg.device_buffer.is_none() {
        (period as usize).max(32)
    } else {
        (dev_rate as usize * cfg.block_ms.clamp(1, 1000) as usize / 1000).max(32)
    };
    (period, chunk)
}

/// The power of two nearest `frames` (halfway: the larger), 32 to 65536.
pub(crate) fn nearest_pow2(frames: u32) -> u32 {
    let f = frames.clamp(32, 1 << 16);
    let up = f.next_power_of_two();
    let down = up / 2;
    if f - down < up - f { down } else { up }
}

#[cfg(test)]
mod tests;
