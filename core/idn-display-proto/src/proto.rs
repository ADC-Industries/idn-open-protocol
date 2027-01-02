//! The display service and its screens (idn-display.md §D.8): a screen's settings, and the
//! messages between the service and the `idn-display --commands` process it runs for each
//! screen, one JSON object a line on the process's standard input and output. The
//! process's standard input closing ends it (as `--parent-pipe`).

use crate::view::View;
use idn_sound::delay::{NetWait, too_short_ms};
use serde::{Deserialize, Serialize};

/// A screen's sound.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Audio {
    /// The sound card to play the feed's sound on (`""` or `"default"`: the system's); left
    /// out or null: no sound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The feed's channels (from 0) on the card's first outputs, in order (at most 8).
    #[serde(default = "two")]
    pub channels: Vec<u16>,
    /// Its level, in dB (−60 to +12).
    #[serde(default)]
    pub volume_db: f64,
    #[serde(default)]
    pub mute: bool,
    /// On a wall, the pictures of every screen of its group wait until this screen's sound
    /// can be heard at its picture's moment (a card with a large buffer needs longer than
    /// the pictures do; about 20 ms more is usual). Off (the default), the sound comes that
    /// much late. `stats.sync.sound_adds_ms` says how much it is, on or off. Sound on the
    /// site clock only; Android displays ignore it.
    #[serde(default)]
    pub hold_pictures: bool,
    /// The most the sound makes them wait, in ms (5 to 200).
    #[serde(default = "sixty")]
    pub hold_max_ms: u32,
    /// How long the feed's sound and pictures are waited for on the network: `auto` (the
    /// default), as long as the arrivals have shown to be needed; `ceiling`, the same but no
    /// longer than `net_wait_ms`; `fixed`, exactly `net_wait_ms`, never more or less. Sound
    /// that comes later is missing, a picture is shown late. In a wall the wall's delay
    /// is the least there is.
    #[serde(default = "auto")]
    pub net_wait: String,
    /// The figure for `net_wait` `ceiling` and `fixed`, in ms (0 to 1000).
    #[serde(default = "usual_wait")]
    pub net_wait_ms: u32,
}

fn auto() -> String {
    NetWait::Auto.name().to_owned()
}

fn usual_wait() -> u32 {
    NetWait::USUAL_MS
}

fn sixty() -> u32 {
    60
}

fn two() -> Vec<u16> {
    vec![0, 1]
}

impl Default for Audio {
    fn default() -> Self {
        Audio {
            device: None,
            channels: two(),
            volume_db: 0.0,
            mute: false,
            hold_pictures: false,
            hold_max_ms: sixty(),
            net_wait: auto(),
            net_wait_ms: usual_wait(),
        }
    }
}

impl Audio {
    /// The gain the samples are multiplied by.
    pub fn gain(&self) -> f32 {
        if self.mute {
            0.0
        } else {
            10f64.powf(self.volume_db.clamp(-60.0, 12.0) / 20.0) as f32
        }
    }

    /// How long the network is waited for, as the sound engine takes it.
    pub fn network_wait(&self) -> NetWait {
        NetWait::of(&self.net_wait, self.net_wait_ms).unwrap_or_default()
    }

    pub fn check(&self) -> Result<(), String> {
        NetWait::of(&self.net_wait, self.net_wait_ms).map_err(|e| format!("audio: {e}"))?;
        if self.channels.len() > 8 || self.channels.iter().any(|&c| c >= 64) {
            return Err("audio: channels, at most 8, each 0 to 63".into());
        }
        if !(-60.0..=12.0).contains(&self.volume_db) || self.volume_db.is_nan() {
            return Err("audio: volume_db −60 to +12".into());
        }
        if self
            .device
            .as_ref()
            .is_some_and(|d| d.chars().count() > 256)
        {
            return Err("audio: device name too long".into());
        }
        if !(5..=200).contains(&self.hold_max_ms) {
            return Err("audio: hold_max_ms 5 to 200".into());
        }
        Ok(())
    }
}

/// What a screen shows once its feed has been gone `after_s`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Show {
    /// The last picture, held.
    Last,
    /// The logo (`logo`, else the site's: `logo.png` or `logo.jpg` in the machine's media
    /// folder, else the service's state folder; none: black).
    #[default]
    Logo,
    Black,
    /// The pictures of a folder in turn (`slideshow`, each `slide_s`).
    Slideshow,
}

/// What a screen does when its feed goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Fallback {
    /// The last picture held this long (seconds, 0 to 3600) first.
    #[serde(default = "five")]
    pub after_s: f64,
    #[serde(default)]
    pub show: Show,
    /// A PNG or JPEG in the machine's media folder or the service's state folder; empty:
    /// the site's logo.
    #[serde(default)]
    pub logo: String,
    /// A folder of PNG and JPEG pictures, in the media folder or the state folder.
    #[serde(default)]
    pub slideshow: String,
    /// Each slide's time, in seconds (1 to 3600).
    #[serde(default = "eight")]
    pub slide_s: u32,
    /// Attempts to reach the feed again before giving up (the fallback then stays until
    /// the feed is set again); 0: never give up.
    #[serde(default)]
    pub reconnect_cap: u32,
}

fn five() -> f64 {
    5.0
}

fn eight() -> u32 {
    8
}

impl Default for Fallback {
    fn default() -> Self {
        Fallback {
            after_s: five(),
            show: Show::Logo,
            logo: String::new(),
            slideshow: String::new(),
            slide_s: eight(),
            reconnect_cap: 0,
        }
    }
}

impl Fallback {
    pub fn check(&self) -> Result<(), String> {
        if !(0.0..=3600.0).contains(&self.after_s) || self.after_s.is_nan() {
            return Err("fallback: after_s 0 to 3600".into());
        }
        if !(1..=3600).contains(&self.slide_s) {
            return Err("fallback: slide_s 1 to 3600".into());
        }
        if self.show == Show::Slideshow && self.slideshow.trim().is_empty() {
            return Err("fallback: a slideshow needs its folder (slideshow)".into());
        }
        Ok(())
    }
}

/// One screen's settings: where the picture goes, its sound, what it does when the feed
/// goes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Settings {
    #[serde(flatten)]
    pub view: View,
    #[serde(default)]
    pub audio: Audio,
    #[serde(default)]
    pub fallback: Fallback,
    /// The screen's mode (size and refresh) while it shows a feed, one of its `modes`;
    /// none: as the desktop has it. Set by taking the screen whole (exclusive
    /// fullscreen): Windows, X11 and macOS; a Wayland desktop keeps its own mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ScreenMode>,
    /// What the screen shows with no feed: the desktop (default), or its fallback (the
    /// logo or the slideshow), so a screen is never the desktop.
    #[serde(default)]
    pub idle: Idle,
    /// The HDMI-CEC adapter the screen's TV is reached by (the `tv` command and status):
    /// empty for the one on the screen's connector (or the machine's only one, with one
    /// screen), `off`, or a device (`/dev/cec0`, Linux).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cec: String,
    /// The most an Android display's decoder is asked to take ([`DecodeLimit`]): `auto`
    /// (stepped down when the device can't keep up), `none`, or a fixed limit such as
    /// `2160p30` or `1080p60`; empty: the app's own choice. Desktop displays ignore it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decode_limit: String,
    /// Its refreshes in step with the site clock ([`Genlock`]).
    #[serde(default)]
    pub genlock: Genlock,
}

/// Whether a screen's refreshes are put in step with the site clock.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GenlockMode {
    /// Where the screen can and there is a site clock.
    #[default]
    Auto,
    Off,
}

/// A screen's refreshes in step with the site clock, so that all such screens of a site
/// refresh at the same moments (a wall without a line between two screens). Only a screen
/// driven directly (Linux with no desktop) that has variable refresh; the state's
/// `stats.genlock` says whether it is, or why not. Android displays ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Genlock {
    #[serde(default)]
    pub lock: GenlockMode,
    /// This screen refreshes so much later than the site's moments, in ms (−50 to 50; less
    /// than 0: sooner, for one that takes longer than its neighbours to show a picture).
    #[serde(default)]
    pub offset_ms: f64,
    /// The most a refresh period may differ from the site's on the way there, in parts per
    /// million (100 to 5000).
    #[serde(default = "two_thousand")]
    pub most_ppm: u32,
    /// The slowest the screen can refresh, in Hz (24 to 240): the lower end of its variable
    /// refresh range.
    #[serde(default = "forty_eight")]
    pub min_hz: f64,
}

fn two_thousand() -> u32 {
    2000
}

fn forty_eight() -> f64 {
    48.0
}

impl Default for Genlock {
    fn default() -> Self {
        Genlock {
            lock: GenlockMode::Auto,
            offset_ms: 0.0,
            most_ppm: two_thousand(),
            min_hz: forty_eight(),
        }
    }
}

impl Genlock {
    pub fn check(&self) -> Result<(), String> {
        if !(-50.0..=50.0).contains(&self.offset_ms) {
            return Err("genlock: offset_ms −50 to 50".into());
        }
        if !(100..=5000).contains(&self.most_ppm) {
            return Err("genlock: most_ppm 100 to 5000".into());
        }
        if !(24.0..=240.0).contains(&self.min_hz) {
            return Err("genlock: min_hz 24 to 240".into());
        }
        Ok(())
    }
}

/// What a screen with no feed shows.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Idle {
    #[default]
    Desktop,
    Fallback,
}

/// A screen mode: its size and refresh.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScreenMode {
    pub width: u32,
    pub height: u32,
    /// Refresh, Hz (the nearest the screen offers is taken).
    #[serde(default)]
    pub refresh_hz: f64,
}

impl Settings {
    pub fn check(&self) -> Result<(), String> {
        crate::view::check(&self.view)?;
        self.audio.check()?;
        self.genlock.check()?;
        if let Some(m) = &self.mode
            && (!(64..=16384).contains(&m.width)
                || !(64..=16384).contains(&m.height)
                || !(0.0..=1000.0).contains(&m.refresh_hz))
        {
            return Err("mode: width and height 64 to 16384, refresh_hz 0 to 1000".into());
        }
        if !cec_setting_ok(&self.cec) {
            return Err("cec: empty (this screen's own), off, or a device (/dev/cec0)".into());
        }
        if !self.decode_limit.is_empty() && DecodeLimit::parse(&self.decode_limit).is_none() {
            return Err(
                "decode_limit: empty (the app's), auto, none, or a limit (2160p30, 1080p60)".into(),
            );
        }
        self.fallback.check()
    }
}

/// A screen's `cec` setting is one taken: empty, `off`, or `/dev/cecN`.
pub fn cec_setting_ok(s: &str) -> bool {
    match s.strip_prefix("/dev/cec") {
        Some(n) => !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()),
        None => s.is_empty() || s == "off",
    }
}

/// How much a display's decoder is asked to take (an Android display's `decode_limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeLimit {
    /// No more than the screen's size; a lower limit, step by step, when the device
    /// can't keep up.
    Auto,
    /// No more than the screen's size, whatever the device does.
    Unlimited,
    /// No more than the screen's size and this limit.
    At(PictureLimit),
}

impl DecodeLimit {
    /// `auto`, `none`, or a limit (`2160p30`); anything else: `None`.
    pub fn parse(s: &str) -> Option<DecodeLimit> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(DecodeLimit::Auto),
            "none" => Some(DecodeLimit::Unlimited),
            l => PictureLimit::parse(l).map(DecodeLimit::At),
        }
    }
}

impl std::fmt::Display for DecodeLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeLimit::Auto => f.write_str("auto"),
            DecodeLimit::Unlimited => f.write_str("none"),
            DecodeLimit::At(l) => write!(f, "{l}"),
        }
    }
}

/// A picture height and a picture rate not to go above (`2160p30`: 2160 lines, 30
/// pictures a second).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PictureLimit {
    pub height: u32,
    pub fps: u32,
}

impl PictureLimit {
    /// The heights and rates taken.
    pub const HEIGHTS: std::ops::RangeInclusive<u32> = 144..=8640;
    pub const RATES: std::ops::RangeInclusive<u32> = 1..=240;

    pub const fn new(height: u32, fps: u32) -> PictureLimit {
        PictureLimit { height, fps }
    }

    /// `<height>p<rate>` (`2160p30`, `1080p60`), within [`Self::HEIGHTS`] and
    /// [`Self::RATES`].
    pub fn parse(s: &str) -> Option<PictureLimit> {
        let (h, r) = s
            .trim()
            .to_ascii_lowercase()
            .split_once('p')
            .map(|(h, r)| (h.parse::<u32>().ok(), r.parse::<u32>().ok()))?;
        let (height, fps) = (h?, r?);
        (Self::HEIGHTS.contains(&height) && Self::RATES.contains(&fps))
            .then_some(PictureLimit { height, fps })
    }
}

impl std::fmt::Display for PictureLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}p{}", self.height, self.fps)
    }
}

/// To a screen's process.
// (One message at a time, sent as a line of JSON: the settings' size costs nothing.)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ToChild {
    /// Show this source (`HOST (name)`, a routing source, or `address:port`); empty:
    /// nothing (black). The picture shown stays until the new feed's first one.
    Feed { source: String },
    /// The settings, the fallback's files as full paths (checked by the service).
    Settings { settings: Settings },
    /// The screen's number and name, large, for `seconds`.
    Identify { lines: Vec<String>, seconds: f64 },
    /// What the screen shows, `width` pixels wide, as a JPEG.
    Thumbnail { id: u64, width: u32 },
    /// A test pattern on the whole screen (bars, a ramp, the edges and the centre) instead
    /// of what it shows, or off.
    TestPattern { on: bool },
}

/// The screen as the process found it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ScreenInfo {
    /// As the desktop names it (`DP-2`, `\\.\DISPLAY1`).
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Its refresh rate in Hz (0: not known).
    pub refresh_hz: f64,
    /// Its place on the desktop.
    pub x: i32,
    pub y: i32,
    /// The modes it offers (largest first; empty: not known).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<ScreenMode>,
}

/// What a screen is doing.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// No feed set.
    #[default]
    Idle,
    /// Reaching a new feed (the picture before it held).
    Connecting,
    /// The feed's pictures on the screen.
    Playing,
    /// The feed's pictures come, but there is nothing to show them on: an Android app in
    /// the background (its Surface gone). Its sound plays on.
    Hidden,
    /// The feed gone, being reached again, the last picture held (for `after_s`).
    Lost,
    /// The fallback on the screen (`reason` says why).
    Fallback,
}

/// What is on the screen.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Showing {
    #[default]
    Black,
    /// The feed.
    Feed,
    /// The feed's last picture, held.
    Last,
    Logo,
    Slideshow,
    /// The test pattern (`test_pattern`).
    TestPattern,
}

/// The receiver's figures.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Stats {
    /// Received, over the last second or so, in kbit/s.
    pub bitrate_kbps: f64,
    /// Pictures received, and shown on the screen.
    pub received: u64,
    pub shown: u64,
    /// Pictures dropped (the screen didn't take them in time) and skipped as late
    /// (a newer one had come), since the feed was set.
    pub dropped: u64,
    pub late: u64,
    /// Pictures arriving a second, now.
    pub fps: f64,
    /// `gpu` (SpeedHQ reconstructed on the GPU, or a picture handed over on it) or `cpu`.
    pub decode: String,
    /// The feed's picture size, and the screen's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_size: Option<[u32; 2]>,
    pub screen_size: [u32; 2],
    /// The feed's frame rate as it says it, if it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    /// How the pictures come: `squic`, `quic`, `tcp`, `udp`, `multicast`, `machine`, ….
    pub transport: String,
    /// The session is encrypted (and by site trust).
    pub encrypted: bool,
    pub site_trust: bool,
    /// Where the feed's name was found: `site` (the Discovery Server's list) or
    /// `local_network` (mDNS; in a site, as the list doesn't have it: it gets none of the
    /// site's encryption). Left out until it was found and for a feed given by address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_by: Option<String>,
    /// Times the feed was reached again after being lost.
    pub reconnects: u64,
    /// Pictures that failed to decode, since the feed was set.
    #[serde(default)]
    pub decode_errors: u64,
    /// Video-wall presentation in step (`sync/1`): its group, delay and late frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncStats>,
    /// The feed's sound on the screen's sound card, while it plays (§D.8.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<SoundStats>,
    /// The sound card the feed's sound is set to play on (§D.8.7), when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_card: Option<SoundCardStats>,
    /// How a wall's pictures meet their moments (§D.8.7), while the feed is synced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pictures: Option<PictureStats>,
    /// How long pictures wait for their moment, off a wall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits: Option<WaitStats>,
    /// How old the pictures are as they are shown, while any are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<AgeStats>,
    /// Which clock picture and sound go by now: `site`, `held` (the site's as last heard,
    /// while the machine's IDN Node looks for it or is gone), `own` (this machine's, as its
    /// Node gives it) or `none` (no clock from a Node: this machine's steady one).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub clock_in_use: String,
    /// For how long it has been held, in seconds, while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_held_s: Option<u64>,
    /// The limit an Android display's decoder is asked to take now, where it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_limit: Option<DecodeLimitStats>,
    /// The screen's refreshes against the site clock; left out by Android displays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genlock: Option<GenlockStats>,
}

/// How far a screen's refreshes are in step with the site clock ([`Genlock`]).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GenlockState {
    /// Switched off.
    #[default]
    Off,
    /// Not possible on this screen, or for this feed at this mode.
    Unable,
    /// For a feed, or a site clock.
    Waiting,
    /// Steered, and on its way.
    Pulling,
    /// Its refreshes are at the site's moments.
    Locked,
    /// Steered, with the site clock gone or just stepped: run on at the last rate.
    Holding,
}

/// A screen's refreshes against the site clock.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GenlockStats {
    pub state: GenlockState,
    /// `state` is `locked`.
    pub locked: bool,
    /// Why it isn't locked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// The rate it is held at, or (not steered) its mode's, which the two figures after it
    /// are measured against, in Hz (0: not known).
    pub hz: f64,
    /// How much faster than that by the site clock it refreshes, in parts per million, and how
    /// long after the site's moments, in ms (less than 0: before them). Left out until
    /// measured, which is while a feed is shown by time and there is a site clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_ppm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_ms: Option<f64>,
    /// For how long it has been locked, or not, in seconds.
    pub for_s: f64,
}

/// The limit a display's decoder is asked to take, and why (an Android display's
/// `decode_limit`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DecodeLimitStats {
    /// The limit (`2160p30`), or `none` (no more than the screen's size).
    pub limit: String,
    /// `auto` (as the device keeps up), `set` (the app's), `site` (the screen's setting)
    /// or `none` (no limit asked for).
    pub why: String,
    /// When it was taken, seconds since 1970.
    pub since: u64,
}

/// How a synced feed's pictures are put on the screen (§D.8.7), since the feed was set.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PictureStats {
    /// Shown by time: each at the refresh nearest its moment (a screen driven directly);
    /// else at the first refresh after it is handed over, as before.
    pub by_time: bool,
    /// The screen's refresh period as measured from its refreshes, ms (0 until measured).
    pub refresh_ms: f64,
    /// Pictures whose refresh came more than about half a refresh (9/16) before their moment,
    /// within that of it, and more than that after it.
    pub early: u64,
    pub on_time: u64,
    pub late: u64,
    /// Pictures never shown: a newer one was due by the same refresh, or three more
    /// were waiting.
    pub skipped: u64,
    /// Refreshes that showed the picture before again: a source of a lower rate than the
    /// screen's (59.94 on 60: one every 16.7 s; 30 on 60: every second one), or one that came
    /// late.
    #[serde(default)]
    pub repeated: u64,
    /// The mean and the worst distance from a picture's moment to its refresh, ms
    /// (negative: before it).
    pub mean_ms: f64,
    pub worst_ms: f64,
}

/// How long a feed's pictures wait on the screen for their moment, so that they are seen
/// with their sound. With a longer wait asked for than there is room for, each is shown as
/// late as there is, before its sound.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WaitStats {
    /// How long they are to wait, and how long they can, ms.
    pub asked_ms: f64,
    pub possible_ms: f64,
    /// Pictures shown before their moment for want of room, since the feed was set.
    pub early: u64,
    /// How often the network brought no picture for a while and then all of them at once, and
    /// for how long at the most, ms: no wait is made for that. Left out while never.
    #[serde(default, skip_serializing_if = "none")]
    pub dead_moments: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longest_dead_ms: Option<f64>,
}

/// How old a feed's pictures are as they are shown, over the last second: up to the refresh
/// they are drawn for where the screen's refreshes are read, else up to their being drawn
/// (the screen itself shows them at the refresh after).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgeStats {
    /// Since the source stamped them, the mean and the oldest, ms: the whole way. Only from a
    /// source stamping by the clock this machine goes by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_worst_ms: Option<f64>,
    /// Since they came to this machine: decoding, and the wait for their moment.
    pub here_ms: f64,
    pub here_worst_ms: f64,
}

/// The sound card a screen plays its feed's sound on (§D.8.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SoundCardStats {
    /// As it was set (`default`: the machine's default card).
    pub device: String,
    pub state: SoundCardState,
    /// Why it isn't open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Whether a screen's sound card plays. One that doesn't is tried again, less and less
/// often, while the feed is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SoundCardState {
    /// Open.
    Open,
    /// It stopped taking sound (unplugged, taken by another program).
    Lost,
    /// It couldn't be opened (not there yet, in use).
    Missing,
}

/// How a screen plays its feed's sound (§D.8.7).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SoundStats {
    /// The delay it is played at, from the moment it was taken at its source to the moment it
    /// is heard, ms (on a wall the group's delay, so the sound is heard at its picture's
    /// moment).
    pub latency_ms: u32,
    /// What of that is waited for the network, and what would be by itself
    /// (`audio.net_wait` `auto`), ms.
    #[serde(default)]
    pub net_ms: f64,
    #[serde(default)]
    pub net_learned_ms: f64,
    /// Where `audio.net_wait` is set to less than the network needs, so that sound will be
    /// missing: what is waited and what it needs, ms. Left out while it is enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_set_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_needs_ms: Option<f64>,
    /// Samples that were not there at their moment since the source began: they came too
    /// late or never, and were covered.
    #[serde(default)]
    pub missing_samples: u64,
    /// How long after its pictures the sound is heard, ms (less than 0: before them), as
    /// far as this screen knows. Left out while it plays no sound or places no pictures
    /// (games).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_pictures_ms: Option<f64>,
    /// That has been far off for a while: the problem `sound_apart`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub apart: bool,
    /// Its sound arrives, but for some seconds all of it was missing when it was due, so
    /// nothing is heard: the problem `sound_not_heard`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_heard: bool,
    /// Gaps in what was played that were no fault of the source's or the network's, since the
    /// card was opened: how often its buffer ran empty (this program or the machine stood
    /// still for a moment), and how often for so long that it was begun anew. Left out while
    /// there were none.
    #[serde(default, skip_serializing_if = "none")]
    pub card_faults: u64,
    #[serde(default, skip_serializing_if = "none")]
    pub card_stalls: u64,
    /// For how long the card played nothing because of that or because this machine's clock
    /// became another, ms, with its first calls after it (a twentieth of a second), which only
    /// tell the time. These samples are not among `missing_samples`. Left out while never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_silent_ms: Option<f64>,
    /// How often a delay that had become too long was left at once (after such a gap, or
    /// with its pictures), what was due meanwhile being left out. Left out while never.
    #[serde(default, skip_serializing_if = "none")]
    pub falls_at_once: u64,
    /// How often the network brought nothing for a while and then all of it at once, and for
    /// how long at the most, ms: what that held up is missing, and no delay is made for it.
    /// Left out while never.
    #[serde(default, skip_serializing_if = "none")]
    pub dead_moments: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longest_dead_ms: Option<f64>,
}

/// Whether a count is left out of the status.
fn none(count: &u64) -> bool {
    *count == 0
}

impl SoundStats {
    /// Of a delay of `played_ns` and, for the network, what is waited and what would be by
    /// itself, all in nanoseconds.
    pub fn of(played_ns: i64, network_ns: Option<(i64, i64)>, missing_samples: u64) -> Self {
        let ms = |ns: i64| (ns as f64 / 10_000.0).round() / 100.0;
        let (net, learned) = network_ns.unwrap_or_default();
        let short = too_short_ms(net, learned);
        SoundStats {
            latency_ms: (played_ns.max(0) as f64 / 1e6).round() as u32,
            net_ms: ms(net),
            net_learned_ms: ms(learned),
            wait_set_ms: short.map(|s| s.0),
            wait_needs_ms: short.map(|s| s.1),
            missing_samples,
            off_pictures_ms: None,
            apart: false,
            not_heard: false,
            card_faults: 0,
            card_stalls: 0,
            card_silent_ms: None,
            falls_at_once: 0,
            dead_moments: 0,
            longest_dead_ms: None,
        }
    }

    /// With how often its network was dead for a moment, and the longest time it was, ms.
    pub fn dead_for(mut self, moments: u64, longest_ms: f64) -> Self {
        self.dead_moments = moments;
        self.longest_dead_ms = (moments > 0).then_some(longest_ms);
        self
    }

    /// With what went wrong at the card: how often it ran empty, how often it stood still for
    /// so long that it was begun anew, and how often a delay too long was left at once.
    pub fn at_the_card(mut self, faults: u64, stalls: u64, falls: u64) -> Self {
        (self.card_faults, self.card_stalls, self.falls_at_once) = (faults, stalls, falls);
        self
    }

    /// With for how long the card played nothing because its end began anew, ms.
    pub fn silent_for(mut self, ms: f64) -> Self {
        // (To a tenth.)
        self.card_silent_ms = (ms > 0.0).then(|| (ms * 10.0).round() / 10.0);
        self
    }

    /// With how long after its pictures it is heard, in nanoseconds, and whether that has
    /// been too far for too long. `None`: not known.
    pub fn beside_pictures(mut self, off: Option<(i64, bool)>) -> Self {
        // (To a tenth.)
        self.off_pictures_ms = off.map(|(ns, _)| (ns as f64 / 1e5).round() / 10.0);
        self.apart = off.is_some_and(|(_, too_far)| too_far);
        self
    }

    /// With whether nothing of it is heard though it arrives.
    pub fn unheard(mut self, not_heard: bool) -> Self {
        self.not_heard = not_heard;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SyncStats {
    pub group: String,
    pub mode: String,
    pub delay_ms: f64,
    /// What this screen needs of the group's delay by itself, ms. A delay that stays above what
    /// every screen of the group needs is one that is on its way down. Left out with a delay
    /// set by hand, and until it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub need_ms: Option<f64>,
    pub late: u64,
    /// This screen's sound makes the group's pictures wait (`audio.hold_pictures`).
    #[serde(default)]
    pub hold_pictures: bool,
    /// How much longer than its pictures this screen's sound needs, ms, at most
    /// `audio.hold_max_ms`: what the group's delay may grow by with `hold_pictures`. Left out
    /// while it plays no sound by time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound_adds_ms: Option<f64>,
    /// The source names this machine's site clock, but its clock is this far off, ms (more
    /// than 0: behind; less: ahead), so it isn't believed: its pictures and sound are
    /// presented by its clock as measured. Left out while it is believed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_clock_off_ms: Option<f64>,
    /// With `source_clock_off_ms`: its clock looks right again, and is watched for a while
    /// before it is believed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_clock_looks_right: bool,
}

/// A screen's status, as its process reports it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Status {
    pub state: State,
    pub showing: Showing,
    /// Why it lost the feed or shows the fallback.
    #[serde(default)]
    pub reason: String,
    /// The source a routing source sent this screen to (§1.8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_to: Option<String>,
    /// Attempts to reach the feed again since it was lost.
    #[serde(default)]
    pub attempts: u64,
    /// The reconnect cap was reached: no more attempts until the feed is set again.
    #[serde(default)]
    pub gave_up: bool,
    /// Seconds in this state.
    #[serde(default)]
    pub for_s: f64,
    #[serde(default)]
    pub stats: Stats,
}

/// From a screen's process.
// (One message at a time over a pipe, never stored in bulk: the size difference costs
// nothing worth a box.)
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum FromChild {
    /// The window is up on this screen, drawn by this GPU.
    Ready {
        screen: ScreenInfo,
        adapter: String,
    },
    Status {
        status: Status,
    },
    /// A thumbnail asked for: the JPEG in base64, or why not.
    Thumbnail {
        id: u64,
        #[serde(default)]
        jpeg: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_have_their_defaults_and_round_trip() {
        // The defaults: the last picture held, then the logo after 5 s; reconnecting
        // for ever.
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.fallback.after_s, 5.0);
        assert_eq!(s.fallback.show, Show::Logo);
        assert_eq!(s.fallback.reconnect_cap, 0);
        assert_eq!(s.audio.channels, [0, 1]);
        assert_eq!(s.audio.device, None);
        assert!(s.check().is_ok());
        let j = serde_json::json!({"rotation": 90, "overscan": 2.5, "fit": "fill",
            "audio": {"device": "", "channels": [2, 3], "volume_db": -6.0},
            "fallback": {"after_s": 2, "show": "black", "reconnect_cap": 10},
            "wall": {"rows": 2, "cols": 2, "row": 0, "col": 1,
                     "bezel_mm": {"h": 8, "v": 8}, "screen_mm": {"w": 1210, "h": 680}}});
        let s: Settings = serde_json::from_value(j).unwrap();
        assert_eq!(s.view.rotation, 90);
        assert_eq!(s.view.wall.as_ref().unwrap().col, 1);
        assert!(s.check().is_ok());
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert!((s.audio.gain() - 0.501).abs() < 0.01);
        // A wall's pictures wait for no sound unless asked, and then 60 ms at most.
        assert_eq!((s.audio.hold_pictures, s.audio.hold_max_ms), (false, 60));
        // Refused.
        let bad = |j: serde_json::Value| {
            serde_json::from_value::<Settings>(j).map_or(true, |s| s.check().is_err())
        };
        assert!(bad(serde_json::json!({"audio": {"volume_db": 20}})));
        assert!(bad(serde_json::json!({"audio": {"channels": [64]}})));
        for (ms, refused) in [(4, true), (5, false), (200, false), (201, true)] {
            let j = serde_json::json!({"audio": {"hold_pictures": true, "hold_max_ms": ms}});
            assert_eq!(bad(j), refused, "{ms}");
        }
        assert!(bad(serde_json::json!({"fallback": {"after_s": -1}})));
        assert!(bad(serde_json::json!({"fallback": {"show": "slideshow"}})));
        assert!(bad(serde_json::json!({"fallback": {"show": "fireworks"}})));
        assert!(bad(serde_json::json!({"fit": "zoom"})));
        // The TV's adapter: empty, off or a device only.
        for c in ["/dev/sda", "/dev/cec", "/dev/cec0x", "auto", "/dev/cec1234"] {
            assert!(bad(serde_json::json!({ "cec": c })), "{c}");
        }
        for c in ["", "off", "/dev/cec0", "/dev/cec12"] {
            assert!(!bad(serde_json::json!({ "cec": c })), "{c}");
        }
        // The lock to the site clock: on where it can be, within its limits.
        assert_eq!(s.genlock, Genlock::default());
        assert_eq!(s.genlock.lock, GenlockMode::Auto);
        for g in [
            serde_json::json!({"lock": "on"}),
            serde_json::json!({"offset_ms": 51}),
            serde_json::json!({"most_ppm": 99}),
            serde_json::json!({"min_hz": 10}),
        ] {
            assert!(bad(serde_json::json!({ "genlock": g })), "{g}");
        }
        assert!(!bad(
            serde_json::json!({"genlock": {"lock": "off", "offset_ms": -1.5}})
        ));
        // An Android display's decode limit: empty, auto, none, or a limit.
        for d in ["4k", "2160", "p30", "2160p", "2160p0", "100p30", "2160p30x"] {
            assert!(bad(serde_json::json!({ "decode_limit": d })), "{d}");
        }
        for d in ["", "auto", "none", "2160p30", "1080p60", "720P50"] {
            assert!(!bad(serde_json::json!({ "decode_limit": d })), "{d}");
        }
    }

    #[test]
    fn decode_limits_read_and_say_themselves() {
        assert_eq!(DecodeLimit::parse("auto"), Some(DecodeLimit::Auto));
        assert_eq!(DecodeLimit::parse(" None "), Some(DecodeLimit::Unlimited));
        let l = DecodeLimit::parse("2160p30").unwrap();
        assert_eq!(l, DecodeLimit::At(PictureLimit::new(2160, 30)));
        for s in ["auto", "none", "2160p30", "1080p60"] {
            assert_eq!(DecodeLimit::parse(s).unwrap().to_string(), s);
        }
        assert_eq!(DecodeLimit::parse("2160p30p"), None);
        assert_eq!(DecodeLimit::parse(""), None);
        let quiet = serde_json::to_value(Stats::default()).unwrap();
        assert!(quiet.get("decode_limit").is_none());
    }

    #[test]
    fn messages_are_one_line_of_json_each() {
        let m = ToChild::Feed {
            source: "BOOTH (Program)".into(),
        };
        let line = serde_json::to_string(&m).unwrap();
        assert!(!line.contains('\n'));
        assert_eq!(
            line, r#"{"t":"feed","source":"BOOTH (Program)"}"#,
            "the process's protocol"
        );
        let back: ToChild = serde_json::from_str(&line).unwrap();
        assert_eq!(back, m);
        let st = FromChild::Status {
            status: Status {
                state: State::Lost,
                attempts: 3,
                ..Default::default()
            },
        };
        let back: FromChild = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back, st);
    }

    /// Settings from before the wait for the network was one have the automatic one; a mode
    /// or a figure that is none is refused.
    #[test]
    fn the_wait_for_the_network_is_a_mode_and_a_figure() {
        let audio = |j| serde_json::from_value::<Audio>(j).unwrap();
        let before = audio(serde_json::json!({}));
        assert_eq!(before, Audio::default());
        assert_eq!(before.network_wait(), NetWait::Auto);
        let fixed = audio(serde_json::json!({"net_wait": "fixed", "net_wait_ms": 12}));
        assert_eq!(fixed.check(), Ok(()));
        assert_eq!(fixed.network_wait(), NetWait::Fixed(12_000_000));
        for wrong in [
            serde_json::json!({"net_wait": "never"}),
            serde_json::json!({"net_wait": "ceiling", "net_wait_ms": 1001}),
        ] {
            assert!(audio(wrong).check().is_err());
        }
    }

    #[test]
    fn the_sound_is_reported_only_while_it_plays() {
        let quiet = serde_json::to_value(Stats::default()).unwrap();
        assert!(quiet.get("sound").is_none());
        // Nor a sound card where none is set.
        assert!(quiet.get("sound_card").is_none());
        // Nor which clock is gone by where it isn't said.
        assert!(quiet.get("clock_in_use").is_none() && quiet.get("clock_held_s").is_none());
        // Nor a wall's pictures off a wall.
        assert!(quiet.get("pictures").is_none());
        // Nor refreshes nobody measures.
        assert!(quiet.get("genlock").is_none());
        let playing = Stats {
            sound: Some(SoundStats::of(
                120_000_000,
                Some((20_000_000, 34_567_000)),
                5,
            )),
            ..Default::default()
        };
        let j = serde_json::to_value(&playing).unwrap();
        assert_eq!(
            j["sound"],
            serde_json::json!({"latency_ms": 120, "net_ms": 20.0, "net_learned_ms": 34.57,
                "wait_set_ms": 20.0, "wait_needs_ms": 34.6, "missing_samples": 5})
        );
        // What went wrong at the card is said once something did.
        let gaps = SoundStats::of(0, None, 0).at_the_card(3, 0, 2);
        let j_gaps = serde_json::to_value(&gaps).unwrap();
        assert_eq!(j_gaps["card_faults"], 3);
        assert_eq!(j_gaps["falls_at_once"], 2);
        assert!(j_gaps.get("card_stalls").is_none());
        assert!(j_gaps.get("card_silent_ms").is_none());
        assert_eq!(serde_json::from_value::<SoundStats>(j_gaps).unwrap(), gaps);
        // For how long it was silent, when its end began anew.
        let silent = SoundStats::of(0, None, 0).silent_for(0.0);
        assert_eq!(silent.card_silent_ms, None);
        let silent = serde_json::to_value(silent.silent_for(172.04)).unwrap();
        assert_eq!(silent["card_silent_ms"], 172.0);
        // And a network's dead moments once there was one.
        let dead = SoundStats::of(0, None, 0).dead_for(2, 701.5);
        let j_dead = serde_json::to_value(&dead).unwrap();
        assert_eq!(j_dead["dead_moments"], 2);
        assert_eq!(j_dead["longest_dead_ms"], 701.5);
        assert_eq!(serde_json::from_value::<SoundStats>(j_dead).unwrap(), dead);
        // As long as it needs is waited: nothing is said of it.
        let enough = SoundStats::of(120_000_000, Some((20_000_000, 20_000_000)), 0);
        let j_enough = serde_json::to_value(&enough).unwrap();
        assert!(j_enough.get("wait_set_ms").is_none());
        assert!(j_enough.get("wait_needs_ms").is_none());
        let back: Stats = serde_json::from_value(j).unwrap();
        assert_eq!(back, playing);
        // How far it is from its pictures, where that is known; that it is far only then.
        let sound = playing.sound.clone().unwrap();
        let near = serde_json::to_value(sound.clone().beside_pictures(Some((-1_260_000, false))));
        let near = near.unwrap();
        assert_eq!(near["off_pictures_ms"], -1.3);
        assert!(near.get("apart").is_none());
        assert!(near.get("not_heard").is_none());
        let silent = serde_json::to_value(sound.clone().unheard(true)).unwrap();
        assert_eq!(silent["not_heard"], true);
        let far = sound.beside_pictures(Some((1_023_600_000, true)));
        let far = serde_json::to_value(far).unwrap();
        assert_eq!(
            (&far["off_pictures_ms"], &far["apart"]),
            (&serde_json::json!(1023.6), &serde_json::json!(true))
        );
        let late = Stats {
            sound_card: Some(SoundCardStats {
                device: "HDMI".into(),
                state: SoundCardState::Missing,
                error: Some("no such device".into()),
            }),
            ..Default::default()
        };
        let j = serde_json::to_value(&late).unwrap();
        assert_eq!(
            j["sound_card"],
            serde_json::json!({"device": "HDMI", "state": "missing", "error": "no such device"})
        );
        let back: Stats = serde_json::from_value(j).unwrap();
        assert_eq!(back, late);
    }
}
