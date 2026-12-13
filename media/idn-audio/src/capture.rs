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

/// A capture delivering more than this much faster than its rate over a whole
/// [`FAST_WINDOW_S`] has no clock (ALSA's `null` hands out sound as fast as it is read)
/// or a broken one, not drift: real cards are within a few hundred ppm. It is said (the
/// log, [`CaptureStats::problem`], [`Capture::status`]) and what is sent is paced to the
/// rate (lab 2026-12: a sender on `null` sent many times real time at 99% CPU, its
/// receivers dropping seconds of sound a second, nothing said).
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
        let mut rate = Rate::new(
            dev_rate,
            out_rate,
            send_ch as usize,
            chunk,
            0.002 + cfg.max_correction_ppm * 1e-6,
        )?;
        // The card at the rate asked and no drift correction (the consumer corrects, or
        // the card is its clock): its samples pass through, not through a filter that
        // changes nothing but costs time and a 1.4 ms delay.
        if dev_rate == out_rate && cfg.max_correction_ppm == 0.0 {
            rate.allow_through(true);
            rate.set_through(true);
        }
        let work = Work::new(
            rate,
            Servo::new(cfg.max_correction_ppm),
            dev_ch as usize,
            send_ch as usize,
            out_rate,
            Box::new(sink),
            state.clone(),
        );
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
                    move || st.error(),
                )
            });
            match low {
                Ok(l) => {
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
            let err_state = state.clone();
            // The first error said, then at most one line every 10 s with the count, as
            // playback's: a card overrunning at 128 frames (about 30 a second) wrote a
            // line each time from the stream's own thread (bug run 2026-12).
            let mut said =
                idn_open_protocol::log::Throttle::new(std::time::Duration::from_secs(10));
            let on_err = move |e: cpal::Error| {
                err_state.error();
                err_state.health.error_of(&e);
                said.log(&format!("audio capture: {e}"), "errors");
            };
            let w = work.clone();
            let r = match fmt {
                cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
                    config,
                    move |d, _| w.lock_ok().feed(d),
                    on_err,
                    None,
                ),
                cpal::SampleFormat::I32 => device.build_input_stream::<i32, _, _>(
                    config,
                    move |d, _| w.lock_ok().feed(d),
                    on_err,
                    None,
                ),
                cpal::SampleFormat::U16 => device.build_input_stream::<u16, _, _>(
                    config,
                    move |d, _| w.lock_ok().feed(d),
                    on_err,
                    None,
                ),
                _ => device.build_input_stream::<f32, _, _>(
                    config,
                    move |d, _| w.lock_ok().feed(d),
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
                        "audio capture: device buffer of {chunk} frames refused ({e}); using the default"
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
    fn start_app(
        cfg: &CaptureConfig,
        app: &str,
        sink: Box<dyn FnMut(&mut AudioBlock, i64, Duration) + Send>,
    ) -> io::Result<Capture> {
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
                Rate::new(
                    dev_rate,
                    out_rate,
                    send_ch,
                    chunk,
                    0.002 + cfg.max_correction_ppm * 1e-6,
                )?,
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
    fn start_desktop(
        cfg: &CaptureConfig,
        sink: Box<dyn FnMut(&mut AudioBlock, i64, Duration) + Send>,
    ) -> io::Result<Capture> {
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
        let mut rate = Rate::new(
            dev_rate,
            out_rate,
            send_ch as usize,
            chunk,
            0.002 + cfg.max_correction_ppm * 1e-6,
        )?;
        // No drift correction: the samples pass through (the rates are the same).
        if cfg.max_correction_ppm == 0.0 {
            rate.allow_through(true);
            rate.set_through(true);
        }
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
    sink: Box<dyn FnMut(&mut AudioBlock, i64, Duration) + Send>,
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
        sink: Box<dyn FnMut(&mut AudioBlock, i64, Duration) + Send>,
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
            self.say(v);
        }
        if wait > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(wait));
        }
        let now = self.clock.elapsed().as_secs_f64();
        self.feed_at(data, now);
    }

    /// The device found too fast, or back within its rate: said once in the log, and
    /// kept as the capture's problem (its stats, its status) while it lasts.
    fn say(&self, v: Verdict) {
        let st = &self.state;
        let (text, line) = {
            let mut s = st.stats.lock_ok();
            let (text, line) = match v {
                Verdict::Fast(ratio) => {
                    let t = too_fast_text(&s.device, ratio, s.device_rate);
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
        st.health.set_problem(text);
        idn_open_protocol::log::log(&format!("audio capture: {line}"));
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
                Some(base) => {
                    elapsed + base / 1000.0 - (sent + produced) as f64 / out_rate as f64
                }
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
                // so they stay with the clock (code review: behind it by every gap, for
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

/// Whether a capture delivers faster than its rate ([`TOO_FAST`] over a whole
/// [`FAST_WINDOW_S`], the first after [`FAST_SETTLE_S`]), and the waits that hold what is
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
    /// Found too fast.
    fast: bool,
}

impl Pacer {
    pub(crate) fn new(rate: u32) -> Self {
        Pacer {
            rate: rate as f64,
            total: 0,
            first: None,
            anchor: (0.0, 0),
            window: None,
            fast: false,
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
            verdict = match (too, self.fast) {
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
            self.fast = too;
            self.window = Some((now, 0, 0.0));
        } else if self.window.is_none() && now - first >= FAST_SETTLE_S {
            self.window = Some((now, 0, 0.0));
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
fn too_fast_text(device: &str, ratio: f64, rate: u32) -> String {
    format!(
        "the device '{device}' delivers sound {} faster than its rate (no clock?): paced to {rate} Hz here",
        faster(ratio)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn device_periods_are_powers_of_two() {
        for (block, want) in [
            (960, 1024),
            (480, 512),
            (96, 128),
            (882, 1024),
            (720, 512),
            (10, 32),
        ] {
            assert_eq!(nearest_pow2(block), want, "block {block}");
        }
    }

    /// `Work` fed straight (no device): the sink's blocks joined back together must be
    /// the input, sample for sample after the filter's delay, whatever size the device
    /// delivers in, and the timecodes must count samples exactly.
    fn run(calls: &[usize]) -> (Vec<f32>, Vec<(i64, usize)>, Vec<f32>) {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 960, 0.002).unwrap(),
            Servo::new(0.0), // no clock in a test: no correction
            2,
            1,
            48000,
            Box::new(move |b: &mut AudioBlock, tc: i64, _| {
                tx.send((tc, b.channels[0].clone())).unwrap()
            }),
            state.clone(),
        );
        let mut input = Vec::new();
        let mut t = 0usize;
        for &n in calls {
            let data: Vec<f32> = (0..n)
                .flat_map(|i| {
                    let v = ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin();
                    [v, -v]
                })
                .collect();
            t += n;
            input.extend((0..n).map(|i| data[2 * i]));
            w.feed(&data);
        }
        let mut out = Vec::new();
        let mut tcs = Vec::new();
        while let Ok((tc, b)) = rx.try_recv() {
            tcs.push((tc, b.len()));
            out.extend(b.iter().copied());
        }
        // The counters the audio thread keeps without a lock, as read back.
        let st = state.stats();
        assert_eq!((st.frames_in, st.blocks_out), (t as u64, tcs.len() as u64));
        (input, tcs, out)
    }

    fn check(calls: &[usize]) {
        let (input, tcs, out) = run(calls);
        let total: usize = calls.iter().sum();
        assert!(out.len() >= total - 960, "{} of {total}", out.len());
        // The best lag is the filter delay; at it, no sample may be off (a lost frame
        // shows as a phase jump of a whole sample: error ~0.13 at 997 Hz).
        let err_at = |d: usize| {
            (d + 2000..out.len())
                .map(|i| (out[i] - input[i - d]).abs())
                .fold(0.0f32, f32::max)
        };
        let (d, err) = (0..400usize)
            .map(|d| (d, err_at(d)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert!(err < 0.02, "{calls:?}: max error {err} at lag {d}");
        // Timecodes: each block starts where the previous ended, to the sample.
        let mut expect = tcs[0].0;
        for (tc, n) in &tcs {
            assert!((tc - expect).abs() <= 1, "timecode {tc} expected {expect}");
            expect = tc + (*n as i64 * 10_000_000 / 48000);
        }
    }

    /// Input lost for 200 ms (a stalled device): the timecodes after it move on by that
    /// much, so they stay with the clock (code review: 200 ms behind from then on).
    #[test]
    fn timecodes_move_on_by_lost_input() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 960, 0.002).unwrap(),
            Servo::new(0.0),
            1,
            1,
            48000,
            Box::new(move |b: &mut AudioBlock, tc: i64, _| {
                tx.send((tc, b.channels[0].len())).unwrap()
            }),
            state.clone(),
        );
        let data = vec![0.25f32; 960];
        let ms = |m: u64| m as f64 / 1000.0;
        // 20 ms a call: 4 s, then 200 ms with nothing, then 1 s more.
        for k in 0..200 {
            w.feed_at(&data, ms(20 * k));
        }
        for k in 0..50 {
            w.feed_at(&data, ms(4_200 + 20 * k));
        }
        let tcs: Vec<(i64, usize)> = rx.try_iter().collect();
        let frames: usize = tcs.iter().map(|t| t.1).sum();
        let (first, last) = (tcs[0], tcs[tcs.len() - 1]);
        let end = last.0 + (last.1 as i64 * 10_000_000 / 48000);
        // How far the timecodes moved beyond the samples counted, in ms.
        let moved = (end - first.0 - (frames as i64 * 10_000_000 / 48000)) as f64 / 10_000.0;
        assert!((moved - 200.0).abs() < 25.0, "moved {moved} ms");
        assert_eq!(state.stats().resyncs, 1);
    }

    /// The device starts to deliver 2.4 ms later (its blocks the same, nothing lost):
    /// each block's first sample is still said to be taken when it was, by the count
    /// of samples, not 2.4 ms later (a receiver playing by time would move its sound
    /// by that, and back again while the servo takes the lead back).
    #[test]
    fn a_blocks_time_stays_with_its_samples_when_delivery_moves() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let now = Arc::new(Mutex::new(0.0f64));
        let at = now.clone();
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 96, 0.002).unwrap(),
            Servo::new(0.0),
            1,
            1,
            48000,
            Box::new(move |_: &mut AudioBlock, tc: i64, age: Duration| {
                tx.send((tc, *at.lock().unwrap() - age.as_secs_f64())).unwrap()
            }),
            state.clone(),
        );
        let data = vec![0.25f32; 96];
        let feed = |w: &mut Work, t: f64| {
            *now.lock().unwrap() = t;
            w.feed_at(&data, t);
        };
        // 2 ms a call for 6 s; then every call 2.4 ms later, for 2 s.
        for k in 0..3000 {
            feed(&mut w, k as f64 * 0.002);
        }
        for k in 3000..4000 {
            feed(&mut w, k as f64 * 0.002 + 0.0024);
        }
        // When each block was taken against its timecode (the count of samples): the
        // same before and after, within what the servo stretched in those 2 s.
        let v: Vec<(i64, f64)> = rx.try_iter().collect();
        let off = |(tc, taken): (i64, f64)| (taken - (tc - v[0].0) as f64 / 1e7) * 1000.0;
        let mean = |s: &[(i64, f64)]| s.iter().map(|&x| off(x)).sum::<f64>() / s.len() as f64;
        let n = v.len();
        let before = mean(&v[n * 5 / 8..n * 6 / 8 - 10]);
        let after = mean(&v[n * 6 / 8 + 10..]);
        assert!((after - before).abs() < 0.3, "moved {} ms", after - before);
        assert_eq!(state.stats().resyncs, 0);
    }

    /// A device that delivers 512 frames at a time, sent on in blocks of 480: what
    /// waits for the next block goes up and down, and every block's first sample is
    /// still said to be at least the block's length old (it was said about half a
    /// block younger, by the mean: a receiver playing by time kept that much less).
    #[test]
    fn a_blocks_first_sample_is_at_least_a_block_old() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 480, 0.002).unwrap(),
            Servo::new(0.0),
            1,
            1,
            48000,
            Box::new(move |_: &mut AudioBlock, _: i64, age: Duration| {
                tx.send(age.as_secs_f64() * 1000.0).unwrap()
            }),
            state.clone(),
        );
        let data = vec![0.25f32; 512];
        for k in 0..800 {
            w.feed_at(&data, k as f64 * 512.0 / 48000.0);
        }
        let ages: Vec<f64> = rx.try_iter().collect();
        let late = &ages[ages.len() / 2..];
        let (least, most) = late
            .iter()
            .fold((f64::MAX, 0.0f64), |(a, b), &x| (a.min(x), b.max(x)));
        assert!(least > 9.5, "least {least} ms");
        assert!(most < 23.0, "most {most} ms");
    }

    /// A device with no clock (ALSA's `null`: a block costs it 1/37 of its length) is
    /// found too fast after its first window, said with how much, and from then on held
    /// to its rate, nothing dropped; back at its rate (a clock, its blocks a little early
    /// and late), it is said to be back within two windows.
    #[test]
    fn a_device_with_no_clock_is_found_out_and_paced() {
        let (rate, frames) = (48_000u32, 128usize);
        let len = frames as f64 / rate as f64;
        let mut p = Pacer::new(rate);
        let (mut now, mut sent) = (0.0f64, 0u64);
        let mut fast_at = None;
        while now < 20.0 {
            now += len / 37.0;
            let (wait, v) = p.block(frames, now);
            sent += frames as u64;
            now += wait;
            if let Some(v) = v {
                assert!(fast_at.is_none(), "said once: {v:?}");
                let Verdict::Fast(r) = v else {
                    panic!("{v:?}")
                };
                assert!((30.0..45.0).contains(&r), "ratio {r}");
                fast_at = Some((now, sent));
            }
        }
        let (at, sent_then) = fast_at.expect("found too fast");
        assert!(
            (FAST_SETTLE_S + FAST_WINDOW_S..FAST_SETTLE_S + FAST_WINDOW_S + 0.1).contains(&at),
            "found at {at} s"
        );
        // Before: at most MAX_AHEAD_S ahead of real time; after: at the rate exactly.
        assert!(sent_then as f64 / rate as f64 <= at + MAX_AHEAD_S + 2.0 * len);
        let paced = (sent - sent_then) as f64 / rate as f64 / (now - at);
        assert!((paced - 1.0).abs() < 0.001, "paced at {paced} of the rate");
        // Back at its rate, with jitter: said within two windows, no waits from then.
        let start = now;
        let mut back_at = None;
        for k in 0..1_000_000u64 {
            let j = [0.0003, -0.0002, 0.0002, -0.0003][(k % 4) as usize];
            let t = start + (k + 1) as f64 * len + j;
            let (wait, v) = p.block(frames, t);
            if let Some(v) = v {
                assert_eq!(v, Verdict::Back);
                back_at = Some(t);
            }
            if back_at.is_some_and(|b| t > b + 1.0) {
                assert_eq!(wait, 0.0, "waited at {t}");
            }
            if t > start + 3.0 * FAST_WINDOW_S {
                break;
            }
        }
        let b = back_at.expect("said to be back");
        assert!(b - start <= 2.0 * FAST_WINDOW_S + 0.1, "back after {} s", b - start);
    }

    /// A card with a clock (500 ppm fast, its blocks jittering, a burst of buffered sound
    /// at the start) for an hour: never waited for, never said.
    #[test]
    fn a_card_with_a_clock_is_left_alone() {
        let (rate, frames) = (48_000u32, 1024usize);
        let len = frames as f64 / rate as f64;
        let mut p = Pacer::new(rate);
        // The burst: 0.3 s at once.
        for _ in 0..14 {
            assert_eq!(p.block(frames, 0.0), (0.0, None));
        }
        let mut k = 0u64;
        loop {
            k += 1;
            let j = [0.002, -0.001, 0.0, -0.002, 0.001][(k % 5) as usize];
            let t = k as f64 * len / 1.0005 + j;
            assert_eq!(p.block(frames, t), (0.0, None), "at {t} s");
            if t > 3600.0 {
                break;
            }
        }
        // 3% fast: found, said as 3%.
        let mut p = Pacer::new(rate);
        let mut said = None;
        for k in 0..400u64 {
            let (_, v) = p.block(frames, k as f64 * len / 1.03);
            said = said.or(v);
        }
        let Some(Verdict::Fast(r)) = said else {
            panic!("{said:?}")
        };
        assert_eq!(faster(r), "3%");
        // A rate of 0 (not known): nothing done.
        assert_eq!(Pacer::new(0).block(frames, 0.0), (0.0, None));
    }

    #[test]
    fn too_fast_said_plainly() {
        assert_eq!(
            too_fast_text("null", 37.2, 48000),
            "the device 'null' delivers sound 37 times faster than its rate (no clock?): paced to 48000 Hz here"
        );
        assert_eq!(faster(1.034), "3%");
        assert_eq!(faster(2.0), "2 times");
    }

    #[test]
    fn blocks_of_any_device_size_are_continuous() {
        check(&[960; 60]);
        check(&[480; 120]);
        check(&[16384; 4]); // a device with a huge buffer, delivering in bursts
        check(&[1000, 24, 960, 3000, 1, 960, 960, 7000]);
    }
}
