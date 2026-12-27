//! The offline desk (§M.33): a second desk that plays a recording through its channels
//! (the soundcheck player its only input) on its own settings, for mixing a service
//! again after it and for exports. It sends nothing to the network and never touches
//! the live desk: its own state folder, its own rate (the recording's), a sound card for
//! listening at most.
//!
//! A recording another desk is still making is followed (§M.36): the soundcheck plays
//! what is there as it grows, and [`watch_following`] reads the recording desk's markers
//! again as they change and says when the recording is finished.

use super::{Console, ConsoleConfig, Settings, Shared, sync_plugins};
use crate::card::CardOut;
use crate::record::markers::{self, Marker, MarkerList};
use crate::record::{LOOK_EVERY, Session};
use idn_open_protocol::api::{Publisher, PublisherConfig};
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// The desk settings a recording was made with, saved in its folder as it started.
pub const RECORDING_DESK_FILE: &str = "desk.json";
/// A recording's saved desk settings read, at most (bytes; plugins' states included): a
/// recording from elsewhere may have anything there.
pub(super) const DESK_MAX: u64 = 256 << 20;

/// What an offline desk starts on.
#[derive(Default)]
pub struct OfflineConfig {
    /// Its name in its own API and log. Default "Offline desk".
    pub name: Option<String>,
    /// The recording's folder (one holding its `session.json` and tracks). The other
    /// recordings beside it can be loaded later (`soundcheck`).
    pub recording: PathBuf,
    /// Its settings at the start: `None`: those saved with the recording (its
    /// `desk.json`), else as this offline desk was last left (its state folder), else a
    /// fresh desk.
    pub settings: Option<Settings>,
    /// Where it keeps its own settings and snapshots; `None`: in memory only.
    pub state_dir: Option<PathBuf>,
    /// A sound card to listen on; `None`: none (exports need none).
    pub card_out: Option<CardOut>,
    /// Where its exports stored on this machine go (never in the media library);
    /// `None`: `exports` in the state folder.
    pub exports: Option<PathBuf>,
    /// Where the mix versions kept on this machine only are; `None`: `versions` in the
    /// state folder. The same folder as the machine's live desk has, so both see them.
    pub versions: Option<PathBuf>,
    /// The media library's root folder on this machine, for exports stored in it
    /// (`render`'s `store: "library"`); `None`: none (that is refused).
    pub library: Option<PathBuf>,
    /// The plugin host program; `None`: the usual one.
    pub plugin_host: Option<PathBuf>,
    /// Samples a block; `None`: as its settings say, else the machine's default.
    pub block: Option<usize>,
    /// What checks tokens for its API, when reached from another machine.
    pub token_check: Option<Arc<idn_web::TokenCheck>>,
    /// For the output endpoints it is given (`endpoint_add`; it has none at its start):
    /// the site's encryption, and how they are announced, as a live desk's
    /// ([`ConsoleConfig::secure`], `mdns`, `discovery_server`).
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    pub mdns: Option<bool>,
    pub discovery_server: Option<String>,
    /// The mix version it opens (§M.36), where the recording has it (one it hasn't is
    /// made locally, on this machine only); `None`: the recorded moves, or `follow` for a
    /// recording still being made.
    pub mix: Option<String>,
    /// The edit list it opens on the recording (§M.37), where the recording has it (one
    /// it hasn't is not made: it starts with none open, said in the log); `None`: none,
    /// as recorded.
    pub edit: Option<String>,
    /// The recording's folder is a mirror the machine's Node keeps of one in the site's
    /// library (idn-node.md §N.49): before an edit list is made, the Node is asked
    /// whether the library has one of that name or another machine has it open.
    pub mirror: bool,
}

/// `cfg` with everything that reaches the network taken out, for an offline desk; as it
/// is for any other.
pub(super) fn quiet(mut cfg: ConsoleConfig) -> ConsoleConfig {
    if cfg.offline {
        // (`secure`, `mdns` and `discovery_server` stay: its endpoints' publisher's.)
        cfg.node = None;
        cfg.network_audio = None;
        cfg.card_in = None;
        cfg.x32 = None;
        cfg.machine_rate = None;
        // (No port: the IEM hub opens no socket and sends no flow.)
        cfg.iem.port = None;
        cfg.iem.multicast = false;
    }
    cfg
}

/// For an offline desk, the publisher of the endpoints it is given (`endpoint_add`): a
/// usual one, so those are sources like any other on the site. Nothing is announced
/// while it has no endpoint. `None` for any other desk (its endpoints are on its own
/// publisher).
pub(super) fn endpoint_publisher(cfg: &ConsoleConfig) -> io::Result<Option<Publisher>> {
    if !cfg.offline {
        return Ok(None);
    }
    Publisher::new(PublisherConfig {
        mdns: cfg.mdns,
        secure: cfg.secure.clone(),
        discovery_server: cfg.discovery_server.clone(),
        ..Default::default()
    })
    .map(Some)
}

/// The publisher's settings the desk's own are put over: an offline desk's own output
/// (all its desk outputs, which a live desk announces) is announced nowhere, has no link
/// and serves no listing, is never sent to, and listens on this machine only: no port of
/// it is open to the network.
pub(super) fn publisher(cfg: &ConsoleConfig) -> PublisherConfig {
    if cfg.offline {
        PublisherConfig {
            unlisted: true,
            local_only: true,
            link: None,
            listing: false,
            monitoring: false,
            ..Default::default()
        }
    } else {
        PublisherConfig::default()
    }
}

impl Console {
    /// Starts an offline desk on a recording: at the recording's rate, on the settings
    /// saved with it (or those given), the recording loaded in the soundcheck player,
    /// paused at its start. A plugin its settings name that this machine doesn't have
    /// leaves its slot passing sound through, and is said (`plugins_missing`). A
    /// recording another desk is still making is followed as it grows (§M.36); one a desk
    /// of this program is making is refused.
    pub fn start_offline(o: OfflineConfig) -> io::Result<Console> {
        let bad = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
        let name = o
            .recording
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| bad("recording: a recording's folder".into()))?;
        let root = o
            .recording
            .parent()
            .map(PathBuf::from)
            .ok_or_else(|| bad("recording: a recording's folder".into()))?;
        if crate::record::made_here(&o.recording) {
            return Err(bad(format!(
                "{name} is being recorded by a desk of this program: a desk never follows \
                 its own recording"
            )));
        }
        let session = open_when_there(&o.recording)?;
        let mut settings_error = None;
        let settings = match o.settings {
            Some(s) => Some(s),
            None => recorded_settings(&o.recording).unwrap_or_else(|e| {
                settings_error = Some(e);
                None
            }),
        };
        // As many channels as its settings have (else the usual), and inputs for every
        // track.
        let fresh = ConsoleConfig::default();
        let channels = settings
            .as_ref()
            .map_or(fresh.channels, |s| s.channels.len());
        let inputs = session
            .inputs()
            .last()
            .map_or(fresh.inputs, |&i| (i + 1).max(fresh.inputs));
        let c = Console::start(ConsoleConfig {
            name: o.name.unwrap_or_else(|| "Offline desk".into()),
            channels,
            inputs,
            rate: Some(session.rate),
            block: o.block,
            // (Its own rate wins over one its state folder kept from another recording.)
            state_dir: o.state_dir,
            plugin_host: o.plugin_host,
            card_out: o.card_out,
            recordings: Some(root),
            exports: o.exports,
            versions: o.versions,
            library: o.library,
            token_check: o.token_check,
            secure: o.secure,
            mdns: o.mdns,
            discovery_server: o.discovery_server,
            offline: true,
            mirror: o.mirror,
            ..fresh
        })?;
        let sh = &c.shared;
        if sh.rate != session.rate {
            return Err(bad(format!(
                "the recording's rate is not one a desk runs at ({name})"
            )));
        }
        if let Some(mut s) = settings {
            // Nothing of the live desk's reach: its X32, the clock it followed, and its
            // network endpoints (the same names would be on the network twice; this
            // desk's own are added to it, `endpoint_add`).
            s.x32 = Default::default();
            s.clock = "own".into();
            s.clock_device = String::new();
            s.endpoints.clear();
            s.block = sh.said.block();
            s.rate = None;
            // (Normalised before the desk is taken, the settings before freed after.)
            let (n, outputs) = sh.said.shape();
            let s = s.normalised(n, outputs);
            let old = sh.desk.lock_ok().set_normalised(s, false);
            drop(old);
            sync_plugins(sh, true);
            c.changed();
        }
        if let Some(e) = settings_error {
            let path = o.recording.join(RECORDING_DESK_FILE);
            sh.events.emit(
                "recording_desk_unread",
                "warning",
                &format!(
                    "{name}: the desk's settings saved with it can't be read ({e}): it plays \
                     through this desk's own"
                ),
                json!({"recording": name, "file": path.to_string_lossy(), "error": e}),
            );
        }
        let missing = sh.plugins.load_errors();
        if !missing.is_empty() {
            sh.events.emit(
                "plugins_missing",
                "warning",
                &format!(
                    "{} plugin(s) of the recording's desk could not be loaded here: their \
                     slots pass sound through",
                    missing.len()
                ),
                json!({"plugins": missing}),
            );
        }
        // (Opened where the recording has it, as it loads; else made locally.)
        if let Some(m) = o.mix.as_deref() {
            c.mix_open(Some(m), None)
                .map_err(|e| bad(format!("mix: {e}")))?;
        }
        c.soundcheck(Some(&name)).map_err(bad)?;
        // (On the recording loaded.)
        if let Some(list) = o.edit.as_deref() {
            c.edit_start(list).map_err(|e| bad(format!("edit: {e}")))?;
        }
        Ok(c)
    }

    /// Whether this is an offline desk.
    pub fn offline(&self) -> bool {
        self.shared.cfg.offline
    }

    /// Whether its soundcheck follows a recording another desk is still making
    /// (§M.36): from its load until a look finds the recording finished. A following
    /// desk keeps its mix as a version of its own.
    pub fn following(&self) -> bool {
        self.shared
            .soundcheck
            .lock_ok()
            .as_ref()
            .is_some_and(crate::record::Soundcheck::following)
    }
}

/// The desk's settings saved with the recording in `dir` (`None`: none were). The error: they
/// are there and can't be read.
fn recorded_settings(dir: &Path) -> Result<Option<Settings>, String> {
    match idn_common::fsutil::read_capped(&dir.join(RECORDING_DESK_FILE), DESK_MAX) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// The recording in `dir` opened as it is now ([`Session::open_now`]). One just started
/// by another desk whose files have no sound on the disk yet (its writer puts the first
/// there within about two seconds) is waited for, 5 s at most.
fn open_when_there(dir: &Path) -> io::Result<Session> {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match Session::open_now(dir) {
            Err(_) if Instant::now() < end && idn_library::recording::growing(dir) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            r => return r,
        }
    }
}

/// A recording followed, as the watch last saw it: its folder and name, whether it was
/// being made, its markers, and their file's time and size when they were read.
struct Followed {
    dir: PathBuf,
    name: String,
    following: bool,
    markers: Vec<Marker>,
    stamp: Option<(SystemTime, u64)>,
}

/// A file's time and size (`None`: not there).
fn stamp_of(p: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

/// An offline desk's watch on the recording its soundcheck follows (§M.36), every
/// [`LOOK_EVERY`] until the desk stops: the recording desk's markers read again when
/// their file changes (`marker_added`, `marker_changed`, `marker_deleted` for those new,
/// changed or gone), and `recording_finished {recording, seconds}` once it is followed no
/// more; an edit list opened while it was being made closed at its end.
pub(super) fn watch_following(sh: &Arc<Shared>) {
    let mut seen: Option<Followed> = None;
    while idn_open_protocol::audio::pace::sleep_unless_stopped(LOOK_EVERY, &sh.stop) {
        look_again(sh, &mut seen);
    }
}

/// One look of [`watch_following`].
fn look_again(sh: &Shared, seen: &mut Option<Followed>) {
    let now = sh.soundcheck.lock_ok().as_ref().map(|sc| {
        (
            sc.dir().to_owned(),
            sc.name.clone(),
            sc.following(),
            sc.frames(),
            sc.rate(),
        )
    });
    let Some((dir, name, following, frames, rate)) = now else {
        *seen = None;
        return;
    };
    // (An edit list open here that another machine had open first is closed.)
    super::edit::held_look(sh);
    // (Its desk may only have paused: it ends when its mark goes, or after the library's
    // minute.)
    let following = following || crate::record::making(&dir) == crate::record::Making::Paused;
    if !following {
        // (An edit list opened while it was being made: closed at its end, also when the
        // soundcheck found it finished before this watch first looked.)
        super::edit::finished(sh);
    }
    if seen.as_ref().is_none_or(|f| f.dir != dir) {
        // Newly loaded: its markers as they are now (none of them told again).
        let stamp = stamp_of(&dir.join(markers::FILE));
        let list = MarkerList::load(&dir, rate)
            .map(|l| l.markers)
            .unwrap_or_default();
        *seen = Some(Followed {
            dir,
            name,
            following,
            markers: list,
            stamp,
        });
        return;
    }
    let Some(f) = seen.as_mut().filter(|f| f.following) else {
        return;
    };
    // The recording desk's markers, read again when their file changed (a file that
    // can't be read now is read at the next look).
    let stamp = stamp_of(&f.dir.join(markers::FILE));
    if stamp != f.stamp
        && let Ok(l) = MarkerList::load(&f.dir, rate)
    {
        f.stamp = stamp;
        let told = super::markers::say_changes(sh, &f.name, &f.markers, &l.markers);
        f.markers = l.markers;
        if told {
            sh.version.bump();
        }
    }
    if !following {
        // Finished (or its desk gone): the final length, the markers as they are.
        f.following = false;
        let seconds = frames as f64 / f64::from(rate.max(1));
        sh.events.emit(
            "recording_finished",
            "info",
            &format!("{} is finished ({seconds:.1} s): followed no more", f.name),
            json!({"recording": f.name, "seconds": seconds}),
        );
        sh.version.bump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settings larger than any desk's are refused, not read whole into memory.
    #[test]
    fn a_huge_desk_file_is_refused() {
        let dir = idn_common::testing::TempDir::new("offline-desk-huge");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(recorded_settings(&dir).unwrap().is_none());
        // (With holes: no disk taken.)
        let f = std::fs::File::create(dir.join(RECORDING_DESK_FILE)).unwrap();
        f.set_len(DESK_MAX + 1).unwrap();
        let e = recorded_settings(&dir).unwrap_err();
        assert!(e.contains("larger than"), "{e}");
    }
}
