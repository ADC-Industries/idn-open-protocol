//! The display service (idn-display.md §D.8): one per machine, a screen wall's foundation
//! (the UI is the client's). It keeps each screen's feed and settings (by the screen's
//! name, in `screens.json`), starts each screen given a feed through its [`Driver`] (the
//! desktop's runs an `idn-display --commands` process for each, started again if it
//! stops; the Android display runs its one screen in the app), tells it what to show, and
//! serves the API: the state, typed commands, thumbnails, the push channel with typed
//! events, the audit. On this machine the API is open; on the network (HTTPS) it takes
//! the site's tokens for the engine `display` only.

pub mod api;
mod run;
mod state;
mod tv;
mod typed;

use state::event_words;
#[cfg(test)]
use state::size_and_drop_problems;
use state::transitions;

/// Whether `path` is a picture the screens show (by its extension): a slideshow's slides.
pub fn is_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg"))
}

pub use tv::{NO_CEC, TV_EVERY, TV_STEPS_MOST, TvAsk, TvAt, TvAudio, TvPower, TvSeen, TvView};
pub use typed::{Command, ScreenRef, TvMuteAsk, TvPowerAsk, TvToggle, TvVolumeAsk};

use idn_common::sync::LockOk as _;
use idn_display_proto::proto::{
    FromChild, Idle, ScreenInfo, Settings, Show, State, Status, ToChild,
};
use idn_web::audit::Audit;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A screen's saved settings, when their files were looked for, and what they resolved to.
type Resolved = (Settings, Instant, Settings);

/// A thumbnail as it came back: when, and the JPEG or why not.
type Thumb = (Instant, Result<Vec<u8>, String>);

/// The screens' saved feeds and settings.
pub const FILE: &str = "screens.json";
/// How often the screens are listed again (a screen plugged in or out).
const LIST_EVERY: Duration = Duration::from_secs(10);
/// With no screens listed (or the listing failing), the wait before listing again grows
/// from [`LIST_EVERY`] to this; back to [`LIST_EVERY`] once screens are listed.
const LIST_EVERY_MOST: Duration = Duration::from_secs(30);
/// A screen's process that stopped is started again after this; while it keeps stopping
/// before its window is up, the wait grows to [`RESTART_AFTER_MOST`].
const RESTART_AFTER: Duration = Duration::from_secs(3);
const RESTART_AFTER_MOST: Duration = Duration::from_secs(60);
/// Typed events kept for the push channels.
const EVENTS_KEPT: usize = 256;
/// The service's own settings (the network API on or off).
pub const SERVICE_FILE: &str = "service.json";
/// How long a screen has to answer a thumbnail (a device may decode a keyframe for it).
const THUMBNAIL_WAIT: Duration = Duration::from_secs(5);
/// The least time between two thumbnails asked of one screen's process (each is a GPU
/// readback and a JPEG on the thread that draws the feed); one asked sooner, or while one
/// is still out, gets the last thumbnail, or [`THUMBNAIL_BUSY`].
const THUMBNAIL_EVERY: Duration = Duration::from_secs(1);
/// The answer to a thumbnail over the limit with none kept yet.
pub const THUMBNAIL_BUSY: &str = "the screen is busy with a thumbnail; try again in a second";
/// How often the sound cards are listed again.
const CARDS_EVERY: Duration = Duration::from_secs(60);
/// The window dropped pictures are counted over, and how many in it make a problem.
const DROP_WINDOW: Duration = Duration::from_secs(60);
const DROPS_A_PROBLEM: u64 = 60;
/// How long a screen's settings stay resolved (each path checked on the disk, the logo
/// looked for) while they don't change: a file come or gone is seen after this (
/// resolved at every look, ten times a second, under the lock).
const RESOLVE_EVERY: Duration = Duration::from_secs(2);

/// Starts and lists the screens' processes (the real one runs `idn-display`; the tests'
/// is in memory).
pub trait Driver: Send + Sync {
    /// The machine's screens, in the desktop's order.
    fn list(&self) -> Result<Vec<ScreenInfo>, String>;
    /// Starts the process for `screen`.
    fn start(&self, screen: &ScreenInfo) -> Result<Box<dyn ChildLink>, String>;
    /// The machine's sound cards that play (`{name, id, default, channels}`); `None`: not
    /// listed here.
    fn sound_cards(&self) -> Option<Vec<Value>> {
        None
    }
    /// Asks a screen's TV over HDMI-CEC (§D.8.11) on, to this input, or to standby;
    /// `None`: no HDMI-CEC on this machine.
    fn tv(&self, _at: &TvAt, _ask: TvAsk) -> Option<Result<(), String>> {
        None
    }
    /// A screen's TV's volume `steps` up (or down), the remote's key (§D.8.12); `None`: no
    /// HDMI-CEC on this machine.
    fn tv_volume(&self, _at: &TvAt, _up: bool, _steps: u32) -> Option<Result<(), String>> {
        None
    }
    /// A screen's TV muted, unmuted, or (`None`) its mute changed over; `None`: no
    /// HDMI-CEC on this machine.
    fn tv_mute(&self, _at: &TvAt, _muted: Option<bool>) -> Option<Result<(), String>> {
        None
    }
    /// A screen's TV's power and sound as it says them; `None`: no HDMI-CEC for this screen
    /// (none on the machine, or none on its connector).
    fn tv_seen(&self, _at: &TvAt) -> Option<TvSeen> {
        None
    }
}

/// One screen's process.
pub trait ChildLink: Send {
    fn send(&mut self, m: &ToChild) -> Result<(), String>;
    /// What it said since last asked.
    fn recv(&mut self) -> Vec<FromChild>;
    /// Whether it has ended, and why (its last words).
    fn ended(&mut self) -> Option<String>;
}

/// A screen's saved feed and settings.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub feed: String,
    #[serde(default)]
    pub settings: Settings,
    /// The screen's name for people (`Stage left`); empty: its own name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Who set the feed (as the audit says them), and when (seconds since 1970).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub feed_by: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub feed_at: u64,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// A screen's running process.
struct Running {
    link: Box<dyn ChildLink>,
    /// What it was last sent: the feed, the settings (files resolved).
    sent_feed: Option<String>,
    sent_settings: Option<Settings>,
    /// The saved settings last resolved.
    resolved: Option<Resolved>,
    /// Its screen and GPU once its window is up.
    ready: Option<(ScreenInfo, String)>,
    status: Option<Status>,
    /// The test pattern as last sent.
    sent_test: bool,
    /// Its dropped-picture counter over the last minute: (when, the count).
    drops: VecDeque<(Instant, u64)>,
    /// The last thumbnail asked of it: its id and when; `None` once answered.
    thumb_out: Option<(u64, Instant)>,
    /// When it was last asked for a thumbnail, and the last good one it sent.
    thumb_at: Option<Instant>,
    thumb_last: Option<Vec<u8>>,
}

impl Running {
    /// Whether a new thumbnail may be asked of it at `now`: none still out (an unanswered
    /// one counts until [`THUMBNAIL_WAIT`]) and [`THUMBNAIL_EVERY`] since the last.
    fn may_thumb(&self, now: Instant) -> bool {
        let out = self
            .thumb_out
            .is_some_and(|(_, t)| now.duration_since(t) < THUMBNAIL_WAIT);
        let soon = self
            .thumb_at
            .is_some_and(|t| now.duration_since(t) < THUMBNAIL_EVERY);
        !out && !soon
    }
}

struct Inner {
    screens: Vec<ScreenInfo>,
    listed_at: Option<Instant>,
    /// The wait before the next listing: [`LIST_EVERY`] while screens are listed, growing
    /// while none are (no desktop, the listing failing).
    list_waits: idn_common::backoff::Backoff,
    list_error: Option<String>,
    saved: BTreeMap<String, Saved>,
    running: BTreeMap<String, Running>,
    /// A screen's last status kept after its process ended (and why it ended).
    last: BTreeMap<String, Status>,
    failed: BTreeMap<String, (Instant, String)>,
    /// A failing screen's waits before its process is started again (reset once its
    /// window is up).
    restart_waits: BTreeMap<String, idn_common::backoff::Backoff>,
    identify: BTreeMap<String, (Instant, f64)>,
    /// Screens showing the test pattern, until when (`None`: until turned off).
    test: BTreeMap<String, Option<Instant>>,
    events: VecDeque<(u64, Value)>,
    event_seq: u64,
    /// The sound cards, and when they were listed.
    cards: Option<Vec<Value>>,
    cards_at: Option<Instant>,
    /// The network API turned off (`lan`), kept in `service.json`.
    lan_off: bool,
    /// Each screen's TV as last asked (screens with HDMI-CEC only).
    tv: BTreeMap<String, TvView>,
}

impl Default for Inner {
    fn default() -> Inner {
        Inner {
            screens: Vec::new(),
            listed_at: None,
            list_waits: list_waits(),
            list_error: None,
            saved: BTreeMap::new(),
            running: BTreeMap::new(),
            last: BTreeMap::new(),
            failed: BTreeMap::new(),
            restart_waits: BTreeMap::new(),
            identify: BTreeMap::new(),
            test: BTreeMap::new(),
            events: VecDeque::new(),
            event_seq: 0,
            cards: None,
            cards_at: None,
            lan_off: false,
            tv: BTreeMap::new(),
        }
    }
}

/// The waits between listings while no screens are listed.
fn list_waits() -> idn_common::backoff::Backoff {
    idn_common::backoff::Backoff::new(LIST_EVERY, LIST_EVERY_MOST)
}

impl Inner {
    /// The wait before the next listing.
    fn list_wait(&self) -> Duration {
        self.list_waits.current().unwrap_or(LIST_EVERY)
    }

    /// A listing done: with screens, the next in [`LIST_EVERY`]; with none (or it
    /// failing), each next wait longer, up to [`LIST_EVERY_MOST`].
    fn listed(&mut self, any: bool) {
        if any {
            self.list_waits.reset();
        } else {
            self.list_waits.next();
        }
    }

    /// The screens listed again at the next look, the waits between listings back to
    /// [`LIST_EVERY`]: a command reads the screens or changes a screen's settings or feed.
    fn list_soon(&mut self) {
        self.listed_at = None;
        self.list_waits.reset();
    }

    /// The wait before `screen`'s process is started again after it stopped.
    fn restart_wait(&self, screen: &str) -> Duration {
        self.restart_waits
            .get(screen)
            .and_then(|b| b.current())
            .unwrap_or(RESTART_AFTER)
    }

    /// Whether `screen`'s process, not running, still waits before it is started again.
    fn waits(&self, screen: &str, now: Instant) -> bool {
        self.failed
            .get(screen)
            .is_some_and(|(t, _)| now.duration_since(*t) < self.restart_wait(screen))
    }

    /// Whether `screen` is to have a process: a feed, identify, the test pattern, or the
    /// fallback when idle.
    fn wanted(&self, screen: &str) -> bool {
        self.identify.contains_key(screen)
            || self.test.contains_key(screen)
            || self
                .saved
                .get(screen)
                .is_some_and(|s| !s.feed.is_empty() || s.settings.idle == Idle::Fallback)
    }

    /// `screen`'s process stopped or couldn't start (`why`) at `now`: kept as failed, and
    /// its next start after a wait that grows while it keeps failing; said once for each
    /// longer wait.
    fn failed_now(&mut self, screen: &str, why: String, now: Instant) {
        let b = self
            .restart_waits
            .entry(screen.to_owned())
            .or_insert_with(|| {
                idn_common::backoff::Backoff::new(RESTART_AFTER, RESTART_AFTER_MOST)
            });
        let was = b.current();
        let wait = b.next();
        if was != Some(wait) {
            eprintln!(
                "idn-display: screen {screen}: {why}; started again in {} s",
                wait.as_secs()
            );
        }
        self.failed.insert(screen.to_owned(), (now, why));
    }

    /// `screen`'s process is up (or a person restarted it, or its saved settings or feed
    /// changed): started at the next look if it isn't running, and the next failure waits
    /// [`RESTART_AFTER`] again.
    fn came_up(&mut self, screen: &str) {
        self.failed.remove(screen);
        self.restart_waits.remove(screen);
    }
}

/// The service's own settings, as kept.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct ServiceFile {
    #[serde(default)]
    lan_off: bool,
}

/// The display service.
pub struct Service {
    dir: PathBuf,
    /// The machine's media folder (the site's library): logos and slides may be there.
    media: Option<PathBuf>,
    driver: Box<dyn Driver>,
    inner: Mutex<Inner>,
    /// Bumped at every change worth sending (not the figures), always with `inner` held,
    /// so the state read under it carries the version it was read at.
    version: idn_common::sync::Version,
    pub audit: Arc<Audit>,
    /// Site-signed tokens (engine `display`), with a Node.
    pub tokens: Option<Arc<idn_web::TokenCheck>>,
    pub lan: Option<idn_web::PasswordGate>,
    /// Thumbnails come back by id, with when (one answered after its asker gave up
    /// went at the next; it stayed for good).
    thumbs: Mutex<HashMap<u64, Thumb>>,
    thumbs_ready: Condvar,
    next_id: AtomicU64,
    seq: Mutex<idn_web::events::Sequencer>,
    stop: AtomicBool,
    /// The TVs asked again a little after each `tv` command.
    tv_soon: Mutex<tv::TvSoon>,
    /// The failure events to the Site Manager's log through the Node (idn-node.md §N.41),
    /// rate-limited; its sink set by whoever runs the service.
    pub log: idn_web::problems::LogForward,
    /// Called before each look for a logo's or slideshow's files on the disk.
    #[cfg(test)]
    on_look: Mutex<Option<tests::OnLook>>,
}

/// `logo.png`, `logo.jpg` or `logo.jpeg` in `dir`, if there.
fn logo_in(dir: &Path) -> Option<PathBuf> {
    ["logo.png", "logo.jpg", "logo.jpeg"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
}

/// A saved file of the service's: its default when there is none; one that can't be read
/// is set aside (`NAME.bad-SECS-PID-N`) and said.
fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    idn_common::fsutil::load_json(path)
        .unwrap_or_else(|e| {
            eprintln!("idn-display: {e}");
            None
        })
        .unwrap_or_default()
}

impl Service {
    /// The service with its state in `dir` (made if missing), its screens' feeds and
    /// settings read back from it.
    pub fn new(
        dir: &Path,
        media: Option<PathBuf>,
        driver: Box<dyn Driver>,
        tokens: Option<Arc<idn_web::TokenCheck>>,
    ) -> Arc<Service> {
        let _ = std::fs::create_dir_all(dir);
        // (A damaged file is set aside and said, never read as none and saved over.)
        let saved: BTreeMap<String, Saved> = load(&dir.join(FILE));
        let own: ServiceFile = load(&dir.join(SERVICE_FILE));
        Arc::new(Service {
            dir: dir.to_owned(),
            media,
            driver,
            inner: Mutex::new(Inner {
                saved,
                lan_off: own.lan_off,
                ..Default::default()
            }),
            version: idn_common::sync::Version::at(1),
            audit: Audit::for_engine(Some(dir)),
            lan: tokens.clone().map(|t| {
                use idn_web::{PasswordGate, guard::DISPLAY};
                PasswordGate::tokens_only(t, DISPLAY.session(), DISPLAY.header)
            }),
            tokens,
            thumbs: Mutex::default(),
            thumbs_ready: Condvar::new(),
            next_id: AtomicU64::new(1),
            seq: Mutex::default(),
            stop: AtomicBool::new(false),
            tv_soon: Mutex::default(),
            log: Default::default(),
            #[cfg(test)]
            on_look: Mutex::default(),
        })
    }

    /// Looks after the screens until [`Service::stop`]: ten times a second.
    pub fn start(self: &Arc<Self>) -> std::thread::JoinHandle<()> {
        self.start_tv();
        let me = self.clone();
        std::thread::Builder::new()
            .name("idn-display-service".into())
            .spawn(move || {
                while !me.stop.load(Ordering::Relaxed) {
                    me.tend();
                    std::thread::sleep(Duration::from_millis(100));
                }
                me.inner.lock_ok().running.clear();
            })
            .expect("a thread")
    }

    /// Stops [`Service::start`]'s thread (the tests'; the program ends with its process).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The state folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// (`g`: the lock held, as the state's version must move with what it describes.)
    fn bump(&self, _g: &mut Inner) {
        self.version.bump();
    }

    /// A typed event for the push channels (`{"type": "event", "event", "screen", "level",
    /// "text", …}`); the failures (`lost`, `fallback`, `other_site`, `recovered`) also to
    /// the Site Manager's log, rate-limited (idn-node.md §N.41).
    fn event(&self, g: &mut Inner, event: &str, screen: &str, mut fields: Value) {
        g.event_seq += 1;
        fields["type"] = json!("event");
        fields["event"] = json!(event);
        fields["screen"] = json!(screen);
        fields["at"] = json!(idn_common::epoch::secs());
        let (level, text) = event_words(event, screen, &fields);
        fields["level"] = json!(level);
        fields["text"] = json!(text);
        if matches!(event, "lost" | "fallback" | "other_site" | "recovered") {
            self.log.offer(&fields);
        }
        g.events.push_back((g.event_seq, fields));
        while g.events.len() > EVENTS_KEPT {
            g.events.pop_front();
        }
    }

    /// The typed events after `seq`, and the newest's place.
    pub fn events_since(&self, seq: u64) -> (Vec<Value>, u64) {
        let g = self.inner.lock_ok();
        (
            g.events
                .iter()
                .filter(|(s, _)| *s > seq)
                .map(|(_, v)| v.clone())
                .collect(),
            g.event_seq,
        )
    }

    pub fn event_seq(&self) -> u64 {
        self.inner.lock_ok().event_seq
    }

    pub fn version(&self) -> u64 {
        self.version.current()
    }

    /// Waits up to `timeout` for the version to pass `after`.
    pub fn wait_change(&self, after: u64, timeout: Duration) -> u64 {
        self.version.wait_past(after, timeout)
    }

    /// `screens.json` written; why not, for the command to answer (a
    /// change that only lived in memory was answered OK and gone after a restart).
    fn save(&self, g: &Inner) -> Result<(), String> {
        let path = self.dir.join(FILE);
        let body = serde_json::to_vec_pretty(&g.saved).unwrap_or_default();
        idn_common::fsutil::write(&path, body).map_err(|e| {
            eprintln!("idn-display: {}: {e}", path.display());
            format!("{}: {e}", path.display())
        })
    }

    /// [`Service::save`], and on failure `name`'s entry put back as it was (`old`), so
    /// what the service holds stays what is saved.
    fn save_or_undo(&self, g: &mut Inner, name: &str, old: Option<Saved>) -> Result<(), String> {
        let done = self.save(g);
        if done.is_err() {
            match old {
                Some(o) => g.saved.insert(name.to_owned(), o),
                None => g.saved.remove(name),
            };
        }
        done
    }

    /// A screen named by `r` among those listed (or saved): its name.
    fn resolve(&self, g: &Inner, r: &ScreenRef) -> Result<String, String> {
        match r {
            ScreenRef::Number(n) => g
                .screens
                .get((*n as usize).wrapping_sub(1))
                .map(|s| s.name.clone())
                .ok_or_else(|| format!("no screen {n} (they are numbered from 1)")),
            ScreenRef::Name(s) => {
                if let Some(x) = g.screens.iter().find(|x| x.name == *s) {
                    return Ok(x.name.clone());
                }
                if let Ok(n) = s.parse::<u64>() {
                    return self.resolve(g, &ScreenRef::Number(n));
                }
                if g.saved.contains_key(s) {
                    return Ok(s.clone());
                }
                Err(format!("no screen {s:?}"))
            }
        }
    }

    /// `path` if it is inside the state folder or the media folder (a logo or a slide:
    /// no other file of this machine may be shown, or read back as a thumbnail).
    /// (Looks at the disk: never with `inner` held.)
    /// A logo is a file, a slideshow a folder: either is taken (
    /// the shared check, `idn_common::fsutil`). Relative paths are in the
    /// media folder (the state folder without one).
    fn allowed(&self, path: &str) -> Result<PathBuf, String> {
        use idn_common::fsutil::{dir_inside, file_inside};
        self.looking();
        let base = self.media.as_deref().unwrap_or(&self.dir);
        let given = Path::new(path.trim());
        let roots: Vec<PathBuf> = [Some(self.dir.clone()), self.media.clone()]
            .into_iter()
            .flatten()
            .collect();
        if let Some(real) =
            file_inside(&roots, given, Some(base)).or_else(|| dir_inside(&roots, given, Some(base)))
        {
            return Ok(real);
        }
        // (An absolute path joined stays itself.)
        let p = base.join(given);
        // (A network path isn't touched even for the message.)
        if !idn_common::fsutil::on_network(&p)
            && let Err(e) = p.canonicalize()
        {
            return Err(format!("{}: {e}", p.display()));
        }
        Err(format!(
            "{}: a file in the media folder{} or the service's folder ({})",
            p.display(),
            self.media
                .as_deref()
                .map(|m| format!(" ({})", m.display()))
                .unwrap_or_default(),
            self.dir.display()
        ))
    }

    /// Tells the tests that the disk is about to be looked at.
    fn looking(&self) {
        #[cfg(test)]
        {
            let look = self.on_look.lock_ok().clone();
            if let Some(look) = look {
                look();
            }
        }
    }

    /// The settings as the screen's process gets them: the logo (or the site's) and the
    /// slideshow's folder as full paths. (Looks at the disk: never with `inner` held.)
    fn resolved(&self, s: &Settings) -> Settings {
        self.looking();
        let mut s = s.clone();
        // (The TV's adapter is the service's: not the process's.)
        s.cec.clear();
        let f = &mut s.fallback;
        f.logo = if f.logo.trim().is_empty() {
            self.media
                .as_deref()
                .and_then(logo_in)
                .or_else(|| logo_in(&self.dir))
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        } else {
            self.allowed(&f.logo)
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        };
        if !f.slideshow.trim().is_empty() {
            f.slideshow = self
                .allowed(&f.slideshow)
                .map(|p| p.display().to_string())
                .unwrap_or_default();
        }
        s
    }

    /// Runs a command (the API's, the push channel's) for `by` (as the audit says them:
    /// kept as who set a feed): its answer, or why not.
    pub fn command_by(&self, cmd: &str, body: &Value, by: &str) -> Result<Value, String> {
        let c: Command = serde_json::from_value(json!({"cmd": cmd, "body": body}))
            .map_err(|e| format!("{cmd}: {e}"))?;
        self.run_by(c, by)
    }

    /// Whether the network API is turned off (`lan`).
    pub fn lan_off(&self) -> bool {
        self.inner.lock_ok().lan_off
    }

    /// The screens listed again, outside the lock (listing starts a program).
    fn relist(&self) {
        let due = {
            let g = self.inner.lock_ok();
            g.listed_at.is_none_or(|t| t.elapsed() >= g.list_wait())
        };
        if !due {
            return;
        }
        let listed = self.driver.list();
        let cards_due = self
            .inner
            .lock_ok()
            .cards_at
            .is_none_or(|t| t.elapsed() >= CARDS_EVERY);
        let cards = if cards_due {
            self.driver.sound_cards()
        } else {
            None
        };
        let mut g = self.inner.lock_ok();
        g.listed_at = Some(Instant::now());
        if cards_due {
            g.cards_at = Some(Instant::now());
            if cards.is_some() && cards != g.cards {
                g.cards = cards;
                self.bump(&mut g);
            }
        }
        // (Listing starts a program: with no screens, or it failing the same way, less and
        // less often; every [`LIST_EVERY`] while there are screens, to see one plugged in
        // or out, and again after the listing changed.)
        let changed = match &listed {
            Ok(l) => g.screens != *l || g.list_error.is_some(),
            Err(e) => g.list_error.as_deref() != Some(e.as_str()),
        };
        g.listed(changed || listed.as_ref().is_ok_and(|l| !l.is_empty()));
        match listed {
            Ok(l) => {
                let before: Vec<String> = g.screens.iter().map(|s| s.name.clone()).collect();
                let now: Vec<String> = l.iter().map(|s| s.name.clone()).collect();
                if g.screens != l || g.list_error.is_some() {
                    g.screens = l;
                    g.list_error = None;
                    self.bump(&mut g);
                }
                let added: Vec<&String> = now.iter().filter(|n| !before.contains(n)).collect();
                let removed: Vec<&String> = before.iter().filter(|n| !now.contains(n)).collect();
                if !added.is_empty() || !removed.is_empty() {
                    let f = json!({"added": added, "removed": removed});
                    self.event(&mut g, "screens", "", f);
                }
            }
            Err(e) => {
                if g.list_error.as_deref() != Some(e.as_str()) {
                    g.list_error = Some(e);
                    self.bump(&mut g);
                }
            }
        }
    }

    /// The settings of the screens that have or are to have a process, resolved where they
    /// changed or [`RESOLVE_EVERY`] is over, by screen. The files are looked for outside the
    /// lock: a media folder on a share that stopped answering held up every command and
    /// the state.
    fn resolve_due(&self) -> BTreeMap<String, Resolved> {
        let due: Vec<(String, Settings)> = {
            let g = self.inner.lock_ok();
            let now = Instant::now();
            g.screens
                .iter()
                .filter(|s| g.wanted(&s.name))
                .filter_map(|s| {
                    let given = g
                        .saved
                        .get(&s.name)
                        .map(|x| x.settings.clone())
                        .unwrap_or_default();
                    let due = match g.running.get(&s.name) {
                        Some(r) => r.resolved.as_ref().is_none_or(|(was, at, _)| {
                            *was != given || now.duration_since(*at) >= RESOLVE_EVERY
                        }),
                        None => !g.waits(&s.name, now),
                    };
                    due.then(|| (s.name.clone(), given))
                })
                .collect()
        };
        due.into_iter()
            .map(|(name, given)| {
                let out = self.resolved(&given);
                (name, (given, Instant::now(), out))
            })
            .collect()
    }

    /// Brings the screens' processes in line with what is wanted, and takes in what they
    /// said.
    pub fn tend(&self) {
        self.relist();
        let mut looked = self.resolve_due();
        let mut g = self.inner.lock_ok();
        let g = &mut *g;
        let now = Instant::now();
        // (Identify over moves the state too: a long poll hears it.)
        let before = (g.identify.len(), g.test.len());
        g.identify.retain(|_, (t, _)| *t > now);
        g.test.retain(|_, t| t.is_none_or(|t| t > now));
        if (g.identify.len(), g.test.len()) != before {
            self.bump(g);
        }
        // Ended by themselves: their last words are why.
        let ended: Vec<(String, String)> = g
            .running
            .iter_mut()
            .filter_map(|(k, r)| r.link.ended().map(|e| (k.clone(), e)))
            .collect();
        for (k, why) in ended {
            if let Some(r) = g.running.remove(&k)
                && let Some(st) = r.status
            {
                g.last.insert(k.clone(), st);
            }
            let why = if why.is_empty() {
                "the screen's process stopped".to_owned()
            } else {
                why
            };
            g.failed_now(&k, why.clone(), now);
            self.event(g, "stopped", &k, json!({"error": why}));
            self.bump(g);
        }
        // Wanted: a feed, or identify, on a screen that is there.
        let screens = g.screens.clone();
        for s in &screens {
            let saved = g.saved.get(&s.name).cloned().unwrap_or_default();
            if !g.wanted(&s.name) {
                let ran = g.running.remove(&s.name).is_some();
                if ran {
                    g.last.remove(&s.name);
                }
                // A screen nothing is wanted on isn't failing (one that failed during
                // identify stayed `screen_failed`).
                let failed = g.failed.contains_key(&s.name);
                if failed {
                    g.came_up(&s.name);
                }
                if ran || failed {
                    self.bump(g);
                }
                continue;
            }
            let looked = looked.remove(&s.name);
            if !g.running.contains_key(&s.name) {
                // (Wanted, or its settings changed, since they were resolved: at the next
                // look, which has them.)
                if g.waits(&s.name, now) || looked.as_ref().is_none_or(|l| l.0 != saved.settings) {
                    continue;
                }
                match self.driver.start(s) {
                    Ok(link) => {
                        g.running.insert(
                            s.name.clone(),
                            Running {
                                link,
                                sent_feed: None,
                                sent_settings: None,
                                resolved: None,
                                ready: None,
                                status: None,
                                sent_test: false,
                                drops: VecDeque::new(),
                                thumb_out: None,
                                thumb_at: None,
                                thumb_last: None,
                            },
                        );
                        self.bump(g);
                    }
                    Err(e) => {
                        g.failed_now(&s.name, e, now);
                        self.bump(g);
                        continue;
                    }
                }
            }
            let Some(r) = g.running.get_mut(&s.name) else {
                continue;
            };
            if looked.is_some() {
                r.resolved = looked;
            }
            // (Changed since they were resolved: sent at the next look.)
            let Some((_, _, resolved)) = r
                .resolved
                .as_ref()
                .filter(|(given, _, _)| *given == saved.settings)
            else {
                continue;
            };
            // Settings first (the sound card, the wall's sync group), then the feed.
            if r.sent_settings.as_ref() != Some(resolved)
                && r.link
                    .send(&ToChild::Settings {
                        settings: resolved.clone(),
                    })
                    .is_ok()
            {
                r.sent_settings = Some(resolved.clone());
            }
            if r.sent_feed.as_deref() != Some(saved.feed.as_str())
                && r.link
                    .send(&ToChild::Feed {
                        source: saved.feed.clone(),
                    })
                    .is_ok()
            {
                r.sent_feed = Some(saved.feed.clone());
            }
            let test = g.test.contains_key(&s.name);
            if let Some(r) = g.running.get_mut(&s.name)
                && r.sent_test != test
                && r.link.send(&ToChild::TestPattern { on: test }).is_ok()
            {
                r.sent_test = test;
            }
        }
        // Screens gone (unplugged): their processes stop; their settings stay.
        let gone: Vec<String> = g
            .running
            .keys()
            .filter(|k| !screens.iter().any(|s| &s.name == *k))
            .cloned()
            .collect();
        for k in gone {
            g.running.remove(&k);
            self.bump(g);
        }
        // What the processes said.
        let names: Vec<String> = g.running.keys().cloned().collect();
        for name in names {
            let msgs = match g.running.get_mut(&name) {
                Some(r) => r.link.recv(),
                None => continue,
            };
            for m in msgs {
                match m {
                    FromChild::Ready { screen, adapter } => {
                        let ident = g.identify.get(&name).map(|(t, _)| *t);
                        // (The lines list the machine's interfaces: only made for an
                        // identify waiting.)
                        let lines = ident.map(|_| self.identify_lines(g, &name));
                        if let Some(r) = g.running.get_mut(&name) {
                            r.ready = Some((screen, adapter));
                            // Identify asked for before it was up.
                            if let (Some(t), Some(lines)) = (ident, lines) {
                                let _ = r.link.send(&ToChild::Identify {
                                    lines,
                                    seconds: t.saturating_duration_since(now).as_secs_f64(),
                                });
                            }
                        }
                        g.came_up(&name);
                        self.bump(g);
                    }
                    FromChild::Status { status } => self.took_status(g, &name, status),
                    FromChild::Thumbnail { id, jpeg, error } => {
                        let r = match error {
                            Some(e) => Err(e),
                            None => idn_common::text::unbase64(&jpeg)
                                .filter(|j| j.starts_with(&[0xff, 0xd8]))
                                .ok_or_else(|| "the screen sent no picture".to_owned()),
                        };
                        // The screen may be asked again; a good one is kept for askers
                        // over the limit.
                        if let Some(run) = g.running.get_mut(&name) {
                            if run.thumb_out.is_some_and(|(o, _)| o == id) {
                                run.thumb_out = None;
                            }
                            if let Ok(j) = &r {
                                run.thumb_last = Some(j.clone());
                            }
                        }
                        let mut t = self.thumbs.lock_ok();
                        t.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(10));
                        t.insert(id, (Instant::now(), r));
                        drop(t);
                        self.thumbs_ready.notify_all();
                    }
                }
            }
        }
    }

    /// A screen's new status: the events its change makes.
    fn took_status(&self, g: &mut Inner, name: &str, st: Status) {
        let feed = g
            .saved
            .get(name)
            .map(|s| s.feed.clone())
            .unwrap_or_default();
        let before = g
            .running
            .get(name)
            .and_then(|r| r.status.clone())
            .unwrap_or_default();
        // A process started again (it ended, or was restarted) while its feed was lost:
        // the loss goes on while the new one connects, so the feed coming back is
        // `recovered`, not `playing` (§D.8.4).
        let mut was = before.clone();
        if matches!(was.state, State::Idle | State::Connecting)
            && let Some(l) = g
                .last
                .get(name)
                .filter(|l| matches!(l.state, State::Lost | State::Fallback))
        {
            was.state = l.state;
            was.for_s = l.for_s;
        }
        let ev = transitions(&was, &st, &feed);
        let key = |s: &Status| {
            (
                s.state,
                s.showing,
                s.reason.clone(),
                s.attempts,
                s.gave_up,
                s.routed_to.clone(),
                s.stats.source_size,
                s.stats.sound_card.clone(),
            )
        };
        let moved = key(&before) != key(&st);
        if let Some(r) = g.running.get_mut(name) {
            let now = Instant::now();
            r.drops.push_back((now, st.stats.dropped));
            while r
                .drops
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) > DROP_WINDOW)
            {
                r.drops.pop_front();
            }
            r.status = Some(st);
        }
        for (e, f) in ev {
            self.event(g, e, name, f);
        }
        if moved {
            self.bump(g);
        }
    }

    /// What the screen shows, `width` pixels wide, as a JPEG (from its process: what is
    /// on the screen, overlays and fallback included). At most one is asked of a screen at
    /// a time, and one each [`THUMBNAIL_EVERY`]; an asker over that gets the last one (at
    /// the width it was asked at), or [`THUMBNAIL_BUSY`] with none yet.
    pub fn thumbnail(&self, screen: &ScreenRef, width: u32) -> Result<Vec<u8>, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut g = self.inner.lock_ok();
            let name = self.resolve(&g, screen)?;
            let r = g
                .running
                .get_mut(&name)
                .filter(|r| r.ready.is_some())
                .ok_or_else(|| format!("{name} shows nothing now (no feed)"))?;
            let now = Instant::now();
            if !r.may_thumb(now) {
                return r
                    .thumb_last
                    .clone()
                    .ok_or_else(|| THUMBNAIL_BUSY.to_owned());
            }
            r.link.send(&ToChild::Thumbnail { id, width })?;
            r.thumb_out = Some((id, now));
            r.thumb_at = Some(now);
        }
        let t = self.thumbs.lock_ok();
        let (mut t, _) = self
            .thumbs_ready
            .wait_timeout_while(t, THUMBNAIL_WAIT, |t| !t.contains_key(&id))
            .unwrap_or_else(|e| e.into_inner());
        t.remove(&id)
            .map(|(_, r)| r)
            .unwrap_or_else(|| Err("the screen didn't answer in time".into()))
    }
}

#[cfg(test)]
mod tests;
