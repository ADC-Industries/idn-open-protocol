//! IDN display on Android: the device is a display service with one screen
//! (idn-display.md §D.8). It receives an IDN source, decodes H.264/HEVC in hardware
//! straight to the Surface the app hands it, plays the sound on the device's output, and
//! takes the screen protocol's commands (feed, settings, identify, thumbnail). An application
//! drives it through the Kotlin API `org.idn.android.IdnDisplay`, which
//! calls into this library through JNI.
//!
//! The app draws its own cards (not connected, identify, the logo): the library tells it
//! when ([`screen::AppEvent`]; every event the app hears: [`events`]). Nothing is decoded
//! on the CPU.

pub mod clock;
pub mod decode_queue;
pub mod engine;
pub mod events;
pub mod health;
mod jni;
pub mod keepup;
pub mod offsite;
pub mod player;
pub mod screen;
pub mod site;
pub mod thumb;

#[cfg(target_os = "android")]
mod android;

use idn_common::sync::LockOk as _;
use idn_display_proto::proto::{FromChild, ScreenInfo, Status, ToChild};
use idn_open_protocol::codec::Codec;
use idn_open_protocol::input::{Input, InputConfig, MdnsFallback};
use idn_open_protocol::xml::Element;
use player::{Out, Player, PlayerConfig};
use serde::Deserialize;
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// This library's version, as the Kotlin side reports it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What the app starts the display with (`IdnDisplay.start`), as JSON.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// The device's name on the site (`Lobby left`).
    pub name: String,
    /// The library's own folder (keys, settings), in the app's private storage.
    pub state_dir: PathBuf,
    /// The media cache (files sent to the device; the fallback's logo and slides).
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// The codecs the app found hardware decoders for (MediaCodecList), preferred first:
    /// `hevc`, `h264`. Left out: probed here.
    #[serde(default)]
    pub codecs: Option<Vec<String>>,
    /// The site's Discovery Server (`host:port`), if the app knows it.
    #[serde(default)]
    pub discovery_server: Option<String>,
    /// The screen's size in pixels and refresh.
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub refresh_hz: f64,
    /// The display API's port on the network (HTTPS, site tokens of engine `display`,
    /// once the device is in a site).
    #[serde(default = "lan_port")]
    pub lan_port: u16,
    /// Also the open API on this device's loopback (any app on the device could use it):
    /// off unless set.
    #[serde(default)]
    pub local_port: Option<u16>,
    /// The most the decoder is asked to take: `auto` (stepped down when the device can't
    /// keep up), `none`, or a limit (`2160p30`, `1080p60`). The screen's `decode_limit`
    /// setting, when the site sets one, wins.
    #[serde(default = "decode_limit")]
    pub decode_limit: String,
    /// The system build (`Build.FINGERPRINT`): an update forgets the steps the decoders
    /// took.
    #[serde(default)]
    pub fingerprint: String,
    /// The outbox's limit in MB, [`site::OUTBOX_MIN_MB`] to [`site::OUTBOX_MAX_MB`];
    /// left out: [`site::OUTBOX_MB`].
    #[serde(default)]
    pub outbox_max_mb: Option<i64>,
    /// How long the screen itself takes to show a picture it is given, in ms (0 to 500),
    /// which Android doesn't tell: picture and sound are lined up with it counted in. Left
    /// out: as `IDN_DISPLAY_SCREEN_MS` says (0).
    #[serde(default)]
    pub screen_ms: Option<f64>,
    /// Whether a source whose name the site's Discovery Server doesn't have is looked for on
    /// the local network (mDNS) as well
    /// ([`idn_open_protocol::input::InputConfig::mdns_fallback`]). Left out: as
    /// `IDN_MDNS_FALLBACK` says (on).
    #[serde(default)]
    pub mdns_fallback: Option<bool>,
}

fn lan_port() -> u16 {
    idn_common::ports::DISPLAY_LAN
}

fn decode_limit() -> String {
    "auto".into()
}

impl Config {
    fn codecs(&self) -> Vec<Codec> {
        match &self.codecs {
            Some(list) => list
                .iter()
                .filter_map(|c| match c.trim().to_ascii_lowercase().as_str() {
                    "hevc" | "h265" | "video/hevc" => Some(Codec::Hevc),
                    "h264" | "avc" | "video/avc" => Some(Codec::H264),
                    _ => None,
                })
                .collect(),
            None => probe_codecs(),
        }
    }

    /// The outbox's limit in MB: the app's, within its bounds, else the default.
    fn outbox_mb(&self) -> io::Result<u64> {
        let (min, max) = (site::OUTBOX_MIN_MB, site::OUTBOX_MAX_MB);
        match self.outbox_max_mb {
            None => Ok(site::OUTBOX_MB),
            Some(mb) if (min as i64..=max as i64).contains(&mb) => Ok(mb as u64),
            Some(mb) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("outbox_max_mb: {min} to {max} (MB), not {mb}"),
            )),
        }
    }

    /// How picture and sound are kept together ([`engine`]).
    fn together(&self) -> idn_sound::together::Settings {
        let screen_ms = self.screen_ms.or_else(|| {
            idn_common::switches::value("IDN_DISPLAY_SCREEN_MS")?
                .trim()
                .parse()
                .ok()
        });
        engine::settings(self.refresh_hz, screen_ms)
    }

    /// Whether names the site doesn't have are looked for on the local network too.
    fn mdns_fallback(&self) -> MdnsFallback {
        self.mdns_fallback
            .map(MdnsFallback::new)
            .unwrap_or_default()
    }

    /// This receiver's name as sources see it: the device's name in capitals, `(Display)`.
    fn receiver_name(&self) -> String {
        let host: String = self
            .name
            .trim()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect();
        let host = if host.is_empty() { "ANDROID" } else { &host };
        idn_open_protocol::discovery::full_name(host, "Display")
    }
}

#[cfg(target_os = "android")]
fn probe_codecs() -> Vec<Codec> {
    android::probe_codecs()
}

#[cfg(not(target_os = "android"))]
fn probe_codecs() -> Vec<Codec> {
    Vec::new()
}

/// The player's output, shared out: the app's events (for Kotlin), the screen messages
/// the display service reads (its one screen's "process"), the latest status.
struct Hub {
    player: Player,
    screen: ScreenInfo,
    app: Mutex<VecDeque<String>>,
    app_ready: Condvar,
    child: Mutex<VecDeque<FromChild>>,
    status: Mutex<Option<Status>>,
}

/// Screen messages kept for the service at most (it reads them every few hundred ms).
const MAX_CHILD: usize = 64;
/// App events kept at most (an app not reading loses the oldest).
const MAX_APP: usize = 256;

impl Hub {
    fn to_app(&self, j: String) {
        let mut q = self.app.lock_ok();
        if q.len() >= MAX_APP {
            q.pop_front();
        }
        q.push_back(j);
        self.app_ready.notify_one();
    }

    fn to_child(&self, m: FromChild) {
        let mut q = self.child.lock_ok();
        if q.len() >= MAX_CHILD {
            q.pop_front();
        }
        q.push_back(m);
    }
}

/// The display service's one screen: the player, in the app.
struct Driver(Arc<Hub>);

impl idn_display_service::Driver for Driver {
    fn list(&self) -> Result<Vec<ScreenInfo>, String> {
        Ok(vec![self.0.screen.clone()])
    }

    fn start(&self, _: &ScreenInfo) -> Result<Box<dyn idn_display_service::ChildLink>, String> {
        self.0.child.lock_ok().clear();
        Ok(Box::new(Child {
            hub: self.0.clone(),
            ready: false,
        }))
    }
}

struct Child {
    hub: Arc<Hub>,
    ready: bool,
}

impl idn_display_service::ChildLink for Child {
    fn send(&mut self, m: &ToChild) -> Result<(), String> {
        self.hub.player.send(m.clone());
        Ok(())
    }

    fn recv(&mut self) -> Vec<FromChild> {
        let mut out = Vec::new();
        if !self.ready {
            self.ready = true;
            out.push(FromChild::Ready {
                screen: self.hub.screen.clone(),
                adapter: "MediaCodec".into(),
            });
        }
        out.extend(self.hub.child.lock_ok().drain(..));
        out
    }

    fn ended(&mut self) -> Option<String> {
        None
    }
}

impl Drop for Child {
    /// The service let the screen go (no feed): nothing on it.
    fn drop(&mut self) {
        self.hub.player.send(ToChild::Feed {
            source: String::new(),
        });
    }
}

/// A running display: the player and its Surface, the site agent, the display service
/// (its API on the network once the device is in a site).
pub struct Display {
    pub config: Config,
    hub: Arc<Hub>,
    #[cfg(target_os = "android")]
    video: android::Video,
    site: Arc<site::Site>,
    service: Arc<idn_display_service::Service>,
    /// Stops the display API's servers (they hold the service).
    api: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    pump: Option<std::thread::JoinHandle<()>>,
    _tender: std::thread::JoinHandle<()>,
}

impl Display {
    pub fn start(config: Config) -> io::Result<Display> {
        if config.name.trim().is_empty() || config.name.chars().count() > 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "name: 1 to 64 characters",
            ));
        }
        let Some(decode_limit) = idn_display_proto::proto::DecodeLimit::parse(&config.decode_limit)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "decode_limit: auto, none, or a limit (2160p30, 1080p60)",
            ));
        };
        let outbox_mb = config.outbox_mb()?;
        std::fs::create_dir_all(&config.state_dir)?;
        let cache = config
            .cache_dir
            .clone()
            .unwrap_or_else(|| config.state_dir.join("media"));
        std::fs::create_dir_all(&cache)?;
        let pc = PlayerConfig {
            receiver_name: config.receiver_name(),
            codecs: config.codecs(),
            discovery_server: config.discovery_server.clone(),
            mdns_fallback: config.mdns_fallback(),
            secure: None,
            folders: vec![cache.clone(), config.state_dir.clone()],
            surface: (config.width, config.height),
            state_dir: Some(config.state_dir.clone()),
            fingerprint: config.fingerprint.clone(),
            decode_limit,
            keepup: keepup::KeepUpSettings::default(),
            together: config.together(),
        };
        #[cfg(target_os = "android")]
        let (video, player) = {
            let video = android::Video::default();
            let audio = Box::new(android::Audio::start());
            let player = Player::start(pc, Box::new(video.clone()), audio);
            (video, player)
        };
        #[cfg(not(target_os = "android"))]
        let player = Player::start(pc, Box::new(host::NoVideo), Box::new(host::NoAudio));
        let hub = Arc::new(Hub {
            player,
            screen: ScreenInfo {
                name: "HDMI".into(),
                width: config.width,
                height: config.height,
                refresh_hz: config.refresh_hz,
                ..Default::default()
            },
            app: Mutex::new(VecDeque::new()),
            app_ready: Condvar::new(),
            child: Mutex::new(VecDeque::new()),
            status: Mutex::new(None),
        });
        let h = hub.clone();
        let site = site::Site::start(
            &config.state_dir.join("site"),
            config.name.trim(),
            Some(cache.clone()),
            config.discovery_server.clone(),
            outbox_mb,
            Box::new(move || {
                let s = h.status.lock_ok().clone()?;
                Some(
                    Element::new("display")
                        .with_attr("state", serde_json::to_value(s.state).ok()?.as_str()?)
                        .with_attr("showing", serde_json::to_value(s.showing).ok()?.as_str()?)
                        .with_attr("fps", &s.stats.fps.to_string())
                        .with_attr("dropped", &s.stats.dropped.to_string()),
                )
            }),
        )?;
        // Off-site, the feed comes over the device's link (the gateway's `site.media`).
        let offsite = offsite::Offsite::new(site.link().clone());
        hub.player.offsite(Some(offsite.clone()));
        let w = Arc::downgrade(&site);
        let w2 = w.clone();
        let tokens = idn_web::TokenCheck::builder("display")
            .membership(move || w.upgrade()?.enrollment())
            .keys(move || w2.upgrade()?.link_keys())
            .build();
        let service = idn_display_service::Service::new(
            &config.state_dir.join("display"),
            Some(cache),
            Box::new(Driver(hub.clone())),
            Some(tokens),
        );
        // The display's API through the Site Manager too, over the link (from off-site):
        // the same tokens as on the network port.
        let svc = service.clone();
        if let Err(e) = site.serve_api("display.api", Arc::new(move |r| svc.handle_lan(r))) {
            site.stop();
            hub.player.stop();
            return Err(e);
        }
        let tender = service.start();
        // The network port only with a trust connection on this network (off site, with
        // the link's keys alone, the API is reached through the Site Manager).
        let wl = Arc::downgrade(&site);
        let api = match idn_display_service::api::serve_when(
            &service,
            config.local_port,
            Some(config.lan_port),
            move || wl.upgrade().is_some_and(|s| s.on_lan()),
        ) {
            Ok(a) => a,
            Err(e) => {
                service.stop();
                site.stop();
                hub.player.stop();
                return Err(e);
            }
        };
        // The player's output shared out; the site's membership handed to the player
        // (encryption and site trust for the feed) as it comes and goes.
        let stop = Arc::new(AtomicBool::new(false));
        let (h, st, ws) = (hub.clone(), stop.clone(), Arc::downgrade(&site));
        let off = offsite;
        let pump = std::thread::Builder::new()
            .name("idn-display-hub".into())
            .spawn(move || {
                let mut member: Option<Arc<idn_open_protocol::trust::Enrollment>> = None;
                // The slot's certificates for direct paths, off site.
                let mut files: Option<Arc<idn_open_protocol::trust::Enrollment>> = None;
                while !st.load(Ordering::Relaxed) {
                    let now = ws.upgrade().and_then(|s| s.enrollment());
                    if now.as_ref().map(Arc::as_ptr) != member.as_ref().map(Arc::as_ptr) {
                        h.player.secure(now.clone().map(secure_with));
                        member = now;
                    }
                    off.set_on_lan(ws.upgrade().is_some_and(|s| s.on_lan()));
                    let f = ws.upgrade().and_then(|s| s.files_member());
                    if f.as_ref().map(Arc::as_ptr) != files.as_ref().map(Arc::as_ptr) {
                        off.set_member(f.clone().map(secure_with));
                        files = f;
                    }
                    match h.player.next(Duration::from_millis(200)) {
                        Some(Out::App(e)) => {
                            if let Ok(j) = serde_json::to_string(&e) {
                                h.to_app(j);
                            }
                        }
                        Some(Out::Screen(FromChild::Status { status })) => {
                            h.to_app(events::status_event(&status).to_string());
                            *h.status.lock_ok() = Some(status.clone());
                            h.to_child(FromChild::Status { status });
                        }
                        Some(Out::Screen(m)) => h.to_child(m),
                        None => {}
                    }
                }
            });
        let pump = match pump {
            Ok(p) => p,
            Err(e) => {
                api.store(true, Ordering::Relaxed);
                service.stop();
                site.stop();
                hub.player.stop();
                return Err(e);
            }
        };
        Ok(Display {
            config,
            hub,
            #[cfg(target_os = "android")]
            video,
            site,
            service,
            api,
            stop,
            pump: Some(pump),
            _tender: tender,
        })
    }

    /// A display service command (`feed`, `settings`, `identify`, `label`,
    /// `test_pattern` …, idn-display.md §D.8.3) with its JSON body, as the app: the same
    /// commands the API takes from the network. Its answer, or why not.
    pub fn command(&self, name: &str, body: &str) -> Result<serde_json::Value, String> {
        let body: serde_json::Value = if body.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(body).map_err(|e| e.to_string())?
        };
        self.service
            .command_by(name, &body, "app")
            .map_err(String::from)
    }

    /// The display service's state (its screens, feeds, settings and status).
    pub fn service_state(&self) -> serde_json::Value {
        self.service.state()
    }

    /// The next event for the app as JSON, waiting at most `timeout`: the site's
    /// (`{"t": "site", …}`: joining, trust, files), the app's (`show`, `identify`,
    /// `place`, `thumbnail_wanted`) and the screen's `status`.
    pub fn next_event(&self, timeout: Duration) -> Option<String> {
        if let Some(e) = self.site.next_event() {
            return Some(e.to_string());
        }
        let mut q = self.hub.app.lock_ok();
        if q.is_empty() {
            q = self
                .hub
                .app_ready
                .wait_timeout(q, timeout)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        q.pop_front()
    }

    /// The screen's latest status.
    pub fn status(&self) -> Option<Status> {
        self.hub.status.lock_ok().clone()
    }

    /// The app's answer to a thumbnail asked for: the JPEG, or why not. Where the app
    /// couldn't read the screen back, the feed's latest keyframe is decoded instead.
    pub fn thumbnail(&self, id: u64, width: u32, jpeg: Option<&[u8]>, error: Option<String>) {
        #[cfg(target_os = "android")]
        let own;
        #[cfg(target_os = "android")]
        let (jpeg, error) = match jpeg {
            Some(j) => (Some(j), error),
            None => match self.video.snapshot(width) {
                Ok(j) => {
                    own = j;
                    (Some(&own[..]), None)
                }
                Err(e) => (None, Some(format!("{}; {e}", error.unwrap_or_default()))),
            },
        };
        #[cfg(not(target_os = "android"))]
        let _ = width;
        self.hub.to_child(FromChild::Thumbnail {
            id,
            jpeg: jpeg
                .map(|j| data_encoding::BASE64.encode(j))
                .unwrap_or_default(),
            error: if jpeg.is_some() {
                None
            } else {
                Some(error.unwrap_or_else(|| "no picture".into()))
            },
        });
    }

    /// The screen's size changed (a new display mode).
    pub fn surface_size(&self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.hub.player.surface((width, height));
        }
    }

    /// Forgets the steps down the decoder took (`auto`): the sender is asked for the
    /// screen's size again.
    pub fn reset_decode_limit(&self) {
        self.hub.player.reset_decode_limit();
    }

    /// Joins a site: `code` (a pairing code, on the LAN), `token` (`IDNJ1-…`), or
    /// `approval` (asks; an administrator approves).
    pub fn join(&self, how: &str, value: &str) -> io::Result<()> {
        match how {
            "code" => self.site.join_code(value),
            "token" => self.site.join_token(value),
            "approval" => self.site.join_approval(),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "join: code, token or approval",
            )),
        }
    }

    pub fn leave(&self) -> io::Result<()> {
        self.site.leave()
    }

    /// Where the device stands with its site.
    pub fn site_state(&self) -> serde_json::Value {
        self.site.state()
    }

    /// Queues the app's message of type `kind` in the device's outbox: its id (hex) once
    /// it is on disk. Sent when the device is in a site and its link is up.
    pub fn queue_message(&self, kind: &str, payload: Vec<u8>) -> io::Result<String> {
        self.site.queue_message(kind, payload)
    }

    /// Queues the app's values, JSON as [`site::app_values`] takes them: their id (hex).
    pub fn queue_values(&self, json: &str) -> io::Result<String> {
        self.site.queue_values(&site::app_values(json)?)
    }

    /// Queues the file at `path` (a full path), named `name`: its id (hex). Blocks while
    /// it is copied.
    pub fn queue_file(&self, name: &str, path: &str) -> io::Result<String> {
        self.site.queue_file(name, std::path::Path::new(path))
    }
}

impl Drop for Display {
    /// Everything stops: the API's servers (their ports freed), the service, the site's
    /// link and trust connection, the feed and its decoder and sound.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.api.store(true, Ordering::Relaxed);
        self.service.stop();
        self.site.stop();
        if let Some(p) = self.pump.take() {
            let _ = p.join();
        }
        self.hub.player.stop();
    }
}

/// Encryption and site trust for the feed with the device's membership (as a Node's
/// programs have it).
fn secure_with(
    e: Arc<idn_open_protocol::trust::Enrollment>,
) -> idn_open_protocol::secure::SecureConfig {
    idn_open_protocol::secure::SecureConfig {
        key: None,
        site: Some(e),
        require: false,
        sticky: idn_open_protocol::secure::StickyStore::in_memory(),
        input_scope: None,
    }
}

#[cfg(not(target_os = "android"))]
mod host {
    //! Off Android (the workspace's tests): no decoder, no sound.
    use crate::decode_queue::When;
    use crate::player::{AudioOut, VideoOut};
    use idn_audio::timed::TimedIn;
    use idn_open_protocol::input::CompressedVideo;

    pub struct NoVideo;
    impl VideoOut for NoVideo {
        fn frame(&mut self, _: CompressedVideo, _: When) -> std::io::Result<()> {
            Ok(())
        }
        fn poll(&mut self) -> Option<((u32, u32), u16)> {
            None
        }
        fn rotate(&mut self, _: u16) {}
        fn reset(&mut self) {}
        fn counts(&self) -> (u64, u64, u64) {
            (0, 0, 0)
        }
    }

    pub struct NoAudio;
    impl AudioOut for NoAudio {
        fn open(&mut self) -> Option<TimedIn> {
            None
        }
        fn stop(&mut self) {}
    }
}

/// Opens an input for `source` and closes it again: whether the receive path starts on
/// this device.
pub fn probe(source: &str) -> io::Result<()> {
    let input = Input::open(InputConfig::new(source))?;
    drop(input);
    Ok(())
}

#[cfg(test)]
mod tests;
