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
pub mod events;
pub mod health;
pub mod keepup;
pub mod offsite;
pub mod player;
pub mod screen;
pub mod site;
pub mod sound;
pub mod thumb;

#[cfg(target_os = "android")]
mod android;

use idn_common::sync::LockOk as _;
use idn_display_proto::proto::{FromChild, ScreenInfo, Status, ToChild};
use idn_open_protocol::codec::Codec;
use idn_open_protocol::input::{Input, InputConfig};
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
            secure: None,
            folders: vec![cache.clone(), config.state_dir.clone()],
            surface: (config.width, config.height),
            state_dir: Some(config.state_dir.clone()),
            fingerprint: config.fingerprint.clone(),
            decode_limit,
            keepup: keepup::KeepUpSettings::default(),
        };
        #[cfg(target_os = "android")]
        let (video, player) = {
            let video = android::Video::default();
            let player = Player::start(
                pc,
                Box::new(video.clone()),
                Box::new(android::Audio::start()),
            );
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
    use crate::player::{AudioOut, VideoOut};
    use idn_open_protocol::input::CompressedVideo;

    pub struct NoVideo;
    impl VideoOut for NoVideo {
        fn frame(&mut self, _: CompressedVideo) -> std::io::Result<()> {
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
        fn block(&mut self, _: &[f32], _: u32, _: Option<i64>) {}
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

mod jni_api {
    //! `org.idn.android.IdnDisplay`'s native methods. A display is a pointer held by the
    //! Kotlin object as a `long`, made by `nativeStart` and freed by `nativeStop`. Each
    //! runs in [`guard`]: a panic can't cross into the JVM (it would end the whole app).

    use super::{Config, Display, VERSION};
    use jni::objects::{JByteArray, JClass, JObject, JString};
    use jni::sys::{jint, jlong, jstring};
    use jni::{Env, EnvUnowned};
    use std::time::Duration;

    fn throw(env: &mut Env, msg: &str) {
        let _ = env.throw_new(
            jni::jni_str!("java/lang/IllegalStateException"),
            jni::strings::JNIString::new(msg),
        );
    }

    /// `f` with a panic caught: logged, thrown to the app as an `IllegalStateException`,
    /// and `default` returned, so one failed call doesn't end the signage app mid-service.
    fn guard<'l, T>(env: &mut EnvUnowned<'l>, default: T, f: impl FnOnce(&mut Env<'l>) -> T) -> T {
        let done = env.with_env_no_catch(|env| -> jni::errors::Result<Option<T>> {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut *env))) {
                Ok(t) => Ok(Some(t)),
                Err(p) => {
                    let why = p
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    idn_open_protocol::log::log(&format!("idn-android: a call failed: {why}"));
                    throw(env, &format!("IDN display: an internal error ({why})"));
                    Ok(None)
                }
            }
        });
        match done.into_outcome() {
            jni::Outcome::Ok(Some(t)) => t,
            _ => default,
        }
    }

    fn string(env: &mut Env, s: &JString) -> Option<String> {
        if s.is_null() {
            return None;
        }
        s.try_to_string(env).ok()
    }

    fn out(env: &mut Env, s: Option<String>) -> jstring {
        match s.and_then(|s| env.new_string(s).ok()) {
            Some(j) => j.into_raw(),
            None => std::ptr::null_mut(),
        }
    }

    /// The display behind a handle.
    ///
    /// SAFETY: `h` is a handle from `nativeStart` not yet given to `nativeStop` (the
    /// Kotlin object keeps that so).
    unsafe fn display<'a>(h: jlong) -> Option<&'a Display> {
        if h == 0 {
            return None;
        }
        // SAFETY: as the function's contract says.
        Some(unsafe { &*(h as *const Display) })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeVersion<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            out(env, Some(VERSION.to_owned()))
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeStart<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        config: JString<'l>,
    ) -> jlong {
        guard(&mut env, 0, |env| {
            let Some(json) = string(env, &config) else {
                throw(env, "no config");
                return 0;
            };
            let started = serde_json::from_str::<Config>(&json)
                .map_err(|e| e.to_string())
                .and_then(|c| Display::start(c).map_err(|e| e.to_string()));
            match started {
                Ok(d) => Box::into_raw(Box::new(d)) as jlong,
                Err(e) => {
                    throw(env, &format!("IDN display: {e}"));
                    0
                }
            }
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeStop<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        guard(&mut env, (), |_| {
            if h != 0 {
                // SAFETY: a handle from `nativeStart`, given back once (the Kotlin object
                // clears its copy first).
                drop(unsafe { Box::from_raw(h as *mut Display) });
            }
        })
    }

    /// `command(name, bodyJson)`: a display service command; its answer as JSON (throws
    /// with why not).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeCommand<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        name: JString<'l>,
        body: JString<'l>,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return std::ptr::null_mut();
            };
            let (Some(name), body) = (string(env, &name), string(env, &body)) else {
                throw(env, "no command");
                return std::ptr::null_mut();
            };
            match d.command(&name, body.as_deref().unwrap_or("")) {
                Ok(v) => out(env, Some(v.to_string())),
                Err(e) => {
                    throw(env, &e);
                    std::ptr::null_mut()
                }
            }
        })
    }

    /// `join(how, value)`: `code`, `token` or `approval`.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeJoin<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        how: JString<'l>,
        value: JString<'l>,
    ) {
        guard(&mut env, (), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return;
            };
            let how = string(env, &how).unwrap_or_default();
            let value = string(env, &value).unwrap_or_default();
            if let Err(e) = d.join(&how, &value) {
                throw(env, &e.to_string());
            }
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeLeave<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        guard(&mut env, (), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return;
            };
            if let Err(e) = d.leave() {
                throw(env, &e.to_string());
            }
        })
    }

    /// `state()`: `{site, service, status}` as JSON.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeState<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return std::ptr::null_mut();
            };
            let j = serde_json::json!({
                "site": d.site_state(),
                "service": d.service_state(),
                "status": d.status(),
            });
            out(env, Some(j.to_string()))
        })
    }

    /// `queueMessage(type, payload)`: the item's id (throws with why not).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeQueueMessage<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        kind: JString<'l>,
        payload: JByteArray<'l>,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return std::ptr::null_mut();
            };
            let kind = string(env, &kind).unwrap_or_default();
            let bytes = if payload.is_null() {
                Ok(Vec::new())
            } else {
                env.convert_byte_array(&payload)
            };
            let r = match bytes {
                Ok(b) => d.queue_message(&kind, b),
                Err(e) => Err(std::io::Error::other(e.to_string())),
            };
            queued(env, r)
        })
    }

    /// `queueValues(values)`: the values as JSON; the item's id (throws with why not).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeQueueValues<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        values: JString<'l>,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return std::ptr::null_mut();
            };
            let json = string(env, &values).unwrap_or_default();
            let r = d.queue_values(&json);
            queued(env, r)
        })
    }

    /// `queueFile(name, path)`: the item's id (throws with why not).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeQueueFile<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        name: JString<'l>,
        path: JString<'l>,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return std::ptr::null_mut();
            };
            let name = string(env, &name).unwrap_or_default();
            let path = string(env, &path).unwrap_or_default();
            let r = d.queue_file(&name, &path);
            queued(env, r)
        })
    }

    /// A queued item's id for the app, or why not thrown.
    fn queued(env: &mut Env, r: std::io::Result<String>) -> jstring {
        match r {
            Ok(id) => out(env, Some(id)),
            Err(e) => {
                throw(env, &format!("IDN outbox: {e}"));
                std::ptr::null_mut()
            }
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeNextEvent<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        timeout_ms: jint,
    ) -> jstring {
        guard(&mut env, std::ptr::null_mut(), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return std::ptr::null_mut();
            };
            let ev = d.next_event(Duration::from_millis(timeout_ms.clamp(0, 10_000) as u64));
            out(env, ev)
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeThumbnail<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        id: jlong,
        width: jint,
        jpeg: JByteArray<'l>,
        error: JString<'l>,
    ) {
        guard(&mut env, (), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return;
            };
            let bytes = if jpeg.is_null() {
                None
            } else {
                env.convert_byte_array(&jpeg).ok()
            };
            let error = string(env, &error);
            d.thumbnail(id as u64, width.max(1) as u32, bytes.as_deref(), error);
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeSetSurface<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        surface: JObject<'l>,
        width: jint,
        height: jint,
    ) {
        guard(&mut env, (), |env| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return;
            };
            #[cfg(target_os = "android")]
            {
                let window = if surface.is_null() {
                    None
                } else {
                    // SAFETY: a live android.view.Surface from the app, on this thread's env.
                    unsafe {
                        ndk::native_window::NativeWindow::from_surface(
                            env.get_raw().cast(),
                            surface.as_raw().cast(),
                        )
                    }
                };
                d.video.set_window(window);
            }
            #[cfg(not(target_os = "android"))]
            let _ = (env, &surface, d);
            // (The view's size is not the screen's: the app lays the view out as `place`
            // says, larger than the screen for a wall's tile. The screen's size comes from
            // the display mode, `nativeScreenSize`.)
            let _ = (width, height);
        })
    }

    /// `resetDecodeLimit()`: the steps down the decoder took forgotten.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeResetDecodeLimit<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
    ) {
        guard(&mut env, (), |_| {
            // SAFETY: the Kotlin object's live handle.
            if let Some(d) = unsafe { display(h) } {
                d.reset_decode_limit();
            }
        })
    }

    /// `screenSize(width, height)`: the display's mode changed.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_idn_android_IdnDisplay_nativeScreenSize<'l>(
        mut env: EnvUnowned<'l>,
        _class: JClass<'l>,
        h: jlong,
        width: jint,
        height: jint,
    ) {
        guard(&mut env, (), |_| {
            // SAFETY: the Kotlin object's live handle.
            let Some(d) = (unsafe { display(h) }) else {
                return;
            };
            d.surface_size(width.max(0) as u32, height.max(0) as u32);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_the_crates() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
    }

    fn config(dir: &std::path::Path) -> Config {
        serde_json::from_value(serde_json::json!({
            "name": "Lobby left", "state_dir": dir, "codecs": ["hevc", "avc", "vp9"],
            "width": 1920, "height": 1080, "refresh_hz": 60
        }))
        .unwrap()
    }

    /// `Config`'s serde field names, as its derived `Deserialize` asks for them.
    fn config_fields() -> Vec<&'static str> {
        use serde::de::{self, Visitor};
        struct Fields(Vec<&'static str>);
        impl<'de> de::Deserializer<'de> for &mut Fields {
            type Error = de::value::Error;
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
                Err(de::Error::custom("only a struct's fields"))
            }
            fn deserialize_struct<V: Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Self::Error> {
                self.0 = fields.to_vec();
                Err(de::Error::custom("fields read"))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
                byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
                enum identifier ignored_any
            }
        }
        let mut f = Fields(Vec::new());
        let _ = Config::deserialize(&mut f);
        f.0
    }

    #[test]
    fn the_kotlin_config_sends_every_config_field_by_its_name() {
        // The keys `IdnConfig.toJson` puts, read from the Kotlin source.
        let kt = include_str!("../android/src/org/idn/android/IdnDisplay.kt");
        let body = kt
            .split("fun toJson(): String {")
            .nth(1)
            .and_then(|b| b.split("return j.toString()").next())
            .expect("IdnConfig.toJson in IdnDisplay.kt");
        let mut kotlin: Vec<&str> = body
            .split("put(\"")
            .skip(1)
            .filter_map(|p| p.split('"').next())
            .collect();
        let mut rust = config_fields();
        assert!(rust.contains(&"local_port"), "{rust:?}");
        assert!(rust.contains(&"decode_limit"), "{rust:?}");
        kotlin.sort_unstable();
        rust.sort_unstable();
        assert_eq!(kotlin, rust, "IdnConfig.toJson's keys vs Config's fields");
        // The Kotlin side leaves the port and the outbox's limit out unless the app gives
        // them: the defaults are this side's.
        assert!(body.contains("lanPort?.let"), "lan_port only when given");
        assert!(
            body.contains("outboxMaxMb?.let"),
            "outbox_max_mb only when given"
        );
        assert_eq!(
            config(std::path::Path::new("/tmp/x")).lan_port,
            idn_common::ports::DISPLAY_LAN
        );
    }

    #[test]
    fn the_outbox_limit_is_the_apps_within_its_bounds() {
        let mut c = config(std::path::Path::new("/tmp/x"));
        assert_eq!(c.outbox_max_mb, None);
        assert_eq!(c.outbox_mb().unwrap(), site::OUTBOX_MB);
        c = serde_json::from_value(serde_json::json!({
            "name": "Lobby left", "state_dir": "/tmp/x", "width": 1920, "height": 1080,
            "outbox_max_mb": 256
        }))
        .unwrap();
        assert_eq!(c.outbox_mb().unwrap(), 256);
        for (mb, ok) in [
            (16, true),
            (1024, true),
            (15, false),
            (1025, false),
            (0, false),
            (-1, false),
        ] {
            c.outbox_max_mb = Some(mb);
            assert_eq!(c.outbox_mb().is_ok(), ok, "{mb}");
        }
        let dir = std::env::temp_dir().join(format!("idn-android-outbox-{}", std::process::id()));
        let mut c = config(&dir);
        c.lan_port = 0;
        c.outbox_max_mb = Some(8);
        assert!(Display::start(c).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each native method the Kotlin class declares is exported under its name with its
    /// types, and none more. (A name that isn't found ends the app at its first call, and
    /// other types read the wrong values.)
    #[test]
    fn the_kotlin_native_methods_are_the_exports() {
        // (name, the parameters' JNI types, the result's), sorted.
        type Native = (String, Vec<String>, String);
        let jni = |t: &str| match t.trim().trim_end_matches('?') {
            "Long" => "jlong",
            "Int" => "jint",
            "String" => "JString",
            "ByteArray" => "JByteArray",
            "android.view.Surface" => "JObject",
            t => panic!("a type this test doesn't know: {t:?}"),
        };
        let mut declared: Vec<Native> =
            include_str!("../android/src/org/idn/android/IdnDisplay.kt")
                .split("external fun ")
                .skip(1)
                .map(|d| {
                    let line = d.lines().next().unwrap();
                    let (name, rest) = line.split_once('(').unwrap();
                    let (params, result) = rest.split_once(')').unwrap();
                    let params = params
                        .split(',')
                        .filter_map(|p| p.split_once(':'))
                        .map(|(_, t)| jni(t).to_owned())
                        .collect();
                    let result = match result.trim().strip_prefix(':').map(jni) {
                        // (A string given back is a raw reference.)
                        Some("JString") => "jstring",
                        Some(t) => t,
                        None => "",
                    };
                    (name.to_owned(), params, result.to_owned())
                })
                .collect();
        // (Without the tests: their own words aren't exports.)
        let rust = include_str!("lib.rs").split("mod tests {").next().unwrap();
        let mut exported: Vec<Native> = rust
            .split("Java_org_idn_android_IdnDisplay_")
            .skip(1)
            .map(|d| {
                // `NAME<'l>(`, its parameters (the first two are the call's own), `)`, and
                // its result before `{`.
                let (name, rest) = d.split_once("<'l>(").unwrap();
                let (params, after) = rest.split_once(')').unwrap();
                let params = params
                    .split(',')
                    .filter_map(|p| p.split_once(':'))
                    .map(|(_, t)| t.trim().trim_end_matches("<'l>").to_owned())
                    .skip(2)
                    .collect();
                let result = after.split('{').next().unwrap().trim();
                let result = result.trim_start_matches("->").trim();
                (name.to_owned(), params, result.to_owned())
            })
            .collect();
        declared.sort();
        exported.sort();
        assert!(!declared.is_empty());
        assert_eq!(declared, exported);
    }

    /// The Kotlin side refuses a payload over the link's limit before it is copied across.
    #[test]
    fn the_kotlin_payload_limit_is_the_links() {
        let kt = include_str!("../android/src/org/idn/android/IdnDisplay.kt");
        assert!(
            kt.contains("MAX_PAYLOAD = 16 shl 20"),
            "IdnDisplay.MAX_PAYLOAD"
        );
        assert_eq!(idn_link::wire::MAX_PAYLOAD, 16 << 20);
    }

    #[test]
    fn the_config_names_the_receiver_and_its_codecs() {
        let c = config(std::path::Path::new("/tmp/x"));
        assert_eq!(c.receiver_name(), "LOBBY-LEFT (Display)");
        assert_eq!(c.codecs(), [Codec::Hevc, Codec::H264]);
        // Automatic unless the app says.
        assert_eq!(c.decode_limit, "auto");
    }

    #[test]
    fn a_decode_limit_the_display_does_not_take_is_refused() {
        let dir = std::env::temp_dir().join(format!("idn-android-limit-{}", std::process::id()));
        let mut c = config(&dir);
        c.lan_port = 0;
        c.decode_limit = "4k".into();
        assert!(Display::start(c).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_display_takes_service_commands_and_reports_its_status() {
        let dir = std::env::temp_dir().join(format!("idn-android-{}", std::process::id()));
        let mut c = config(&dir);
        // (A port of its own, so tests running at once don't meet.)
        c.lan_port = 0;
        let d = Display::start(c).unwrap();
        // The service's one screen (listed as the service starts): identify starts it,
        // and the app hears it.
        let mut r = d.command("identify", r#"{"screen": 1, "seconds": 3}"#);
        for _ in 0..40 {
            if r.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            r = d.command("identify", r#"{"screen": 1, "seconds": 3}"#);
        }
        r.unwrap();
        assert!(d.command("fireworks", "{}").is_err());
        assert!(
            d.command("settings", r#"{"screen": 1, "audio": {"volume_db": 40}}"#)
                .is_err(),
            "settings are checked"
        );
        let mut seen = Vec::new();
        for _ in 0..80 {
            if let Some(e) = d.next_event(Duration::from_millis(100)) {
                seen.push(e);
            }
            if d.status().is_some() && seen.iter().any(|e| e.contains(r#""t":"identify""#)) {
                break;
            }
        }
        assert!(d.status().is_some(), "{seen:?}");
        assert!(
            seen.iter().any(|e| e.contains(r#""t":"identify""#)),
            "{seen:?}"
        );
        let st = d.service_state();
        assert_eq!(st["screens"][0]["name"], "HDMI", "{st}");
        assert_eq!(d.site_state()["trust"]["state"], "none");
        assert!(d.join("magic", "").is_err());
        // The app's own items: queued with no site, each with its id.
        assert_eq!(
            d.queue_message("lobby.visitor", b"{}".to_vec())
                .unwrap()
                .len(),
            32
        );
        assert!(d.queue_values("[]").is_err());
        assert!(d.queue_file("note.txt", "note.txt").is_err());
        drop(d);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
