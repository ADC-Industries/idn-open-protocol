//! The display service (idn-display.md §D.8): one per machine, a screen wall's foundation
//! (the UI is the client's). It keeps each screen's feed and settings (by the screen's
//! name, in `screens.json`), starts each screen given a feed through its [`Driver`] (the
//! desktop's runs an `idn-display --commands` process for each, started again if it
//! stops; the Android display runs its one screen in the app), tells it what to show, and
//! serves the API: the state, typed commands, thumbnails, the push channel with typed
//! events, the audit. On this machine the API is open; on the network (HTTPS) it takes
//! the site's tokens for the engine `display` only.

pub mod api;
mod files;
mod run;
mod state;
mod tv;
mod typed;

use files::Files;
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

use idn_common::code::Refusal;
use idn_common::fsutil::{Unread, read_or_busy};
use idn_common::sync::LockOk as _;
use idn_display_proto::proto::{
    FromChild, Idle, ScreenInfo, Settings, Show, State, Status, ToChild,
};
use idn_web::audit::Audit;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A screen's saved settings, when their files were looked for, and what they resolved to.
type Resolved = (Settings, Instant, Settings);

/// What a screen showed ([`Service::thumbnail`]), and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub jpeg: Vec<u8>,
    /// When the screen gave it (ms since 1970).
    pub at_ms: u64,
}

/// A thumbnail as it came back: when, and it or why not.
type Thumb = (Instant, Result<Thumbnail, String>);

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
/// How long a screen's process may say nothing (it says its status each second) before it
/// counts as hung: ended, and started again as one that stopped. Before its window is up it
/// has longer (the GPU's driver, a slow disk).
const SILENT_MOST: Duration = Duration::from_secs(15);
const START_MOST: Duration = Duration::from_secs(60);
/// Looks at the screens further apart than this (the computer slept, a listing that took
/// long): what the processes said isn't judged by the time between.
const LOOKS_APART: Duration = Duration::from_secs(5);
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
    /// When it last said something (its start counts).
    heard: Instant,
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
    thumb_last: Option<Thumbnail>,
}

impl Running {
    /// Why it counts as hung at `now`, if it does.
    fn silent(&self, now: Instant) -> Option<String> {
        let quiet = now.saturating_duration_since(self.heard);
        let (most, what) = match self.ready {
            Some(_) => (SILENT_MOST, "stopped answering"),
            None => (START_MOST, "didn't come up"),
        };
        (quiet >= most).then(|| format!("the screen's process {what} ({} s)", quiet.as_secs()))
    }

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
    /// Their listing under way, on a thread of its own.
    cards_coming: Option<Receiver<Option<Vec<Value>>>>,
    /// The last look at the screens ([`Service::tend`]).
    tended: Option<Instant>,
    /// The network API turned off (`lan`), kept in `service.json`.
    lan_off: bool,
    /// Whether [`FILE`] and [`SERVICE_FILE`] couldn't be read: `saved` and `lan_off` aren't
    /// what is saved then.
    saved_unread: Unread,
    own_unread: Unread,
    /// The two found damaged and set aside, as said in the log, until the next save.
    saved_lost: Option<String>,
    own_lost: Option<String>,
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
            cards_coming: None,
            tended: None,
            lan_off: false,
            saved_unread: Unread::default(),
            own_unread: Unread::default(),
            saved_lost: None,
            own_lost: None,
            tv: BTreeMap::new(),
        }
    }
}

/// The waits between listings while no screens are listed.
fn list_waits() -> idn_common::backoff::Backoff {
    idn_common::backoff::Backoff::new(LIST_EVERY, LIST_EVERY_MOST)
}

impl Inner {
    /// As [`Service::lan_off`].
    fn lan_closed(&self) -> bool {
        self.lan_off || self.own_unread.is()
    }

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
    /// The screens' logos and slides, in the machine's media folder (the site's library) or
    /// the state folder.
    files: Arc<Files>,
    driver: Arc<dyn Driver>,
    inner: Mutex<Inner>,
    /// Bumped at every change worth sending (not the figures), always with `inner` held,
    /// so the state read under it carries the version it was read at.
    version: idn_common::sync::Version,
    pub audit: Arc<Audit>,
    /// Site-signed tokens (engine `display`); `None`: no site for this service at all. A
    /// check whose keys come later refuses every token until then.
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
}

/// A saved file of the service's: `None` when there is none, or it was damaged (set aside,
/// `NAME.bad-SECS-PID-N`, said, and what was said put in `lost`). The error: it can't be
/// read now.
fn load<T: serde::de::DeserializeOwned>(
    path: &Path,
    lost: &mut Option<String>,
) -> Result<Option<T>, Refusal> {
    let mut said = None;
    let read = read_or_busy(
        path,
        |e| {
            eprintln!("idn-display: {e}");
            said = Some(e.to_owned());
        },
        |b| serde_json::from_slice(b).ok(),
    )?;
    if said.is_some() {
        *lost = said;
    }
    Ok(read)
}

impl Service {
    /// The service with its state in `dir` (made if missing), its screens' feeds and
    /// settings read back from it. `media`: the machine's media folder, if known already
    /// ([`set_media`](Self::set_media)). `tokens`: how the site's tokens are checked; its keys
    /// may come later (a Node not running yet): until then it refuses every token, and
    /// [`api::serve`] opens the network port once they are there.
    pub fn new(
        dir: &Path,
        media: Option<PathBuf>,
        driver: Box<dyn Driver>,
        tokens: Option<Arc<idn_web::TokenCheck>>,
    ) -> Arc<Service> {
        let _ = std::fs::create_dir_all(dir);
        // (A file that can't be read is read again later, never taken as none and saved over.)
        let (mut saved_lost, mut own_lost) = (None, None);
        let (saved, saved_unread) = Unread::start(load(&dir.join(FILE), &mut saved_lost));
        let (own, own_unread): (ServiceFile, _) =
            Unread::start(load(&dir.join(SERVICE_FILE), &mut own_lost));
        Arc::new(Service {
            dir: dir.to_owned(),
            files: Files::new(dir, media),
            driver: Arc::from(driver),
            inner: Mutex::new(Inner {
                saved,
                lan_off: own.lan_off,
                saved_unread,
                own_unread,
                saved_lost,
                own_lost,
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
        })
    }

    /// Looks after the screens until [`Service::stop`]: ten times a second.
    pub fn start(self: &Arc<Self>) -> std::thread::JoinHandle<()> {
        self.start_tv();
        let me = self.clone();
        std::thread::Builder::new()
            .name("idn-display-service".into())
            .spawn(move || {
                let mut looks = 0u32;
                while !me.stop.load(Ordering::Relaxed) {
                    me.tend();
                    // What is wrong now, for the machine's one list at its Node: each second.
                    if looks.is_multiple_of(10) {
                        let state = me.state();
                        let problems = state["problems"].as_array().map(Vec::as_slice);
                        me.log.problems_now("display", problems.unwrap_or_default());
                    }
                    looks = looks.wrapping_add(1);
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

    /// The machine's media folder is `media` from now on (learned after the start, or
    /// moved): the logos and slideshows of the screens are looked for in it within
    /// seconds, and settings naming its files are taken.
    pub fn set_media(&self, media: Option<PathBuf>) {
        self.files.set_media(media);
        self.changed();
    }

    /// Something in the state changed outside a command: its readers are told.
    fn changed(&self) {
        self.bump(&mut self.inner.lock_ok());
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

    /// Before a change of the screens' feeds and settings: `screens.json` read again if it
    /// couldn't be; refused while it can't be (the change would be saved over every
    /// screen's).
    fn screens_known(&self) -> Result<(), Refusal> {
        let mut g = self.inner.lock_ok();
        let g = &mut *g;
        let kept = g
            .saved_unread
            .again(|| load(&self.dir.join(FILE), &mut g.saved_lost))?;
        self.screens_taken_up(g, kept);
        Ok(())
    }

    /// What `screens.json` holds, once it could be read: the screens started with it.
    fn screens_taken_up(&self, g: &mut Inner, kept: Option<BTreeMap<String, Saved>>) {
        if let Some(kept) = kept {
            g.saved = kept;
            g.list_soon();
            self.bump(g);
        }
    }

    /// [`Service::screens_known`] for `service.json`.
    fn own_known(&self, g: &mut Inner) -> Result<(), Refusal> {
        let own = g
            .own_unread
            .again(|| load(&self.dir.join(SERVICE_FILE), &mut g.own_lost))?;
        self.own_taken_up(g, own);
        Ok(())
    }

    fn own_taken_up(&self, g: &mut Inner, own: Option<ServiceFile>) {
        if let Some(own) = own {
            g.lan_off = own.lan_off;
            self.bump(g);
        }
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
        } else {
            g.saved_lost = None;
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

    /// Runs a command (the API's, the push channel's) for `by` (as the audit says them:
    /// kept as who set a feed): its answer, or why not.
    pub fn command_by(&self, cmd: &str, body: &Value, by: &str) -> Result<Value, Refusal> {
        let c: Command = serde_json::from_value(json!({"cmd": cmd, "body": body}))
            .map_err(|e| format!("{cmd}: {e}"))?;
        self.run_by(c, by)
    }

    /// Whether the network API is turned off (`lan`), or there is no telling (its file
    /// can't be read now: off until it is, not on again by itself).
    pub fn lan_off(&self) -> bool {
        self.inner.lock_ok().lan_closed()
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
        let mut g = self.inner.lock_ok();
        g.listed_at = Some(Instant::now());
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

    /// The sound cards listed every [`CARDS_EVERY`], on a thread of their own, one listing at
    /// a time, taken in at a later look: a sound system that didn't answer stopped the
    /// thread that looks after every screen.
    fn list_cards(&self) {
        let mut g = self.inner.lock_ok();
        if let Some(rx) = &g.cards_coming {
            let cards = match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Ok(c) => c,
                Err(TryRecvError::Disconnected) => None,
            };
            g.cards_coming = None;
            g.cards_at = Some(Instant::now());
            if cards.is_some() && cards != g.cards {
                g.cards = cards;
                self.bump(&mut g);
            }
            return;
        }
        if g.cards_at.is_some_and(|t| t.elapsed() < CARDS_EVERY) {
            return;
        }
        let (tx, rx) = channel();
        let driver = self.driver.clone();
        let started = std::thread::Builder::new()
            .name("idn-display-cards".into())
            .spawn(move || {
                let _ = tx.send(driver.sound_cards());
            });
        match started {
            Ok(_) => g.cards_coming = Some(rx),
            Err(_) => g.cards_at = Some(Instant::now()),
        }
    }

    /// `screen`'s process ended, or was ended (`why`): its last status kept, started again
    /// after a wait.
    fn stopped(&self, g: &mut Inner, screen: &str, why: String, now: Instant) {
        if let Some(r) = g.running.remove(screen)
            && let Some(st) = r.status
        {
            g.last.insert(screen.to_owned(), st);
        }
        g.failed_now(screen, why.clone(), now);
        self.event(g, "stopped", screen, json!({"error": why}));
        self.bump(g);
    }

    /// The settings of the screens that have or are to have a process, resolved where they
    /// changed or [`RESOLVE_EVERY`] is over, by screen. The files are looked for outside the
    /// lock and for a limited time ([`Files::look`]): a media folder on a share that stopped
    /// answering held up every command and the state, then every screen that was to be
    /// started or changed.
    fn resolve_due(&self) -> BTreeMap<String, Resolved> {
        let due: Vec<(String, Settings, Option<Resolved>)> = {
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
                    let was = g.running.get(&s.name).and_then(|r| r.resolved.clone());
                    due.then(|| (s.name.clone(), given, was))
                })
                .collect()
        };
        let names: BTreeSet<String> = due.iter().flat_map(|(_, s, _)| files::names(s)).collect();
        let found = self.files.look(&names);
        due.into_iter()
            .map(|(name, given, was)| {
                let out = files::resolved(&given, &found, was.as_ref());
                (name, (given, Instant::now(), out))
            })
            .collect()
    }

    /// Brings the screens' processes in line with what is wanted, and takes in what they
    /// said.
    pub fn tend(&self) {
        self.relist();
        self.list_cards();
        let mut looked = self.resolve_due();
        let mut g = self.inner.lock_ok();
        let g = &mut *g;
        let kept = g
            .saved_unread
            .look(|| load(&self.dir.join(FILE), &mut g.saved_lost));
        self.screens_taken_up(g, kept);
        let own = g
            .own_unread
            .look(|| load(&self.dir.join(SERVICE_FILE), &mut g.own_lost));
        self.own_taken_up(g, own);
        let now = Instant::now();
        // (The computer slept, or the look before took long: the processes' silence counts
        // from now.)
        if g.tended
            .replace(now)
            .is_some_and(|t| now.duration_since(t) > LOOKS_APART)
        {
            for r in g.running.values_mut() {
                r.heard = now;
            }
        }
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
            let why = if why.is_empty() {
                "the screen's process stopped".to_owned()
            } else {
                why
            };
            self.stopped(g, &k, why, now);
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
                                heard: now,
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
        // (Nor is one that isn't there failing, or lost.)
        let there = |k: &String| screens.iter().any(|s| s.name == *k);
        let before = (g.failed.len(), g.last.len());
        g.failed.retain(|k, _| there(k));
        g.last.retain(|k, _| there(k));
        g.restart_waits.retain(|k, _| there(k));
        if (g.failed.len(), g.last.len()) != before {
            self.bump(g);
        }
        // What the processes said.
        let names: Vec<String> = g.running.keys().cloned().collect();
        for name in names {
            let msgs = match g.running.get_mut(&name) {
                Some(r) => {
                    let msgs = r.link.recv();
                    if !msgs.is_empty() {
                        r.heard = now;
                    }
                    msgs
                }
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
                                .map(|jpeg| Thumbnail {
                                    jpeg,
                                    at_ms: idn_common::epoch::now().as_millis() as u64,
                                })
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
            // Hung (its picture may stand, its status with it): ended, and started again.
            if let Some(why) = g.running.get(&name).and_then(|r| r.silent(now)) {
                self.stopped(g, &name, why, now);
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
                // (Whether, not how far: that moves with every measurement.)
                s.stats.sync.as_ref().map_or((false, false), |y| {
                    (y.source_clock_off_ms.is_some(), y.source_clock_looks_right)
                }),
                (s.stats.sound.as_ref()).map_or((false, false), |y| (y.apart, y.not_heard)),
                s.stats.genlock.as_ref().map(|l| l.state),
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
    /// the width it was asked at; its time says how old it is), or [`THUMBNAIL_BUSY`] with
    /// none yet.
    pub fn thumbnail(&self, screen: &ScreenRef, width: u32) -> Result<Thumbnail, String> {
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
