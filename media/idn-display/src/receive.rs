//! The source: its newest picture for the screen, its sound for a sound card.

use idn_common::sync::LockOk as _;
use idn_open_protocol::color::{AlphaMode, ColorConfig, Transfer};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A picture to show: its Y'CbCr planes, turned into RGB by the GPU as it draws (they
/// were converted to RGBA here first: 12% of a core at 1080p30 and twice the upload),
/// or RGBA where an HDR picture was tone-mapped (on the GPU, else on the CPU).
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub kind: Kind,
}

pub enum Kind {
    /// Y, Cb, Cr (8 bits), the chroma planes' size, and how they become RGB.
    Planes {
        y: Vec<u8>,
        cb: Vec<u8>,
        cr: Vec<u8>,
        chroma: (u32, u32),
        rgb: ColorConfig,
    },
    /// `width * height * 4` bytes.
    Rgba(Vec<u8>),
    /// Y, Cb, Cr on the display's GPU, from a source on this machine (§E.27): copied into
    /// the textures there, never through this program's memory.
    Gpu {
        picture: idn_open_protocol::gpu::GpuPicture,
        chroma: (u32, u32),
        rgb: ColorConfig,
    },
    /// RGBA on the display's GPU: an HDR picture tone-mapped there, one that came on the
    /// GPU or one decoded on the CPU whose planes went up
    /// ([`idn_open_protocol::gpu::GpuToneMap`]: one plane, `width * 4` bytes a row, rows
    /// on 256 bytes).
    GpuRgba(idn_open_protocol::gpu::GpuPicture),
}

/// HDR pictures tone-mapped on the display's GPU ([`GpuToneMap`]): those that come on the
/// GPU, and those decoded on the CPU (their planes uploaded), with the rule every
/// receiver's GPU work falls back by (as `idn_shq_gpu::OrCpu`): a picture too large for the
/// GPU's buffers tone-mapped on the CPU alone; any other failure, and every later one is.
/// Made at the first HDR picture. Never on a software GPU (llvmpipe, WARP): its shader runs
/// on the CPU's cores anyway, computing per pixel what the CPU's tone map looks up in
/// tables. `IDN_DISPLAY_GPU_TONEMAP=0`: on the CPU (to compare).
///
/// [`GpuToneMap`]: idn_open_protocol::gpu::GpuToneMap
struct ToneOnGpu {
    map: Option<idn_open_protocol::gpu::GpuToneMap>,
    off: bool,
    /// Why it is off from the start, said at the first HDR picture.
    off_why: Option<&'static str>,
    too_large_said: bool,
}

impl ToneOnGpu {
    /// For a display whose GPU is a software one (`software`) or a real one.
    fn new(software: bool) -> ToneOnGpu {
        ToneOnGpu {
            map: None,
            off: software,
            off_why: software.then_some("a software GPU: the CPU's tables are quicker"),
            too_large_said: false,
        }
    }

    /// `picture` (`w` × `h`, as `rgb` describes it, PQ or HLG), on the GPU, as RGBA there;
    /// `None`: this one is the CPU's.
    fn map(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        picture: &idn_open_protocol::gpu::GpuPicture,
        (w, h): (u32, u32),
        rgb: &ColorConfig,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        self.with(hand, |t| t.tone_map(hand, picture, w, h, rgb))
    }

    /// The same for a picture decoded on the CPU: its `planes` uploaded, then tone-mapped.
    fn map_planes(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        planes: &[idn_open_protocol::shq::Plane],
        (w, h): (u32, u32),
        rgb: &ColorConfig,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        self.with(hand, |t| t.tone_map_planes(hand, planes, w, h, rgb))
    }

    /// `run` on the tone map (made the first time), the fallback rule applied to its
    /// result.
    fn with(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        run: impl FnOnce(
            &mut idn_open_protocol::gpu::GpuToneMap,
        ) -> std::io::Result<idn_open_protocol::gpu::GpuPicture>,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        if self.off {
            if let Some(why) = self.off_why.take() {
                eprintln!("idn-display: HDR tone-mapped on the CPU ({why})");
            }
            return None;
        }
        if self.map.is_none() {
            if !idn_common::switches::on("IDN_DISPLAY_GPU_TONEMAP") {
                eprintln!("idn-display: HDR tone-mapped on the CPU (IDN_DISPLAY_GPU_TONEMAP=0)");
                self.off = true;
                return None;
            }
            match idn_open_protocol::gpu::GpuToneMap::new(hand) {
                Ok(t) => {
                    eprintln!("idn-display: HDR tone-mapped on the GPU");
                    self.map = Some(t);
                }
                Err(e) => {
                    eprintln!("idn-display: HDR tone-mapped on the CPU (the GPU's shader: {e})");
                    self.off = true;
                    return None;
                }
            }
        }
        match run(self.map.as_mut()?) {
            Ok(p) => Some(p),
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                if !self.too_large_said {
                    self.too_large_said = true;
                    eprintln!(
                        "idn-display: HDR pictures too large for the GPU tone-mapped on the CPU ({e})"
                    );
                }
                None
            }
            // (A picture its planes don't describe: the CPU's checks have the last word.)
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => None,
            Err(e) => {
                eprintln!("idn-display: HDR tone-mapped on the CPU from now ({e})");
                self.off = true;
                self.map = None;
                None
            }
        }
    }
}

/// The newest picture, waiting to be drawn (older ones not drawn are dropped: the screen
/// shows the latest, never a queue). A wall's pictures shown by time (§D.8.7) wait
/// instead in a queue of three, by moment, each for its refresh.
#[derive(Default)]
pub struct Latest {
    slot: Mutex<Option<Picture>>,
    ready: Condvar,
    timed: Mutex<crate::timing::Queue<Picture>>,
}

impl Latest {
    pub fn put(&self, p: Picture) {
        *self.slot.lock_ok() = Some(p);
        self.ready.notify_all();
    }

    /// The newest picture not yet taken.
    pub fn take(&self) -> Option<Picture> {
        self.slot.lock_ok().take()
    }

    /// A picture to be shown at about `at` (handed over early, by time).
    pub fn put_timed(&self, at: Instant, p: Picture) {
        self.timed.lock_ok().push(at, p);
    }

    /// The picture to draw now: the newest one put without a moment, as [`Latest::take`];
    /// else, with `due` (a refresh and the period), the one the queue's
    /// [`choose`](crate::timing::choose) gives for that refresh, with its moment. `None`:
    /// nothing new (what is on the screen stays).
    pub fn take_due(&self, due: Option<(Instant, Duration)>) -> Option<(Picture, Option<Instant>)> {
        if let Some(p) = self.take() {
            return Some((p, None));
        }
        let (refresh, period) = due?;
        let (at, p) = self.timed.lock_ok().take(refresh, period)?;
        Some((p, Some(at)))
    }

    /// The earliest moment of the pictures waiting by time.
    pub fn first_moment(&self) -> Option<Instant> {
        self.timed.lock_ok().first()
    }

    /// Pictures waiting by time never shown (a newer one was due by the same refresh, or
    /// three more were waiting).
    pub fn skipped(&self) -> u64 {
        self.timed.lock_ok().skipped
    }

    /// Waits up to `timeout` for a picture.
    #[cfg(target_os = "linux")]
    pub fn wait(&self, timeout: Duration) -> Option<Picture> {
        use idn_common::sync::CondvarOk as _;
        let g = self.slot.lock_ok();
        // A poisoned lock waits on rather than panicking (consistency round 2026-12-02).
        let (mut g, _) = self
            .ready
            .wait_timeout_while_ok(g, timeout, |p| p.is_none());
        g.take()
    }
}

/// The connection as the window sees it, for remote control (R.25): the input (once
/// open), and whether its source takes keyboard and mouse (`idn_input="true"`).
#[derive(Default)]
pub struct Link {
    pub input: Mutex<Option<Arc<Input>>>,
    /// The source takes keyboard and mouse, over a session with a site member or a linked
    /// computer (and `peer`, if given): a source's claim alone let anyone on the LAN
    /// announcing a screen be sent this keyboard.
    pub controllable: AtomicBool,
    /// The computer control is meant for (its key's fingerprint), if known.
    pub peer: Option<String>,
    /// Latency probes on their way (R.25 stage 2: Ctrl+Alt+P), when sent; and the round
    /// trips of those answered, in ms.
    pub probes: Mutex<std::collections::HashMap<u32, std::time::Instant>>,
    pub probe_ms: Mutex<Vec<f64>>,
    /// What the receiver has seen, for the display service's status (§D.8).
    pub seen: Mutex<Seen>,
    /// The sound: the source's channels on the card's first outputs and the gain (`None`:
    /// left and right, as they come).
    pub sound: Mutex<Option<(Vec<u16>, f32)>>,
}

/// What a feed's receiver has seen (§D.8): its connection, its pictures.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    /// Connected to the source (or to the one a routing source sent it to).
    pub connected: bool,
    /// Why it isn't, the last time it said.
    pub reason: String,
    /// The source a routing source sent it to (§1.8).
    pub routed_to: Option<String>,
    /// The last picture's arrival, and how many came.
    pub last_picture: Option<std::time::Instant>,
    pub pictures: u64,
    /// The last picture's size and the frame rate it gave.
    pub size: Option<(u32, u32)>,
    pub frame_rate: Option<f64>,
    /// It came on the GPU (handed over, or SpeedHQ reconstructed there).
    pub on_gpu: bool,
    /// How it came (`squic`, `quic`, `tcp`, …).
    pub via: &'static str,
    /// Pictures that came but couldn't be shown: HDR on the GPU that could be neither
    /// tone-mapped there nor read back.
    pub unshown: u64,
    /// The sound's lane on the card, about once a second while sound comes: whether it
    /// plays by time, its latency, how it is locked to the source.
    pub sound: Option<idn_open_protocol::audio::LaneStats>,
}

/// The sound's latency on the card, ms: by the card's level, as it always was, or by time
/// (each sample this long after its site time) for a block on this machine's grandmaster.
const SOUND_MS: u32 = 40;

/// How early a synced input (a wall, §E.14) hands sound over before its moment: the
/// latency a lane by level holds, so sound played by level is heard at the moment, and
/// sound played by time is in its lane that long before it is due.
const SOUND_LEAD: Duration = Duration::from_millis(SOUND_MS as u64);

/// A lane's latency within this of what it should be is left as it is (a source whose
/// moments follow its arrivals moves them by its jitter: set again with every block, the
/// lane would cut or pad each time).
const SOUND_SLACK_MS: u32 = 2;

/// The latency the sound's lane holds for a block, ms, given what it holds `now`. `ours`:
/// the block is on this machine's grandmaster (`audio::site_time`); `present_site_us`:
/// its moment on a synced input; `timestamp`: its timestamp (100 ns).
///
/// Unsynced, [`SOUND_MS`], by time when the block is ours (two displays of one source
/// play the same sample together), else by level as before.
///
/// Synced, the picture is shown at the block's timestamp plus the group's delay (its
/// moment). The input used to hold sound until that moment and the lane added its own
/// 40 ms on top: the sound came 40 ms after the picture. Now the input hands it over
/// [`SOUND_LEAD`] early, and a block that is ours plays by time with the group's delay as
/// the lane's latency (its moment less its timestamp): each sample is heard at its
/// picture's moment, the card's own delay counted in, on every screen of the wall alike.
/// One not ours plays by level at [`SOUND_MS`]: handed over that much early, it is heard
/// at about its moment (plus the card's delay, as before). A delay out of range (a clock
/// step: the moment is "now") leaves the latency as it is.
fn lane_ms(now: u32, ours: bool, present_site_us: Option<i64>, timestamp: i64) -> u32 {
    let Some(moment) = present_site_us.filter(|_| ours) else {
        return SOUND_MS;
    };
    let delay_us = moment.saturating_sub(timestamp / 10);
    if !(0..=10_000_000).contains(&delay_us) {
        return now;
    }
    let ms = ((delay_us + 500) / 1000).max(1) as u32;
    if ms.abs_diff(now) <= SOUND_SLACK_MS {
        now
    } else {
        ms
    }
}

/// What to receive and where its sound goes.
pub struct Config {
    /// The source, `HOST (name)` or `address:port`.
    pub source: String,
    /// This display's name as the source sees it.
    pub receiver_name: String,
    /// Play its sound on this sound card (`Some("")`: the default).
    pub audio: Option<String>,
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    pub discovery_server: Option<String>,
    /// The display's GPU, for pictures handed over GPU to GPU (§E.27).
    pub gpu: Option<idn_open_protocol::gpu::GpuHandIn>,
    /// That GPU is a software one (llvmpipe, WARP): HDR pictures tone-mapped on the CPU.
    pub gpu_software: bool,
    /// For games (R.25 stage 2): this thread at real-time priority, the fewest pictures
    /// waiting.
    pub game: bool,
    /// Presented in step with the other screens of a video wall (`sync/1`, §E.14).
    pub sync: Option<idn_open_protocol::sync::SyncConfig>,
    /// Synced pictures shown by time (§D.8.7): handed over this early and put with their
    /// moment ([`Latest::put_timed`]), each shown at its refresh. `None`: handed over at
    /// their moment and shown as they come, as before.
    pub lead: Option<Duration>,
}

/// Receives until `stop`, handing pictures to `latest` and calling `woken` for each
/// (the window's event loop draws then).
pub fn run(
    cfg: Config,
    latest: Arc<Latest>,
    link: Arc<Link>,
    stop: Arc<AtomicBool>,
    woken: impl Fn() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("idn-display-in".into())
        .spawn(move || {
            let sound = link.sound.lock_ok().clone();
            let mut asked = channels_asked(cfg.audio.is_some(), sound.as_ref());
            let make = || InputConfig {
                receiver_name: cfg.receiver_name.clone(),
                secure: cfg.secure.clone(),
                discovery_server: cfg.discovery_server.clone(),
                // The newest picture only: a late one is dropped, not shown late.
                skip_late: true,
                // For games: none waiting behind the one being shown.
                queue: if cfg.game {
                    2
                } else {
                    InputConfig::new("").queue
                },
                gpu: cfg.gpu.clone(),
                // SpeedHQ's inverse DCT on the GPU, its pictures left there (§E.27):
                // the CPU only reads the bitstream. `IDN_DISPLAY_GPU_DECODE=0`: decoded
                // on the CPU (to compare).
                coefficients: cfg.gpu.is_some()
                    && idn_common::switches::on("IDN_DISPLAY_GPU_DECODE"),
                // Sound handed over a little before its moment, played there by time or
                // by level ([`lane_ms`]); pictures by time a refresh and a little early.
                sync: cfg.sync.clone().map(|s| {
                    let s = s.with_audio_lead(SOUND_LEAD);
                    match cfg.lead {
                        Some(l) => s.with_lead(l),
                        None => s,
                    }
                }),
                // The source's requests are shown (below): `identify/1` announced.
                identify: true,
                // Only the channels played: none without a sound card.
                audio_channels: asked.clone(),
                ..InputConfig::new(&cfg.source)
            };
            // Tried again while it can't open (the screen said "connecting" for ever
            // with this thread gone).
            let failed = |e: &std::io::Error| link.seen.lock_ok().reason = e.to_string();
            let Some(input) = open_kept(&cfg.source, make, &stop, failed) else {
                return;
            };
            let input = Arc::new(input);
            *link.input.lock_ok() = Some(input.clone());
            if cfg.game && !idn_common::rt::audio_this_thread() {
                eprintln!(
                    "idn-display: no real-time priority here (an rtprio limit or RealtimeKit)"
                );
            }
            let playback = cfg.audio.as_ref().and_then(|d| {
                let pc = idn_audio::PlaybackConfig {
                    device: Some(d.clone()).filter(|d| !d.is_empty() && d != "default"),
                    latency_ms: SOUND_MS,
                    max_correction_ppm: 1000.0,
                    device_buffer: None,
                    ..Default::default()
                };
                match idn_audio::Playback::start(&pc) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        eprintln!("idn-display: sound card {d:?}: {e}");
                        None
                    }
                }
            });
            let lane = playback.as_ref().map(|p| p.lane());
            // When the lane's figures were last put in what was seen, and when the last
            // sound block came.
            let mut sound_said: Option<std::time::Instant> = None;
            let mut sound_last: Option<std::time::Instant> = None;
            let mut on_gpu_said = false;
            let mut unshown_said = false;
            // A picture too large for the GPU's buffers on the CPU alone; every one once the
            // GPU fails (one 8K picture kept a display on the CPU for good: A2).
            let mut tone = ToneOnGpu::new(cfg.gpu_software);
            let mut recon = match &cfg.gpu {
                Some(h) => idn_shq_gpu::OrCpu::adopt(h),
                None => idn_shq_gpu::OrCpu::new(None),
            };
            while !stop.load(Ordering::Relaxed) {
                if let Some(i) = input.take_identify() {
                    identify(&cfg.source, i);
                }
                // The sound stopped (the pictures may go on): its figures are no longer
                // said (§D.8.7: only while it plays; a lane that wasn't there was shown
                // locked and playing).
                if sound_stopped(sound_last, std::time::Instant::now()) {
                    sound_last = None;
                    sound_said = None;
                    link.seen.lock_ok().sound = None;
                }
                // Other channels chosen (or the card didn't start): asked for from now on.
                let want = channels_asked(lane.is_some(), link.sound.lock_ok().as_ref());
                if want != asked {
                    input.set_audio_channels(want.clone());
                    asked = want;
                }
                match input.recv(Duration::from_millis(200)) {
                    Some(InputEvent::Video(mut v)) => {
                        let (w, h) = (v.picture.width, v.picture.height);
                        // On the GPU (§E.27). Read back only for what needs the samples
                        // here: HDR the GPU couldn't tone-map, tone-mapped on the CPU.
                        let mut on_gpu = v.gpu.take();
                        // SpeedHQ as coefficients: reconstructed there, as a picture
                        // handed over there; on the CPU what the GPU can't take.
                        if let Some(c) = v.picture.coefficients.take() {
                            let rebuilt = recon.reconstruct_gpu_or_cpu(&c);
                            if let Some(n) = recon.take_note() {
                                eprintln!("idn-display: {}: {}", cfg.source, n.line());
                                // The input's own decoder from now on (all the cores).
                                if n.gpu_gone() {
                                    input.set_coefficients(false);
                                }
                            }
                            match rebuilt {
                                idn_shq_gpu::Rebuilt::Gpu(g) => {
                                    if !on_gpu_said {
                                        eprintln!(
                                            "idn-display: SpeedHQ reconstructed on the GPU"
                                        );
                                        on_gpu_said = true;
                                    }
                                    v.picture.planes = c
                                        .planes
                                        .iter()
                                        .map(|p| idn_open_protocol::shq::Plane {
                                            width: p.width,
                                            height: p.height,
                                            data: Vec::new(),
                                        })
                                        .collect();
                                    on_gpu = Some(g);
                                }
                                idn_shq_gpu::Rebuilt::Cpu(p) => v.picture = p,
                            }
                        }
                        if v.picture.planes.len() < 3 || w == 0 || h == 0 {
                            continue;
                        }
                        // HDR on the GPU: tone-mapped there into RGBA (the CPU's
                        // arithmetic), else read back for the CPU's. HDR decoded on the
                        // CPU: its planes up and tone-mapped on the GPU (less to upload
                        // than its RGBA, none of the work here), else on the CPU.
                        let mut toned = None;
                        let mut toned_from_memory = false;
                        if let Some(g) = &on_gpu
                            && v.rgb.transfer != Transfer::Sdr
                        {
                            let Some(hand) = &cfg.gpu else { continue };
                            toned = tone.map(hand, g, (w as u32, h as u32), &v.rgb);
                            if toned.is_none() {
                                match g.read_planes(hand) {
                                    Ok(data) => {
                                        for (pl, d) in v.picture.planes.iter_mut().zip(data) {
                                            pl.data = d;
                                        }
                                        on_gpu = None;
                                    }
                                    // Not shown: said once (the screen stayed black
                                    // with nothing in the log), and counted.
                                    Err(e) => {
                                        if !unshown_said {
                                            eprintln!(
                                                "idn-display: HDR pictures on the GPU can't be tone-mapped there nor read back ({e}): not shown"
                                            );
                                            unshown_said = true;
                                        }
                                        link.seen.lock_ok().unshown += 1;
                                        continue;
                                    }
                                }
                            }
                        } else if v.rgb.transfer != Transfer::Sdr
                            && let Some(hand) = &cfg.gpu
                        {
                            toned = tone.map_planes(
                                hand,
                                &v.picture.planes,
                                (w as u32, h as u32),
                                &v.rgb,
                            );
                            toned_from_memory = toned.is_some();
                        }
                        let p = &v.picture.planes;
                        let kind = if let Some(rgba) = toned {
                            Kind::GpuRgba(rgba)
                        } else if let Some(picture) = on_gpu {
                            let cb = &v.picture.planes[1];
                            Kind::Gpu {
                                chroma: (cb.width as u32, cb.height as u32),
                                picture,
                                rgb: v.rgb,
                            }
                        } else if v.rgb.transfer == Transfer::Sdr {
                            let mut it = v.picture.planes.into_iter();
                            let (y, cb, cr) =
                                (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
                            Kind::Planes {
                                chroma: (cb.width as u32, cb.height as u32),
                                y: y.data,
                                cb: cb.data,
                                cr: cr.data,
                                rgb: v.rgb,
                            }
                        } else {
                            // PQ / HLG: tone-mapped to SDR on the CPU, as the library does.
                            let mut rgba = Vec::new();
                            idn_open_protocol::color::planes_to_rgba_into(
                                p,
                                w,
                                h,
                                AlphaMode::Opaque,
                                &v.rgb,
                                &mut rgba,
                            );
                            Kind::Rgba(rgba)
                        };
                        {
                            let mut s = link.seen.lock_ok();
                            s.last_picture = Some(std::time::Instant::now());
                            s.pictures += 1;
                            s.size = Some((w as u32, h as u32));
                            s.frame_rate = (v.header.frame_rate_d > 0).then(|| {
                                v.header.frame_rate_n as f64 / v.header.frame_rate_d as f64
                            });
                            // (Decoded or handed over there: not a CPU's picture put
                            // there to be tone-mapped.)
                            s.on_gpu = matches!(kind, Kind::Gpu { .. } | Kind::GpuRgba(_))
                                && !toned_from_memory;
                            s.via = v.via;
                        }
                        let picture = Picture {
                            width: w as u32,
                            height: h as u32,
                            kind,
                        };
                        // By time: queued with its moment, shown at its refresh. (The
                        // screen is still woken: one due by the next refresh goes at
                        // once.)
                        match v.present_at.filter(|_| cfg.lead.is_some()) {
                            Some(at) => latest.put_timed(at, picture),
                            None => latest.put(picture),
                        }
                        woken();
                    }
                    // The source's capabilities: whether it takes keyboard and mouse.
                    Some(InputEvent::Metadata { xml, .. }) if xml.contains("ndi_capabilities") => {
                        let (k, v) = idn_open_protocol::remote::CAPABILITY;
                        let takes = xml.contains(&format!("{k}=\"{v}\""));
                        let st = input.stats();
                        let trusted = st.encrypted
                            && (st.site_trust || st.linked)
                            && link
                                .peer
                                .as_deref()
                                .is_none_or(|p| st.peer_fp.as_deref() == Some(p));
                        if takes && !trusted {
                            eprintln!(
                                "idn-display: the source takes keyboard and mouse, but not over a session with {}: not sent",
                                if link.peer.is_some() {
                                    "the computer chosen"
                                } else {
                                    "a site member or a linked computer"
                                }
                            );
                        }
                        link.controllable.store(takes && trusted, Ordering::Relaxed);
                    }
                    // A latency probe's answer (R.25 stage 2): its round trip.
                    Some(InputEvent::Metadata { xml, .. })
                        if let Some(id) = idn_open_protocol::remote::probe_of(&xml) =>
                    {
                        if let Some(t) = link.probes.lock_ok().remove(&id) {
                            link.probe_ms
                                .lock_ok()
                                .push(t.elapsed().as_secs_f64() * 1e3);
                        }
                    }
                    Some(InputEvent::State(st)) => {
                        // A new session (or none): control waits for its capabilities.
                        link.controllable.store(false, Ordering::Relaxed);
                        use idn_open_protocol::input::ConnectionState as C;
                        let mut s = link.seen.lock_ok();
                        match st {
                            C::Connected(_) => s.connected = true,
                            C::Routed { name, .. } => {
                                s.connected = true;
                                s.routed_to = Some(name);
                            }
                            C::Connecting => s.connected = false,
                            C::Lost(why) => {
                                s.connected = false;
                                s.reason = why;
                            }
                        }
                    }
                    Some(InputEvent::Audio(a)) => {
                        if let Some(lane) = &lane {
                            // Its site time when it is on our grandmaster: played by time,
                            // at the latency `lane_ms` gives (by level without one).
                            let at = idn_open_protocol::audio::site_time(
                                a.header.timestamp,
                                a.header.metadata.as_deref(),
                            );
                            lane.follow_latency(lane_ms(
                                lane.latency_ms(),
                                at.is_some(),
                                a.present_site_us,
                                a.header.timestamp,
                            ));
                            let sound = link.sound.lock_ok().clone();
                            match sound {
                                // Left and right on the card's first two outputs.
                                None => {
                                    let map: Vec<(usize, u16)> = (0..a.channels.len().min(2))
                                        .map(|c| (c, c as u16))
                                        .collect();
                                    lane.push_timed(
                                        a.header.sample_rate,
                                        &a.channels,
                                        Some(&map[..]),
                                        at,
                                    );
                                }
                                // The channels chosen, in order, at their level (§D.8).
                                Some((chosen, gain)) => {
                                    let have = a.source_channels();
                                    let found = picks(&chosen, have.as_deref(), a.channels.len());
                                    let picked: Vec<Vec<f32>> = found
                                        .iter()
                                        .map(|&(i, _)| {
                                            a.channels[i].iter().map(|x| x * gain).collect()
                                        })
                                        .collect();
                                    let map: Vec<(usize, u16)> = found
                                        .iter()
                                        .enumerate()
                                        .map(|(k, &(_, o))| (k, o))
                                        .collect();
                                    lane.push_timed(
                                        a.header.sample_rate,
                                        &picked,
                                        Some(&map[..]),
                                        at,
                                    );
                                }
                            }
                            sound_last = Some(std::time::Instant::now());
                            if sound_said.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                                sound_said = Some(std::time::Instant::now());
                                link.seen.lock_ok().sound = Some(lane.stats());
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
        .expect("a thread")
}

/// Until when the screens show the machine's name for a request, and whether one is on
/// its way to the display service: one at a time, whichever screen's source asked.
static IDENTIFY: Mutex<(Option<std::time::Instant>, bool)> = Mutex::new((None, false));

/// `from` asks this display to identify itself (`identify/1`, §E.29.4): the machine's
/// name on every screen for the request's seconds, through the display service (the
/// same card as the Site Manager's "identify"; nothing when it doesn't run). A request
/// while one is on its way, or within what the screens show already, adds none. Never
/// a tone: a display's sound, if any, is the source's. Never blocks the caller.
pub fn identify(from: &str, i: idn_open_protocol::ext::Identify) {
    let secs = u64::from(i.seconds);
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    {
        let mut g = IDENTIFY.lock_ok();
        if g.1 || g.0.is_some_and(|u| u >= end) {
            return;
        }
        *g = (Some(end), true);
    }
    eprintln!("idn-display: asked to identify this display by {from}: {secs} s");
    let spawned = std::thread::Builder::new()
        .name("idn-display-identify".into())
        .spawn(move || {
            idn_common::screens::identify(secs);
            IDENTIFY.lock_ok().1 = false;
        });
    if spawned.is_err() {
        *IDENTIFY.lock_ok() = (None, false);
    }
}

/// The input `make` gives for `source`, opened: tried again while it fails, 1 s after
/// the first try and twice as long each time up to `IDN_INPUT_OPEN_RETRY_S` (default
/// 30 s), until it opens or `stop`. It fails only when its local ports can't be opened,
/// which can pass (an interface not up yet at boot, a fixed port a closing program still
/// holds). Why is said once; `failed` hears every failure. `None` once stopped.
pub(crate) fn open_kept(
    source: &str,
    make: impl Fn() -> InputConfig,
    stop: &AtomicBool,
    mut failed: impl FnMut(&std::io::Error),
) -> Option<Input> {
    // (Made at the first failure: the switch is read only then.)
    let mut wait: Option<idn_common::backoff::Backoff> = None;
    let mut said = false;
    loop {
        match Input::open(make()) {
            Ok(i) => {
                if said {
                    eprintln!("idn-display: {source}: opened");
                }
                return Some(i);
            }
            Err(e) => {
                if !said {
                    eprintln!("idn-display: {source}: {e} (trying again)");
                    said = true;
                }
                failed(&e);
                let backoff = wait.get_or_insert_with(|| {
                    idn_common::backoff::Backoff::new(Duration::from_secs(1), retry_max())
                });
                let until = std::time::Instant::now() + backoff.next();
                while std::time::Instant::now() < until {
                    if stop.load(Ordering::Relaxed) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

/// The longest wait between tries to open an input (`IDN_INPUT_OPEN_RETRY_S`, seconds,
/// at least 1; default 30).
fn retry_max() -> Duration {
    let s = idn_common::switches::value("IDN_INPUT_OPEN_RETRY_S")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30);
    Duration::from_secs(s.max(1))
}

/// The source's channels to receive (`channels/1`, §E.21): none without a sound card,
/// else those played, once each (left and right, 0 and 1, when none were chosen). A
/// 64-channel desk source then sends a screen the two it plays, not all 64.
fn channels_asked(card: bool, sound: Option<&(Vec<u16>, f32)>) -> Option<Vec<u16>> {
    if !card {
        return Some(Vec::new());
    }
    let mut p = sound.map_or_else(|| vec![0, 1], |(chosen, _)| chosen.clone());
    p.sort_unstable();
    p.dedup();
    Some(p)
}

/// Where the source's channel `c` is in a block holding `have` (`None`: every channel,
/// in order); `None` when the block hasn't it.
fn block_index(c: u16, have: Option<&[u16]>) -> Option<usize> {
    match have {
        Some(h) => h.iter().position(|&x| x == c),
        None => Some(c as usize),
    }
}

/// The chosen channels in a block of `n` holding `have` (as [`block_index`]): each
/// one there as (its index in the block, the card output it plays on), in the order
/// chosen. A chosen channel the block lacks leaves its output silent; the ones after it
/// keep theirs (bug run 2026-12: they moved one output down).
fn picks(chosen: &[u16], have: Option<&[u16]>, n: usize) -> Vec<(usize, u16)> {
    chosen
        .iter()
        .enumerate()
        .filter_map(|(k, &c)| Some((block_index(c, have).filter(|&i| i < n)?, k as u16)))
        .collect()
}

/// How long without a sound block before the sound counts as stopped and its figures
/// leave the status (§D.8.7): well over a block's time, and over the 1 s they are said at.
const SOUND_GONE: Duration = Duration::from_secs(2);

/// The sound stopped by `now`: a block came once (`last_block`), none since for
/// [`SOUND_GONE`].
fn sound_stopped(last_block: Option<Instant>, now: Instant) -> bool {
    last_block.is_some_and(|t| now.saturating_duration_since(t) >= SOUND_GONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sound's figures go about 2 s after its last block (bug run 2026-12: they stayed
    /// for the rest of the feed, a lane shown locked and playing that wasn't there).
    #[test]
    fn the_sound_counts_as_stopped_2_s_after_its_last_block() {
        let t = Instant::now();
        assert!(
            !sound_stopped(None, t + Duration::from_secs(60)),
            "never came"
        );
        assert!(!sound_stopped(Some(t), t));
        assert!(!sound_stopped(Some(t), t + Duration::from_millis(1_900)));
        assert!(sound_stopped(Some(t), t + SOUND_GONE));
        // A block after the moment asked about: not stopped.
        assert!(!sound_stopped(Some(t + Duration::from_secs(1)), t));
    }

    #[test]
    fn a_chosen_channel_missing_keeps_the_others_outputs() {
        // Chosen 3 then 0; the source sends 0 and 1: channel 0 on the second output.
        assert_eq!(picks(&[3, 0], None, 2), [(0, 1)]);
        assert_eq!(picks(&[3, 0], Some(&[0]), 1), [(0, 1)]);
        assert_eq!(picks(&[1, 0], None, 2), [(1, 0), (0, 1)]);
        assert_eq!(picks(&[4, 9], Some(&[4, 9]), 2), [(0, 0), (1, 1)]);
    }

    #[test]
    fn synced_sound_on_our_clock_waits_the_groups_delay_in_its_lane() {
        // A timestamp (100 ns) and moments 120 ms and 121.4 ms after it (µs).
        let ts = 17_650_000_000_000_000_i64;
        let at = |ms: f64| Some(ts / 10 + (ms * 1000.0) as i64);
        // Unsynced: 40 ms, by time or by level.
        assert_eq!(lane_ms(SOUND_MS, true, None, ts), SOUND_MS);
        assert_eq!(lane_ms(SOUND_MS, false, None, ts), SOUND_MS);
        // Synced, ours: the group's delay (its moment less its timestamp).
        assert_eq!(lane_ms(SOUND_MS, true, at(120.0), ts), 120);
        // A ms or two off what it holds: left as it is.
        assert_eq!(lane_ms(120, true, at(121.4), ts), 120);
        assert_eq!(lane_ms(120, true, at(126.0), ts), 126);
        // Synced, not ours: by level at 40 ms (handed over 40 ms early), whatever it held.
        assert_eq!(lane_ms(120, false, at(120.0), ts), SOUND_MS);
        // A clock step (the moment before the timestamp, or seconds after): unchanged.
        assert_eq!(lane_ms(120, true, at(-5_000.0), ts), 120);
        assert_eq!(lane_ms(120, true, at(20_000.0), ts), 120);
        // No delay at all: the least a lane holds.
        assert_eq!(lane_ms(SOUND_MS, true, at(0.0), ts), 1);
        // The lead is the latency by level: sound by level is heard at its moment.
        assert_eq!(SOUND_LEAD.as_millis(), u128::from(SOUND_MS));
    }

    #[test]
    fn only_the_channels_played_are_asked_for() {
        // No sound card: no sound at all.
        assert_eq!(channels_asked(false, None), Some(vec![]));
        assert_eq!(channels_asked(false, Some(&(vec![3], 1.0))), Some(vec![]));
        // A card and nothing chosen: left and right.
        assert_eq!(channels_asked(true, None), Some(vec![0, 1]));
        // The chosen ones, once each.
        assert_eq!(
            channels_asked(true, Some(&(vec![9, 4, 9], 1.0))),
            Some(vec![4, 9])
        );
        // Asked for 4 and 9: the block holds them in that order.
        assert_eq!(block_index(9, Some(&[4, 9])), Some(1));
        assert_eq!(block_index(4, Some(&[4, 9])), Some(0));
        assert_eq!(block_index(5, Some(&[4, 9])), None);
        // A source that sends everything (NDI).
        assert_eq!(block_index(9, None), Some(9));
    }
}
