//! Voice started: its folder, runtime and store, its certificate and its ways in, for
//! whichever program runs it ([`Start`] says with what; [`Hooks`] is where the program does
//! what is its own on the way).

use crate::ports::{DoorAt, Doors, Ports, certificate};
use crate::{Events, Say};
use idn_voice::data::DataHost;
use idn_voice::model::StartOptions;
use idn_voice::{Host, LinkName, Voice, VoiceConfig};
use std::any::Any;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

/// Voice's runtime's worker threads (its latency was tuned on two of its own).
const VOICE_WORKERS: usize = 2;

/// What one try at starting Voice takes.
pub struct Start {
    /// Its folder, codec and the rest; its programs' address, `idn-codec` and the
    /// certificate's pin are filled in here.
    pub cfg: VoiceConfig,
    /// Where the site's store is kept: Voice's beside it (`voice.redb` in its folder, or the
    /// schema `SCHEMA__voice`). `None`: `voice.redb`.
    pub backend: Option<idn_store::Backend>,
    /// What it asks of the site.
    pub host: Arc<dyn Host>,
    /// Its HTTPS port for handsets on the site's network; `None`: none.
    pub https: Option<SocketAddr>,
    /// Where IDN's link for handsets is served; `None`: nowhere.
    pub door: Option<DoorAt>,
    /// The server name handsets send there.
    pub link_name: LinkName,
    /// Where programs on this machine (its feeds) reach it over plain HTTP: a port of
    /// 127.0.0.1.
    pub local: TcpListener,
    /// Where app data goes; `None`: nobody listens.
    pub data: Option<Arc<dyn DataHost>>,
    /// Voice, messaging or both.
    pub options: StartOptions,
    /// Its log lines.
    pub say: Say,
    /// What of it doesn't run, and that it does again ([`FAILED`](crate::FAILED)).
    pub events: Events,
}

/// What the program does itself while Voice starts. Nothing by default.
pub trait Hooks {
    /// Its store, just opened: what is returned is held while Voice runs.
    fn store(&mut self, _kv: &idn_store::Store) -> Option<Box<dyn Any + Send>> {
        None
    }
    /// Voice made, nobody can reach it yet. An error ends this start.
    fn ready(&mut self, _v: &Voice) -> io::Result<()> {
        Ok(())
    }
}

/// Voice running: its runtime, its link listener and its HTTPS port (either of them tried
/// again while it can't be had, [`Doors`]). Stops when dropped.
pub struct Running {
    /// What the program holds while it runs ([`Hooks::store`]).
    pub kept: Option<Box<dyn Any + Send>>,
    pub voice: Option<Voice>,
    /// Its HTTPS port and its link (§V.14), or why it has them not.
    pub ports: Arc<Ports>,
    /// Held: Voice's tasks run on it and end with it. (Dropped last.)
    pub rt: idn_common::runtime::OwnedRuntime,
    /// What tells when its store (`voice.redb`, or its Postgres schema) has closed.
    pub store: Option<idn_store::Probe>,
    /// Where programs on this machine reach it over plain HTTP.
    pub local: Option<SocketAddr>,
}

impl Drop for Running {
    /// Its recordings finished first, whoever else still holds its hub (its routes in an
    /// HTTP server that stops later): the state folder's files are sent to the store a last
    /// time once this is dropped. The program is told nothing more: this may be dropped in a
    /// call to it.
    fn drop(&mut self) {
        if let Some(v) = &self.voice {
            v.clear_data_host();
            v.hub.finish_recordings();
        }
        self.ports.stop();
    }
}

impl Running {
    /// Its HTTPS port, when it serves one now.
    pub fn port(&self) -> Option<u16> {
        self.ports.https().map(|(p, _)| p)
    }

    /// Why it has no HTTPS port, or isn't on the link, though asked to; `None`: nothing is
    /// wrong now.
    pub fn error(&self) -> Option<String> {
        self.ports.error()
    }

    /// Its routes (the API and the WebSocket).
    pub fn router(&self) -> Option<axum::Router> {
        self.voice.as_ref().map(Voice::router)
    }
}

/// One try at starting Voice ([`Kept`](crate::Kept) makes them).
pub fn start(s: Start, hooks: &mut dyn Hooks) -> io::Result<Running> {
    let Start {
        mut cfg,
        backend,
        host,
        https,
        door,
        link_name,
        local,
        data,
        options,
        say,
        events,
    } = s;
    let rt = idn_common::runtime::build("idn-voice", Some(VOICE_WORKERS))?;
    std::fs::create_dir_all(&cfg.dir)?;
    cfg.codec = idn_common::paths::find_program("idn-codec", false);
    // IEM feeds reach it on loopback, plain HTTP.
    let local_at = local.local_addr()?;
    cfg.feed_url = Some(format!("ws://{local_at}/voice/ws"));
    // HTTPS of its own for handsets on the site's network (a credential never crosses it
    // in the clear), and the link: one self-signed certificate made once in Voice's folder
    // (so the site's backup carries it and its pin outlives restarts), its SHA-256 what
    // handsets pin. Made when either is served: the link needs no HTTPS port (handsets learn
    // its pin from Voice's answers wherever they reach them, `link_cert_sha256`,
    // `link.cert_sha256`).
    // (One that can't be made now is tried again once Voice runs.)
    let tls = (https.is_some() || door.is_some()).then(|| certificate(&cfg.dir));
    // The HTTPS port's pin, told to handsets for it (never where it isn't served: theirs
    // is then another's certificate, a tunnel's or the host program's).
    if https.is_some()
        && let Some(Ok((_, pin))) = &tls
    {
        cfg.cert_sha256 = Some(pin.clone());
    }
    // Voice's tables beside the Site Manager's.
    let redb = cfg.dir.join("voice.redb");
    let kv = match &backend {
        Some(b) => idn_store::Store::open(&b.sibling(&redb, "voice")?)?,
        None => idn_store::Store::open_redb(&redb)?,
    };
    if kv.is_postgres() {
        // Voice that ran on `voice.redb` before: moved in at the first start on Postgres.
        idn_store::snapshot::move_from_redb(&kv, &redb, idn_voice::store::TABLES)?;
    }
    let kept = hooks.store(&kv);
    let store = kv.probe();
    let v = {
        let _g = rt.enter();
        Voice::start_with_store(cfg, kv, host)?
    };
    v.set_data_host(data);
    hooks.ready(&v)?;
    // Before anyone reaches it. (Not kept: it runs on with the switches as they were.)
    if let Err(e) = v.start_options(options) {
        say(&format!(
            "Voice runs with its switches as they were (what it was started with isn't kept: \
             {e})"
        ));
    }
    v.serve_local(local, rt.handle())?;
    // Its HTTPS port, and the link with the same certificate (one pin), whether or not the
    // HTTPS port is served.
    let ports = Arc::<Ports>::default();
    Doors {
        voice: v.clone(),
        https,
        door,
        name: link_name,
        tls: tls.and_then(Result::ok),
        rt: rt.handle().clone(),
        say,
        events,
        ports: ports.clone(),
    }
    .open();
    Ok(Running {
        kept,
        voice: Some(v),
        ports,
        rt,
        store: Some(store),
        local: Some(local_at),
    })
}
