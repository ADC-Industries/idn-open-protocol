//! The offline desk (§M.33): a second desk that plays a recording through its channels
//! (the soundcheck player its only input) on its own settings, for mixing a service
//! again after it and for exports. It sends nothing to the network and never touches
//! the live desk: its own state folder, its own rate (the recording's), a sound card for
//! listening at most.

use super::{Console, ConsoleConfig, Settings, sync_plugins};
use crate::card::CardOut;
use crate::record::Session;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Publisher, PublisherConfig};
use serde_json::json;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// The desk settings a recording was made with, saved in its folder as it started.
pub const RECORDING_DESK_FILE: &str = "desk.json";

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
    /// Where its exports go; `None`: `exports` in the state folder.
    pub exports: Option<PathBuf>,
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
/// and serves no listing, and is never sent to.
pub(super) fn publisher(cfg: &ConsoleConfig) -> PublisherConfig {
    if cfg.offline {
        PublisherConfig {
            unlisted: true,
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
    /// leaves its slot passing sound through, and is said (`plugins_missing`).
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
        let session = Session::open(&o.recording)?;
        let settings = o.settings.or_else(|| {
            std::fs::read(o.recording.join(RECORDING_DESK_FILE))
                .ok()
                .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
        });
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
            token_check: o.token_check,
            secure: o.secure,
            mdns: o.mdns,
            discovery_server: o.discovery_server,
            offline: true,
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
            s.block = sh.desk.lock_ok().block();
            s.rate = None;
            sh.desk.lock_ok().set(s, false);
            sync_plugins(sh, true);
            c.changed();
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
        c.soundcheck(Some(&name)).map_err(bad)?;
        Ok(c)
    }

    /// Whether this is an offline desk.
    pub fn offline(&self) -> bool {
        self.shared.cfg.offline
    }
}
