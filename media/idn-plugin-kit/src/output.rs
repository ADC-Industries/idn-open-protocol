//! The output side: what the host renders (its program, or its preview) out to the
//! network as an IDN output, the host's timestamps mapped to IDN's so that sound and
//! picture leave together.

use crate::frame::{PixelFormat, PlaneRef, VideoFrame};
use crate::settings::OutputSettings;
use crate::{ClockMap, NetConfig, NoNet, info, warn};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig,
};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The longest wait between tries to reach the IDN Node an output waits for; the first
/// is a second.
const NODE_RETRY_MAX: Duration = Duration::from_secs(15);

/// What the host renders for the output, as it asked for it: 4:2:2 planes (8 bits,
/// BT.709 limited range) of `width`×`height` at `fps`, planar float sound at
/// `sample_rate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputFormat {
    pub width: u32,
    pub height: u32,
    /// Numerator, denominator.
    pub fps: (u32, u32),
    pub sample_rate: u32,
}

/// What [`OutputSide::start`] came to.
pub enum Started {
    /// The output is on the network.
    Sending(Arc<Output>),
    /// It isn't yet, and nothing is sent: the encryption asked for is the IDN Node's, and
    /// the Node doesn't answer (why, for a person). It is asked again until it does or
    /// the output is stopped.
    Waiting(String),
}

/// One output. A host calls `start` and `stop` on one thread and hands pictures and
/// sound on others, which may still be inside a call when `stop` runs: so everything is
/// reached through `&self`, and what the media calls use is in `live`, which `stop` takes
/// away under its lock: a call under way keeps its own reference to the network output
/// until it returns.
pub struct OutputSide {
    net: Arc<Net>,
    sent: AtomicU64,
    dropped: AtomicI32,
    /// The host's preview output, not its program.
    preview: AtomicBool,
}

/// The network side, shared with the thread of an output that waits for the IDN Node.
#[derive(Default)]
struct Net {
    publisher: Mutex<Option<Publisher>>,
    live: Mutex<Option<Live>>,
    /// Counted up at each start and stop: what was opened for another count is let go.
    run: AtomicU64,
    /// Waiting for the IDN Node, and why.
    waiting: Mutex<Option<String>>,
}

impl Net {
    /// Ends what runs or waits; the count of what may begin now.
    fn next_run(&self) -> u64 {
        *self.waiting.lock_ok() = None;
        self.run.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn is_run(&self, run: u64) -> bool {
        self.run.load(Ordering::SeqCst) == run
    }

    /// Puts what was opened in place for the media calls, unless the output was stopped
    /// (or started again) meanwhile.
    fn put(&self, run: u64, publisher: Publisher, live: Live) -> bool {
        // (Looked at under the lock `stop` takes after counting up.)
        let mut l = self.live.lock_ok();
        if !self.is_run(run) {
            return false;
        }
        *self.waiting.lock_ok() = None;
        *self.publisher.lock_ok() = Some(publisher);
        *l = Some(live);
        true
    }
}

/// Asks `again` with growing waits until it has a network configuration (or says the
/// settings are wrong); `None` once `go_on` says no.
fn wait_for_node(
    first: Duration,
    again: impl Fn() -> Result<NetConfig, NoNet>,
    go_on: impl Fn() -> bool,
) -> Option<Result<NetConfig, String>> {
    let mut waits = Backoff::new(first, NODE_RETRY_MAX);
    loop {
        let until = Instant::now() + waits.next();
        while Instant::now() < until {
            if !go_on() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50).min(first));
        }
        match again() {
            Ok(n) => return Some(Ok(n)),
            Err(NoNet::Wrong(e)) => return Some(Err(e)),
            Err(NoNet::Waiting(_)) => {}
        }
    }
}

/// What the media calls use while the output runs.
struct Live {
    out: Arc<Output>,
    clock: ClockMap,
    sample_rate: u32,
    /// Track alignment, as OBS's own outputs do it: OBS zeroes each track at its first
    /// packet, so the standing offset between its raw audio timestamps (ahead) and its
    /// video timestamps never shows in a recording. Here the first audio block is
    /// shifted onto the first video frame and the shift kept (45 ms of audio lead beyond
    /// OBS's own without it). Audio before the first frame is dropped.
    first_video: Option<u64>,
    audio_shift: Option<i64>,
}

impl Default for OutputSide {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputSide {
    pub fn new() -> Self {
        OutputSide {
            net: Arc::default(),
            sent: AtomicU64::new(0),
            dropped: AtomicI32::new(0),
            preview: AtomicBool::new(false),
        }
    }

    /// `live`, also after a panic elsewhere left the lock poisoned.
    fn live(&self) -> MutexGuard<'_, Option<Live>> {
        self.net.live.lock_ok()
    }

    fn publisher(&self) -> MutexGuard<'_, Option<Publisher>> {
        self.net.publisher.lock_ok()
    }

    /// Whether the last start was the host's preview output ([`OutputSettings::preview`]).
    pub fn is_preview(&self) -> bool {
        self.preview.load(Ordering::Relaxed)
    }

    /// Why nothing is sent yet, while the output waits for the IDN Node
    /// ([`Started::Waiting`]).
    pub fn waiting(&self) -> Option<String> {
        self.net.waiting.lock_ok().clone()
    }

    /// Pictures sent since the start.
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Pictures not sent since the start (the network output's queue full, or a picture
    /// not in the format asked for).
    pub fn dropped(&self) -> i32 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Announces the output and makes it ready for the host's media, in `fmt`. The error
    /// is said in the log too. The host then starts handing media; if it can't, it calls
    /// [`Self::abort`].
    ///
    /// Encrypted as the settings say, or not started: a passphrase or trust directory that
    /// can't be used is an error. When they ask for the IDN Node's encryption and it
    /// doesn't answer, the output waits ([`Started::Waiting`]): the host hands its media
    /// all the same, none of it is sent, and `later` is called once, from another thread,
    /// when the output is on the network or can't be. (It isn't called when the output
    /// starts at once, or is stopped first.)
    pub fn start(
        &self,
        cfg: &OutputSettings,
        fmt: OutputFormat,
        later: impl FnOnce(Result<Arc<Output>, String>) + Send + 'static,
    ) -> Result<Started, String> {
        self.preview.store(cfg.preview, Ordering::Relaxed);
        crate::apply_threads(cfg.threads);
        let run = self.net.next_run();
        self.sent.store(0, Ordering::Relaxed);
        self.dropped.store(0, Ordering::Relaxed);
        let full_name = idn_open_protocol::discovery::full_name(
            &idn_open_protocol::discovery::hostname(),
            &cfg.name,
        );
        let ask = {
            let (net, name) = (cfg.net.clone(), full_name.clone());
            move || crate::net_config(&net, &name, idn_open_protocol::trust::DeviceRole::Output)
        };
        let failed = |e: String| {
            warn(&format!("output: {e}"));
            e
        };
        match ask() {
            Ok(n) => {
                let (publisher, live) = open(cfg, fmt, n, &full_name).map_err(failed)?;
                let out = live.out.clone();
                self.net.put(run, publisher, live);
                Ok(Started::Sending(out))
            }
            Err(NoNet::Wrong(e)) => Err(failed(e)),
            Err(NoNet::Waiting(why)) => {
                warn(&format!("output {full_name}: nothing is sent: {why}"));
                *self.net.waiting.lock_ok() = Some(why.clone());
                let (net, cfg) = (self.net.clone(), cfg.clone());
                std::thread::Builder::new()
                    .name("idn-output-wait".into())
                    .spawn(move || {
                        let go_on = || net.is_run(run);
                        let Some(got) = wait_for_node(Duration::from_secs(1), ask, go_on) else {
                            return;
                        };
                        let opened = got.and_then(|n| open(&cfg, fmt, n, &full_name));
                        let told = match opened {
                            Ok((publisher, live)) => {
                                let out = live.out.clone();
                                if !net.put(run, publisher, live) {
                                    return;
                                }
                                Ok(out)
                            }
                            Err(e) if net.is_run(run) => {
                                *net.waiting.lock_ok() = None;
                                warn(&format!("output: {e}"));
                                Err(e)
                            }
                            Err(_) => return,
                        };
                        later(told);
                    })
                    .map_err(|e| failed(e.to_string()))?;
                Ok(Started::Waiting(why))
            }
        }
    }

    /// Lets go of a started output the host couldn't begin feeding.
    pub fn abort(&self) {
        self.net.next_run();
        self.live().take();
        self.publisher().take();
    }

    /// Stops the output: media calls from here on find none; one under way holds its
    /// own reference, and the network output goes when it returns.
    pub fn stop(&self) {
        self.net.next_run();
        let live = self.live().take();
        let publisher = self.publisher().take();
        // Each part timed: a slow one is said in the log (a host's exit waited for ever
        // after this output's frame count).
        let slow = |what: &str, t: std::time::Instant| {
            if t.elapsed() >= std::time::Duration::from_secs(1) {
                warn(&format!(
                    "output stop: {what} took {:.1} s",
                    t.elapsed().as_secs_f64()
                ));
            }
        };
        let t = std::time::Instant::now();
        drop(live);
        slow("closing the network output", t);
        let t = std::time::Instant::now();
        drop(publisher);
        slow("withdrawing its announcement", t);
        info(&format!("output stopped after {} frames", self.sent()));
    }

    /// One picture from the host: I422 planes (luma `width`×`height`, chroma half as
    /// wide), each row `stride` bytes apart, stamped on the host's clock. Copied out
    /// before returning. Another format, or planes shorter than their rows say, is
    /// counted as dropped.
    pub fn video(&self, frame: &VideoFrame<'_>) {
        let (out, t) = {
            let mut live = self.live();
            let Some(l) = live.as_mut() else { return };
            l.first_video.get_or_insert(frame.timestamp_ns);
            (l.out.clone(), l.clock.map(frame.timestamp_ns))
        };
        let (w, h) = (frame.width as usize, frame.height as usize);
        if w == 0 || h == 0 {
            return;
        }
        let p = frame.planes();
        if frame.format.format != PixelFormat::I422 || p.len() < 3 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // I422: luma w×h, chroma (w/2)×h, each copied out of the host's strided rows.
        let cw = w.div_ceil(2);
        let (Some(y), Some(cb), Some(cr)) =
            (plane(&p[0], w, h), plane(&p[1], cw, h), plane(&p[2], cw, h))
        else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let r = out.send_planes(PlanarFrame {
            layout: Fourcc::Shq2,
            width: w,
            height: h,
            planes: Arc::new(vec![y, cb, cr]),
            timestamp: Some(t),
            timecode: Some(t),
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
        });
        match r {
            Ok(()) => {
                self.sent.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// One block of sound from the host, planar float at the start's sample rate, its
    /// first sample at `timestamp_ns` on the host's clock. Sound before the first picture
    /// is dropped (see `Live`).
    pub fn audio(&self, timestamp_ns: u64, channels: Vec<Vec<f32>>) {
        let (out, sample_rate, t) = {
            let mut live = self.live();
            let Some(l) = live.as_mut() else { return };
            let Some(v0) = l.first_video else { return };
            let shift = *l
                .audio_shift
                .get_or_insert_with(|| (v0 as i64 - timestamp_ns as i64) / 100);
            (
                l.out.clone(),
                l.sample_rate,
                l.clock.map(timestamp_ns) + shift,
            )
        };
        let _ = out.send_audio(
            AudioBlock::new(sample_rate, channels),
            AudioOptions {
                timecode: Some(t),
                // Stamped with the host's own time for the block's first sample, as the
                // pictures are with theirs (it was the moment of this call, which moves
                // with the host's threads: a receiver playing by time moved the sound
                // with it). Never in the future.
                timestamp: Some(t.min(idn_open_protocol::api::timestamp_now())),
                ..Default::default()
            },
        );
    }
}

impl Drop for OutputSide {
    fn drop(&mut self) {
        self.net.next_run();
        // The network output before its announcement.
        self.live().take();
        self.publisher().take();
    }
}

/// Opens the output `cfg` asks for on the network as `net` says.
fn open(
    cfg: &OutputSettings,
    fmt: OutputFormat,
    net: NetConfig,
    full_name: &str,
) -> Result<(Publisher, Live), String> {
    // NDI receivers always get SpeedHQ; the GPU encodes for IDN receivers as chosen
    // here, else as the machine's IDN Node says (known once connected, for `net`), where
    // this machine has a hardware encoder (else SpeedHQ for everyone).
    let (encoding, from_machine) =
        match idn_open_protocol::node::video::Encoding::from_name(&cfg.encoding) {
            Some(e) => (e, false),
            None => match idn_open_protocol::node::video::machine().encoding {
                Some(e) => (e, true),
                None => (idn_open_protocol::node::video::Encoding::Auto, false),
            },
        };
    // As the machine's processor and format say too (§N.13), as captures do.
    let codec =
        idn_ffmpeg::output_codec(&crate::ffmpeg(), (!from_machine).then_some(encoding), None);
    let by = if from_machine {
        " (the machine's setting)"
    } else {
        ""
    };
    let encoding_note = match &codec {
        Some(c) => format!(
            "encoding: {}{by}, GPU codecs {}",
            c.policy.name(),
            idn_open_protocol::codec::names(&c.encoder.codecs())
        ),
        None if encoding == idn_open_protocol::node::video::Encoding::Cpu => {
            format!("encoding: CPU (SpeedHQ) only{by}")
        }
        None => "encoding: CPU (SpeedHQ); no hardware encoder found".into(),
    };
    let publisher = Publisher::new(PublisherConfig {
        discovery_server: net.server,
        secure: net.secure,
        link: net.link,
        ..Default::default()
    })
    .map_err(|e| e.to_string())?;
    let out = Output::new(
        &publisher,
        OutputConfig {
            quality: cfg.quality,
            frame_rate: fmt.fps,
            codec,
            ..OutputConfig::new(&cfg.name)
        },
    )
    .map(Arc::new)
    .map_err(|e| e.to_string())?;
    info(&format!(
        "output {full_name}: {}x{} at {}/{} on port {}; {encoding_note}",
        fmt.width,
        fmt.height,
        fmt.fps.0,
        fmt.fps.1,
        out.port()
    ));
    let live = Live {
        out,
        clock: ClockMap::new(),
        sample_rate: fmt.sample_rate,
        first_video: None,
        audio_shift: None,
    };
    Ok((publisher, live))
}

/// `h` rows of `pw` bytes out of `src`, its rows `stride` apart; `None` when `src` is
/// shorter than that.
fn plane(src: &PlaneRef<'_>, pw: usize, h: usize) -> Option<Plane> {
    let stride = src.stride as usize;
    if stride < pw || src.data.len() < stride * h.saturating_sub(1) + pw {
        return None;
    }
    let data = if stride == pw {
        // Rows without padding: the plane in one copy.
        src.data[..pw * h].to_vec()
    } else {
        let mut data = Vec::with_capacity(pw * h);
        for row in 0..h {
            data.extend_from_slice(&src.data[row * stride..row * stride + pw]);
        }
        data
    };
    Some(Plane {
        width: pw,
        height: h,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the IDN Node's encryption asked for and no Node, there is no network
    /// configuration, so nothing to send with; the output's own setting, or its fields,
    /// give one. A field that can't be used is an error.
    #[test]
    fn nothing_is_unencrypted_unless_the_settings_say_so() {
        use crate::settings::NetSettings;
        let role = idn_open_protocol::trust::DeviceRole::Output;
        let ask = |net: &NetSettings, off| crate::net_config_with(net, None, off, "PC (A)", role);
        let node = NetSettings {
            use_node: true,
            ..Default::default()
        };
        assert!(matches!(ask(&node, false), Err(NoNet::Waiting(_))));
        assert!(ask(&node, true).unwrap().secure.is_none());
        let plain = NetSettings::default();
        assert!(ask(&plain, false).unwrap().secure.is_none());
        let pass = |p: &str| NetSettings {
            passphrase: Some(p.into()),
            ..node.clone()
        };
        let good = ask(&pass("a long passphrase"), false).unwrap();
        assert!(good.secure.is_some());
        assert!(matches!(ask(&pass("x"), false), Err(NoNet::Wrong(_))));
        // A trust directory that can't be made (a file in its place), one without a
        // Discovery Server and one on another machine.
        let dir = idn_common::testing::TempDir::new("kit-trust");
        let file = dir.join("file");
        std::fs::write(&file, b"").unwrap();
        let trust = |d: &str, server: Option<&str>| NetSettings {
            trust_dir: Some(d.into()),
            server: server.map(str::to_owned),
            ..Default::default()
        };
        let there = file.to_string_lossy().into_owned();
        for net in [
            trust(&there, Some("127.0.0.1:9")),
            trust(&there, None),
            trust(r"\\host\share", Some("127.0.0.1:9")),
        ] {
            assert!(matches!(ask(&net, false), Err(NoNet::Wrong(_))), "{net:?}");
        }
    }

    /// The Node is asked until it answers, and no longer than the output runs.
    #[test]
    fn an_output_waits_for_the_node_until_it_is_stopped() {
        let ms = Duration::from_millis(1);
        let tries = AtomicU64::new(0);
        let again = || match tries.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Err(NoNet::Waiting("not yet".into())),
            _ => Ok(NetConfig {
                secure: None,
                link: None,
                server: None,
            }),
        };
        assert!(matches!(wait_for_node(ms, again, || true), Some(Ok(_))));
        assert_eq!(tries.load(Ordering::Relaxed), 3);
        let net = Net::default();
        let run = net.next_run();
        *net.waiting.lock_ok() = Some("waiting".into());
        net.next_run();
        assert!(net.waiting.lock_ok().is_none());
        let never = || Err(NoNet::Waiting("not yet".into()));
        assert!(wait_for_node(ms, never, || net.is_run(run)).is_none());
    }

    /// Network paths are told from this machine's.
    #[test]
    fn network_paths_are_known() {
        for p in [
            r"\\host\share",
            "//host/share",
            r" \\?\UNC\host\share",
            r"\\.\UNC\h\s",
        ] {
            assert!(crate::is_network_path(p), "{p}");
        }
        for p in [r"C:\idn", "/var/lib/idn", r"\\?\C:\idn", "idn", ""] {
            assert!(!crate::is_network_path(p), "{p}");
        }
    }

    /// Strided rows come out packed; a plane shorter than its rows say is refused.
    #[test]
    fn planes_are_copied_out_of_strided_rows() {
        let src: Vec<u8> = (0..12).collect();
        let p = plane(
            &PlaneRef {
                data: &src,
                stride: 4,
            },
            3,
            3,
        )
        .unwrap();
        assert_eq!(p.data, [0, 1, 2, 4, 5, 6, 8, 9, 10]);
        let p = plane(
            &PlaneRef {
                data: &src[..6],
                stride: 3,
            },
            3,
            2,
        )
        .unwrap();
        assert_eq!(p.data, [0, 1, 2, 3, 4, 5]);
        assert!(
            plane(
                &PlaneRef {
                    data: &src[..10],
                    stride: 4,
                },
                3,
                3
            )
            .is_none()
        );
        assert!(
            plane(
                &PlaneRef {
                    data: &src,
                    stride: 2,
                },
                3,
                2
            )
            .is_none()
        );
    }
}
