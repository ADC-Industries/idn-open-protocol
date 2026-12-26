//! A sound card's input, as planar f32 blocks for an IDN output.

use cpal::Sample;
use cpal::traits::{DeviceTrait, StreamTrait};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::AudioBlock;
use idn_open_protocol::audio::resample::{Rate, deinterleave};
use idn_open_protocol::audio::servo::Servo;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where captured blocks go: the block, its timecode and the time since the last one.
type BlockSink = Box<dyn FnMut(&mut AudioBlock, i64, Duration) + Send>;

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
        crate::said::ready();
        if let Some(app) = &cfg.app {
            return Capture::start_app(cfg, app, Box::new(sink));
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
            return Capture::start_desktop(cfg, Box::new(sink));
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
            Box::new(sink),
            state.clone(),
        );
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
            let mut called = crate::playback::Called::new(&timing);
            let r = match fmt {
                cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
                    config,
                    move |d, _| {
                        let began = called.begin();
                        w.lock_ok().feed(d);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
                cpal::SampleFormat::I32 => device.build_input_stream::<i32, _, _>(
                    config,
                    move |d, _| {
                        let began = called.begin();
                        w.lock_ok().feed(d);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
                cpal::SampleFormat::U16 => device.build_input_stream::<u16, _, _>(
                    config,
                    move |d, _| {
                        let began = called.begin();
                        w.lock_ok().feed(d);
                        called.end(began);
                    },
                    on_err,
                    None,
                ),
                _ => device.build_input_stream::<f32, _, _>(
                    config,
                    move |d, _| {
                        let began = called.begin();
                        w.lock_ok().feed(d);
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

/// The audio thread's state.
pub(crate) struct Work {
    rate: Rate,
    servo: Servo,
    planar: Vec<Vec<f32>>,
    /// A device's integer samples as f32, reused (no allocation on the audio thread).
    conv: Vec<f32>,
    dev_ch: usize,
    out_rate: u32,
    /// Frames produced at the output rate.
    out_frames: u64,
    /// The clock the captured sound is fitted to: the site's time while
    /// this machine's site clock is usable, so what is sent keeps the site's rate (a desk
    /// on the site clock then finds nothing to correct), else this machine's own.
    clock: idn_open_protocol::audio::pace::SiteRate,
    /// On that clock, seconds: when the first samples came, and the last.
    start: Option<f64>,
    last: Option<f64>,
    /// The lead's standing offset (buffering), averaged over the second and third
    /// seconds and subtracted from later readings; the servo runs from then.
    baseline: Option<f64>,
    baseline_acc: (f64, u32),
    /// The largest lead seen (ms, as `baseline`): a callback on time with nothing left
    /// over in the resampler. The blocks' times are counted from it: the device
    /// delivers in its own size and the blocks go out in ours, so what waits for the
    /// next block goes up and down, and the mean lead is half a block late on it.
    head: f64,
    /// The timecode of the first sample sent (100 ns since the epoch); later blocks
    /// count samples from it.
    base_tc: Option<i64>,
    /// The block handed to the sink, its channels from `pool` (code review; shared buffers):
    /// a sink that only reads it allocates nothing (the buffers come
    /// straight back), and one that sends it on (`std::mem::take`) neither copies nor
    /// allocates: the buffers come back when the last receiver has sent them.
    block: AudioBlock,
    pool: idn_open_protocol::api::SamplePool,
    sink: BlockSink,
    state: Arc<State>,
    /// Whether the device delivers faster than its rate, and the waits holding it there.
    pacer: Pacer,
}

impl Work {
    pub(crate) fn new(
        rate: Rate,
        servo: Servo,
        dev_ch: usize,
        send_ch: usize,
        out_rate: u32,
        sink: BlockSink,
        state: Arc<State>,
    ) -> Self {
        // (The device's rate as its opener set it; 0 in tests: nothing paced.)
        let pacer = Pacer::new(state.stats.lock_ok().device_rate);
        Work {
            pacer,
            rate,
            servo,
            planar: vec![Vec::new(); send_ch],
            conv: Vec::new(),
            dev_ch,
            out_rate,
            out_frames: 0,
            clock: idn_open_protocol::audio::pace::SiteRate::new(),
            start: None,
            last: None,
            baseline: None,
            baseline_acc: (0.0, 0),
            head: f64::NEG_INFINITY,
            base_tc: None,
            block: AudioBlock::new(out_rate, vec![Vec::new(); send_ch]),
            // (A few blocks' worth: receivers hold a block until it is sent.)
            pool: idn_open_protocol::api::SamplePool::new(8 * send_ch.max(1)),
            sink,
            state,
        }
    }

    /// The device's own clock calls [`feed`](Self::feed) (an ASIO driver's buffer switch,
    /// Windows' low-latency mode): it never waits there, however fast the device is found.
    /// (A wait held up the driver, and what it plays with it.)
    pub(crate) fn never_waits(&mut self) {
        self.pacer.waits = false;
    }

    pub(crate) fn feed<T: cpal::SizedSample + 'static>(&mut self, data: &[T])
    where
        f32: cpal::FromSample<T>,
    {
        // A device faster than its rate held to it: the wait here, before the block goes
        // out (as a card's comes at its period's end). Only sound far ahead of real time
        // waits ([`MAX_AHEAD_S`]), or a device found too fast ([`TOO_FAST`]): a device
        // whose clock is right never does, so its real-time callback is never held up.
        // (One with no clock delivers from the reading thread itself, as ALSA's `null`
        // in cpal's own loop: the wait reads it more slowly.)
        let frames = data.len() / self.dev_ch.max(1);
        let mono = idn_open_protocol::ptp::mono_ns() as f64 / 1e9;
        let (wait, verdict) = self.pacer.block(frames, mono);
        if let Some(v) = verdict {
            crate::said::rate(&self.state, v, self.pacer.waits);
        }
        if wait > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(wait));
        }
        let now = self.clock.elapsed().as_secs_f64();
        self.feed_at(data, now);
    }

    /// [`feed`](Self::feed) with the time the samples came, in seconds on the clock they
    /// are fitted to (the tests' own clock).
    fn feed_at<T: cpal::SizedSample + 'static>(&mut self, data: &[T], now: f64)
    where
        f32: cpal::FromSample<T>,
    {
        let start = *self.start.get_or_insert(now);
        let base_tc = *self
            .base_tc
            .get_or_insert_with(|| (idn_common::epoch::now().as_nanos() / 100) as i64);
        let frames = data.len() / self.dev_ch.max(1);
        // Device samples → planar f32, the channels we send.
        for p in &mut self.planar {
            p.clear();
        }
        if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
            // SAFETY: T is f32 (checked just above); same size and alignment.
            let d = unsafe { std::slice::from_raw_parts(data.as_ptr() as *const f32, data.len()) };
            deinterleave(d, self.dev_ch, &mut self.planar);
        } else {
            self.conv.clear();
            self.conv.extend(data.iter().map(|s| f32::from_sample(*s)));
            deinterleave(&self.conv, self.dev_ch, &mut self.planar);
        }
        for p in &mut self.planar {
            p.resize(frames, 0.0); // channels the device lacks: silence
        }
        self.rate.push(&self.planar);
        let (out_rate, mut produced, mut block_n) = (self.out_rate, 0u64, 0usize);
        let (sink, block, pool) = (&mut self.sink, &mut self.block, &self.pool);
        let st = &self.state;
        let sent = self.out_frames;
        // When a block's first sample was taken, on the line the servo holds the
        // samples to (the clock less the standing lead): how long before now. Not the
        // moment it is delivered, which moves by milliseconds when the device's
        // delivery does while no sound was lost or gained. Before the line is known
        // (the first seconds): the block's length ago.
        let elapsed = now - start;
        let baseline = self.baseline.map(|b| b.max(self.head));
        let r = self.rate.pull(|planar, n| {
            let tc = base_tc + ((sent + produced) as i128 * 10_000_000 / out_rate as i128) as i64;
            let age = match baseline {
                Some(base) => elapsed + base / 1000.0 - (sent + produced) as f64 / out_rate as f64,
                None => n as f64 / out_rate as f64,
            };
            let age = Duration::from_secs_f64(age.clamp(0.0, 1.0));
            produced += n as u64;
            block_n = block_n.max(n);
            block.sample_rate = out_rate;
            block.channels.resize_with(planar.len(), Default::default);
            for (b, c) in block.channels.iter_mut().zip(planar) {
                // (The last block's buffer let go first, so that it is the one taken.)
                *b = Default::default();
                let mut v = pool.take(n);
                v.copy_from_slice(&c[..n]);
                *b = pool.share(v);
            }
            st.live.blocks_out.fetch_add(1, Ordering::Relaxed);
            sink(block, tc, age);
        });
        if r.is_err() {
            st.error();
        }
        self.out_frames += produced;
        // The drift servo: produced samples against the clock, after a second of settling.
        let lead_ms = (self.out_frames as f64 / out_rate as f64 - elapsed) * 1000.0;
        if (1.0..3.0).contains(&elapsed) && self.baseline.is_none() {
            self.baseline_acc.0 += lead_ms;
            self.baseline_acc.1 += 1;
            self.head = self.head.max(lead_ms);
        } else if elapsed >= 3.0 {
            let (sum, n) = self.baseline_acc;
            let mut base =
                *self
                    .baseline
                    .get_or_insert(if n > 0 { sum / n as f64 } else { lead_ms });
            if (lead_ms - base).abs() > RESYNC_MS {
                // The timecodes moved on by the sound lost (or back by what came late),
                // so they stay with the clock (behind it by every gap, for
                // as long as the capture ran).
                if let Some(tc) = &mut self.base_tc {
                    *tc += ((base - lead_ms) * 10_000.0) as i64;
                }
                base = lead_ms;
                self.baseline = Some(base);
                self.head = base;
                self.servo.reset();
                st.live.resyncs.fetch_add(1, Ordering::Relaxed);
            }
            // (Never ahead of the servo's line by more than a block: a reading beyond
            // that is the clock's, not sound taken early.)
            let most = base + block_n as f64 * 1000.0 / out_rate as f64;
            self.head = self.head.max(lead_ms.min(most));
            let dt = self.last.map_or(0.0, |l| now - l);
            let rel = self.servo.update(lead_ms - base, dt);
            self.rate.set_relative(rel);
        }
        self.last = Some(now);
        let l = &st.live;
        l.frames_in.fetch_add(frames as u64, Ordering::Relaxed);
        l.correction_ppm
            .store(self.servo.ppm().to_bits(), Ordering::Relaxed);
        l.lead_ms
            .store(self.servo.lead_ms().to_bits(), Ordering::Relaxed);
    }
}

/// What [`Pacer::block`] found at a window's end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Verdict {
    /// The device delivers this many times its rate (over 1 + [`TOO_FAST`]).
    Fast(f64),
    /// Within its rate again.
    Back,
}

/// Whether a capture delivers faster than its rate ([`TOO_FAST`] over two whole
/// [`FAST_WINDOW_S`] in a row, the first after [`FAST_SETTLE_S`]), and the waits that hold what is
/// sent to the rate: none while it is within it (unless [`MAX_AHEAD_S`] ahead), and every
/// block's own length, from the moment it is found too fast. Nothing is dropped: the
/// device is read more slowly. Pure: the caller gives the times (monotonic, seconds) and
/// waits what it is told.
pub(crate) struct Pacer {
    /// The device's rate (0: nothing done).
    rate: f64,
    /// Frames delivered so far.
    total: u64,
    /// When the first sound came.
    first: Option<f64>,
    /// Where the pace counts from: a time and the frames delivered by then; later frames
    /// are due at the rate from it.
    anchor: (f64, u64),
    /// The window being judged: its start, the frames delivered after it, and the waits
    /// asked in it (time the device didn't spend delivering: a device with no clock
    /// stays found out while it is paced), less what its blocks came late while held.
    window: Option<(f64, u64, f64)>,
    /// The last window was over the limit, and found too fast (two in a row).
    over: bool,
    fast: bool,
    /// Whether blocks are held to the rate at all, or only judged
    /// ([`Work::never_waits`]).
    waits: bool,
}

impl Pacer {
    pub(crate) fn new(rate: u32) -> Self {
        Pacer {
            rate: rate as f64,
            total: 0,
            first: None,
            anchor: (0.0, 0),
            window: None,
            over: false,
            fast: false,
            waits: true,
        }
    }

    /// A block of `frames` delivered at `now`: how long to wait before it goes out
    /// (seconds), and a change of verdict when a window ended.
    pub(crate) fn block(&mut self, frames: usize, now: f64) -> (f64, Option<Verdict>) {
        if self.rate <= 0.0 {
            return (0.0, None);
        }
        self.total += frames as u64;
        let Some(first) = self.first else {
            // (The first block's sound came before it: the pace counts from after it.)
            self.first = Some(now);
            self.anchor = (now, self.total);
            return (0.0, None);
        };
        let mut verdict = None;
        let mut ratio = None;
        if let Some((start, n, waited)) = &mut self.window {
            *n += frames as u64;
            let span = now - *start;
            if span >= FAST_WINDOW_S {
                // The time the device took to deliver: the window less the waits.
                ratio = Some(*n as f64 / self.rate / (span - *waited).max(1e-6));
            }
        }
        if let Some(r) = ratio {
            let too = r > 1.0 + TOO_FAST;
            // Two windows in a row, or not at all: a device that stalled just as a window
            // began brings what it kept in it, and is over the limit that once.
            let fast = too && (self.over || self.fast);
            self.over = too;
            verdict = match (fast, self.fast) {
                (true, false) => Some(Verdict::Fast(r)),
                (false, true) => Some(Verdict::Back),
                _ => None,
            };
            // The pace counts afresh from here when the device is within its rate (one a
            // few hundred ppm fast never gets ahead) or was just found too fast (held to
            // its rate from now).
            if !too || verdict.is_some() {
                self.anchor = (now, self.total);
            }
            self.fast = fast;
            self.window = Some((now, 0, 0.0));
        } else if self.window.is_none() && now - first >= FAST_SETTLE_S {
            self.window = Some((now, 0, 0.0));
        }
        if !self.waits {
            return (0.0, verdict);
        }
        let due = self.anchor.0 + (self.total - self.anchor.1) as f64 / self.rate;
        let late = (now - due).max(0.0);
        let slack = if self.fast { 0.0 } else { MAX_AHEAD_S };
        let wait = if late > MAX_AHEAD_S {
            // Far behind (the device stalled): counted afresh, the gap not sent at once.
            self.anchor = (now, self.total);
            0.0
        } else {
            (due - now - slack).max(0.0)
        };
        // While it is held to its rate, a block late for its pace counts against the
        // waits: a device with a clock, its blocks a little early (waited for) and a
        // little late, comes out at its rate, and is said to be back.
        let held = if self.fast { wait - late } else { wait };
        if let Some((_, _, waited)) = &mut self.window {
            *waited += held;
        }
        (wait, verdict)
    }
}

/// How much faster than its rate, for people: "37 times", "3%".
fn faster(ratio: f64) -> String {
    if ratio >= 1.95 {
        format!("{ratio:.0} times")
    } else {
        format!("{:.0}%", (ratio - 1.0) * 100.0)
    }
}

/// The problem said of a device found too fast.
fn too_fast_text(device: &str, ratio: f64, rate: u32, held: bool) -> String {
    let what = if held {
        format!("(no clock?): paced to {rate} Hz here")
    } else {
        format!("of {rate} Hz: open it again at the rate it has")
    };
    format!(
        "the device '{device}' delivers sound {} faster than its rate {what}",
        faster(ratio)
    )
}

#[cfg(test)]
mod tests;
