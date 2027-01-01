//! The Voice server: Voice in a program of its own, beside a Site Manager started with
//! `voice: "elsewhere"` ([`run`], or the program `idn-voice-server`).

use crate::back::{Back, Served, StoreSlot};
use crate::data::{ToSite, Waiting};
use crate::keep::{By, Kept, NOT_STARTED, Off};
use crate::ports::DoorAt;
use crate::remote::{Clocks, Now, Remote, SiteSettings, Teller};
use crate::start::{Hooks, Running, Start, start};
use crate::wire::{Loopback, State};
use crate::{Here, Say, VoiceTranscripts};
use idn_common::ports::VOICE_LOCAL;
use idn_common::switches;
use idn_common::sync::LockOk as _;
use idn_store::Backend;
use idn_voice::{LinkName, Voice, VoiceConfig};
use serde_json::{Value, json};
use std::any::Any;
use std::io;
use std::net::{Ipv6Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The wait before the next try at a start, and the most it grows to: its Site Manager may
/// be on its way up.
const RETRY: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(30));

/// What the Voice server is started with.
#[derive(Debug, Clone)]
pub struct Config {
    /// The Site Manager's folder: Voice's is `voice/` in it, the same one a Site Manager that
    /// runs Voice itself uses. Nothing else in it is read, or written.
    pub dir: PathBuf,
    /// Voice's HTTPS port for handsets; `None`: none.
    pub https: Option<SocketAddr>,
    /// The UDP address of IDN's link for handsets, Voice's own; `None`: none.
    pub link: Option<SocketAddr>,
    /// Where that link is reached from outside (`host:port`, the port as forwarded); empty: at
    /// the site's own outside addresses, with the link's port.
    pub link_public: Vec<String>,
    /// The port on 127.0.0.1 where programs on this machine reach Voice over plain HTTP; 0: a
    /// free one. `None`: 29205, or a free one while that is another program's.
    pub local_port: Option<u16>,
    /// Where the Site Manager's store is kept: Voice's is beside it. `None`: `voice.redb`.
    pub backend: Option<Backend>,
    /// The endpoint of the Node its channels' programs use ([`VoiceConfig::node`]); `None`: as
    /// this program's environment says.
    pub node: Option<String>,
    /// The name its log lines start with; `None`: no prefix.
    pub log_name: Option<String>,
    /// How transcripts of its recordings are made on request, in a build that can.
    pub transcripts: VoiceTranscripts,
    /// How its Site Manager is asked, and how long the last answer is believed.
    pub site: SiteSettings,
    /// How long Voice may take to start, tried again meanwhile, before the site's event log is
    /// told that it couldn't ([`By::quiet`]).
    pub start_told: Duration,
}

impl Config {
    /// The defaults, beside the Site Manager whose folder is `dir`: HTTPS and the link on
    /// port 29203 of every address. (Voice, messaging or both: as the Site Manager is
    /// started.)
    pub fn new(dir: impl Into<PathBuf>) -> Config {
        let all = SocketAddr::from((Ipv6Addr::UNSPECIFIED, idn_common::ports::SITE_VOICE));
        Config {
            dir: dir.into(),
            https: Some(all),
            link: Some(all),
            link_public: Vec::new(),
            local_port: None,
            backend: None,
            node: None,
            log_name: None,
            transcripts: VoiceTranscripts::default(),
            site: SiteSettings::default(),
            start_told: Duration::from_secs(30),
        }
    }

    /// The defaults with what the environment sets (`IDN_VOICE_HTTPS`, `IDN_VOICE_LINK`,
    /// `IDN_VOICE_LINK_PUBLIC`, `IDN_VOICE_LOCAL_PORT`, `IDN_VOICE_SITE_AWAY_S`,
    /// `IDN_VOICE_SITE_REFRESH_S`, `IDN_VOICE_SITE_RECORD_TRIES`, `IDN_VOICE_START_TOLD_S`,
    /// `IDN_VOICE_TRANSCRIPT_…`, `IDN_STORE` and what goes with it). A value that can't be read is
    /// an error that names its variable.
    pub fn from_env(dir: impl Into<PathBuf>) -> io::Result<Config> {
        let mut c = Config::new(dir);
        c.https = address("IDN_VOICE_HTTPS", c.https)?;
        let beside = c.https.map_or(idn_common::ports::SITE_VOICE, |a| a.port());
        let default = SocketAddr::from((Ipv6Addr::UNSPECIFIED, beside));
        c.link = address("IDN_VOICE_LINK", Some(default))?;
        if let Some(v) = switches::value("IDN_VOICE_LINK_PUBLIC") {
            c.link_public = v
                .split(',')
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Some(p) = number("IDN_VOICE_LOCAL_PORT")? {
            let port = u16::try_from(p)
                .map_err(|_| idn_common::err::invalid_input("IDN_VOICE_LOCAL_PORT: no port"))?;
            c.local_port = Some(port);
        }
        c.transcripts = VoiceTranscripts::from_env();
        if let Some(s) = number("IDN_VOICE_SITE_AWAY_S")? {
            c.site.away = (s > 0).then(|| Duration::from_secs(s));
        }
        if let Some(s) = number("IDN_VOICE_SITE_REFRESH_S")? {
            c.site.refresh = Duration::from_secs(s.max(1));
        }
        if let Some(n) = number("IDN_VOICE_SITE_RECORD_TRIES")? {
            c.site.record_tries = u32::try_from(n.max(1)).unwrap_or(u32::MAX);
        }
        if let Some(s) = number("IDN_VOICE_START_TOLD_S")? {
            c.start_told = Duration::from_secs(s);
        }
        c.backend = Some(Backend::from_env(&c.dir.join("site.redb"))?.program("idn-voice-server"));
        Ok(c)
    }
}

/// A listening address: `ADDR:PORT`, a port alone (every address) or `off`; unset: `default`.
fn address(name: &str, default: Option<SocketAddr>) -> io::Result<Option<SocketAddr>> {
    let Some(v) = switches::value(name).filter(|v| !v.trim().is_empty()) else {
        return Ok(default);
    };
    let v = v.trim();
    if v == "none" {
        return Ok(None);
    }
    if let Ok(port) = v.parse::<u16>()
        && port != 0
    {
        return Ok(Some(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))));
    }
    if switches::says_off(v) {
        return Ok(None);
    }
    v.parse().map(Some).map_err(|_| {
        idn_common::err::invalid_input(format!("{name}: {v:?}: ADDR:PORT, a port, or off"))
    })
}

fn number(name: &str) -> io::Result<Option<u64>> {
    let Some(v) = switches::value(name).filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    v.trim()
        .parse()
        .map(Some)
        .map_err(|_| idn_common::err::invalid_input(format!("{name}: {v:?}: not a number")))
}

/// Voice in this program, until it is stopped ([`Server::stop`]) or dropped.
pub struct Server {
    kept: Option<Kept<Running>>,
    remote: Remote,
    asks: Option<std::thread::JoinHandle<()>>,
    /// Where its Site Manager asks it.
    back: Option<Served>,
    /// Voice's folder is this one's alone; let go last.
    _one: Option<std::fs::File>,
}

/// Voice started as `cfg` says, and kept: a start that fails for a reason that passes by
/// itself is tried again until it works. It starts without its Site Manager, with what it last
/// knew of the site; the very first time it waits until the Site Manager has answered once. An
/// error: a setting that can't be, a folder that can't be written, or one that another Voice
/// server runs on (`in_use`; nothing in it is touched then).
pub fn run(cfg: Config) -> io::Result<Server> {
    let name = cfg.log_name.clone();
    let say: Say = Arc::new(move |msg: &str| {
        idn_common::log::log_as(name.as_deref(), &format!("voice server: {msg}"));
    });
    let dir = cfg.dir.join("voice");
    idn_common::fsutil::private_dir(&dir)?;
    // (Before anything there is read or written.)
    let one = crate::one::take(&dir)?;
    let clocks = Clocks::real();
    let steady = clocks.steady.clone();
    let remote = Remote::open(
        &dir,
        Box::new(Loopback::new(&dir)),
        cfg.site.clone(),
        clocks,
        say.clone(),
        cfg.link_public.clone(),
    );
    remote.set_link_port(cfg.link.map_or(0, |a| a.port()));
    // (Whether it answers or not: Voice starts with what is known. What waits for it is handed
    // over beside that.)
    remote.look_only();
    let asks = remote.start()?;
    let tells = remote.clone();
    let by = By {
        program: "the Voice server",
        say: say.clone(),
        // (Into the site's event log, once the Site Manager takes it: this program has none.)
        events: Arc::new(move |level: &str, text: &str, fields: Value| {
            tells.event(level, text, fields);
        }),
        quiet: cfg.start_told,
    };
    let (waiting, store) = (Arc::new(Waiting::new(steady)), StoreSlot::default());
    let tries = {
        let each = Tries {
            cfg,
            remote: remote.clone(),
            by: by.clone(),
            waiting: waiting.clone(),
            store: store.clone(),
        };
        move || each.one()
    };
    let tells = remote.clone();
    let told = move |r: Result<&Running, &Off>| {
        tells.tell(match r {
            Ok(running) => teller(running),
            Err(off) => Some(off_teller(off.clone())),
        });
    };
    let kept = Kept::start(Box::new(tries), Box::new(told), by, RETRY);
    // (What a first start waits for: the site known. Not for as long as the waits have grown.)
    let waits = kept.view();
    remote.on_answer(Box::new(move || waits.try_now()));
    let runs = kept.view();
    remote.on_options(Box::new(move |options| {
        // (Not under the lock of what is kept: it writes to the store.)
        let v = runs.with(|r| r.voice.clone()).flatten()?;
        Some(v.start_options(options).map(drop))
    }));
    let served = Back::new(&kept, remote.clone(), waiting, store, &dir).serve();
    let mut server = Server {
        kept: Some(kept),
        remote,
        asks: Some(asks),
        back: None,
        _one: one,
    };
    // (Not without it: the address phones were given is the Site Manager's.)
    server.back = Some(served?);
    Ok(server)
}

/// What each try at a start takes.
struct Tries {
    cfg: Config,
    remote: Remote,
    by: By,
    waiting: Arc<Waiting>,
    store: StoreSlot,
}

impl Tries {
    fn one(&self) -> io::Result<Running> {
        let cfg = &self.cfg;
        let known = self.remote.link_name().zip(self.remote.options());
        let Some((link_name, options)) = known else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the Site Manager hasn't answered yet, and nothing is known of the site (it is \
                 started with voice \"elsewhere\" on the same folder)",
            ));
        };
        let mut voice = VoiceConfig::new(cfg.dir.join("voice"));
        voice.log_name = cfg.log_name.clone();
        voice.node = cfg.node.clone();
        let how = Start {
            cfg: voice,
            backend: cfg.backend.clone(),
            host: Arc::new(self.remote.clone()),
            https: cfg.https,
            door: cfg.link.map(DoorAt::Own),
            link_name: link_name.map_or(LinkName::None, LinkName::Told),
            local: local(cfg.local_port, &self.by.say)?,
            data: Some(Arc::new(ToSite::start(
                self.remote.clone(),
                self.waiting.clone(),
            )?)),
            options,
            say: self.by.say.clone(),
            events: self.by.events.clone(),
        };
        start(how, &mut Starts(self))
    }
}

/// The port of 127.0.0.1 for programs on this machine: `port`, or 29205, or else a free one.
fn local(port: Option<u16>, say: &Say) -> io::Result<TcpListener> {
    let at = |port: u16| TcpListener::bind(("127.0.0.1", port));
    if let Some(port) = port {
        return idn_common::soon::bind_soon(|| at(port));
    }
    idn_common::soon::bind_soon(|| at(VOICE_LOCAL)).or_else(|e| {
        say(&format!(
            "port {VOICE_LOCAL} on 127.0.0.1 can't be had ({e}): a free one instead"
        ));
        at(0)
    })
}

/// What this program does itself while Voice starts.
struct Starts<'a>(&'a Tries);

impl Hooks for Starts<'_> {
    fn store(&mut self, kv: &idn_store::Store) -> Option<Box<dyn Any + Send>> {
        *self.0.store.lock_ok() = Some(kv.clone());
        Some(Box::new(Held(self.0.store.clone())))
    }

    fn ready(&mut self, v: &Voice) -> io::Result<()> {
        // The removed users are forgotten before anyone reaches Voice.
        self.0.remote.settle(&v.hub)?;
        #[cfg(feature = "transcripts")]
        match crate::transcripts::transcriber(&self.0.cfg.transcripts, &self.0.cfg.dir) {
            Ok(t) => v.set_transcriber(Some(t)),
            Err(e) => (self.0.by.say)(&format!("Voice's transcripts off ({e})")),
        }
        Ok(())
    }
}

/// Voice's store in its slot while Voice runs.
struct Held(StoreSlot);

impl Drop for Held {
    fn drop(&mut self) {
        let kv = self.0.lock_ok().take();
        drop(kv);
    }
}

/// Says how `running` is, as often as it is asked, while it runs.
fn teller(running: &Running) -> Option<Teller> {
    let v = running.voice.as_ref()?;
    let (hub, urls) = (Arc::downgrade(&v.hub), v.cfg.urls.clone());
    let (ports, local) = (running.ports.clone(), running.local);
    Some(Box::new(move || {
        let hub = hub.upgrade()?;
        let mut here = Here::of(&hub, ports.https(), &urls);
        here.local = local.map(|a| format!("http://{a}/voice"));
        let s = hub.settings();
        Some(Now {
            here: Some(here),
            state: State {
                error: ports.trouble().map(str::to_owned),
                data_timeout_s: s.data_timeout_s,
                data_max_bytes: s.data_max_bytes,
                health: Some(crate::health::VoiceHealth::now(&hub)),
                ..Default::default()
            },
        })
    }))
}

/// Says that Voice doesn't run, and when it is tried again.
fn off_teller(off: Off) -> Teller {
    Box::new(move || {
        Some(Now {
            here: None,
            state: State {
                error: Some(NOT_STARTED.to_owned()),
                retry_at_ms: off.next_ms(),
                ..Default::default()
            },
        })
    })
}

impl Server {
    /// How it is: `{running, retry_at_ms, problems, site}`, `problems` by the names a Site
    /// Manager's health uses (`not_started`, `https_off`, `link_off`) and `site_away`; `site`
    /// as [`Remote::state`]. No error's text: it may name the database ([`error`](Self::error)).
    pub fn health(&self) -> Value {
        let off = self.kept.as_ref().and_then(Kept::off);
        let mut problems: Vec<&str> = Vec::new();
        if off.is_some() {
            problems.push(NOT_STARTED);
        }
        problems.extend(self.with(|r| r.ports.trouble()).flatten());
        problems.extend(self.remote.problem());
        json!({
            "running": self.voice().is_some(),
            "retry_at_ms": off.and_then(|o| o.next_ms()),
            "problems": problems,
            "site": self.remote.state(),
        })
    }

    /// Why Voice doesn't run, or runs without its HTTPS port or its link: for the log and the
    /// program that runs it.
    pub fn error(&self) -> Option<String> {
        match self.kept.as_ref()?.off() {
            Some(off) => Some(off.error),
            None => self.with(Running::error).flatten(),
        }
    }

    /// Where it is, as its Site Manager is told; `None`: it doesn't run now.
    pub fn here(&self) -> Option<Here> {
        let tell = self.with(teller).flatten()?;
        tell()?.here
    }

    /// The Voice that runs now.
    pub fn voice(&self) -> Option<Voice> {
        self.with(|r| r.voice.clone()).flatten()
    }

    fn with<T>(&self, f: impl FnOnce(&Running) -> T) -> Option<T> {
        self.kept.as_ref()?.with(f)
    }

    /// Stops it: its recordings finished, its store closed, what waits for the Site Manager
    /// handed over if it answers, else kept for the next start. Waits for all of it.
    pub fn stop(self) {}
}

impl Drop for Server {
    fn drop(&mut self) {
        // (Voice first: its last audit records are handed over too, and who is connected
        // through the Site Manager hears that it stops.)
        drop(self.kept.take());
        drop(self.back.take());
        self.remote.close();
        if let Some(t) = self.asks.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without its Site Manager ever having answered it doesn't start, says so, and stops.
    #[test]
    fn it_waits_for_its_first_answer() {
        let dir = idn_common::testing::TempDir::new("idn-voice-server");
        let mut cfg = Config::new(dir.join("site"));
        (cfg.https, cfg.link) = (None, None);
        let s = run(cfg).unwrap();
        let h = s.health();
        assert_eq!(h["running"], false);
        assert_eq!(h["problems"], json!([NOT_STARTED]));
        assert_eq!(h["site"]["reached"], false);
        assert!(h["retry_at_ms"].is_u64());
        assert!(s.error().unwrap().contains("elsewhere"));
        assert!(s.here().is_none());
        // Said to be there while it is, for its Site Manager.
        let said = dir.join("site/voice").join(crate::wire::SERVER_FILE);
        assert!(said.is_file());
        s.stop();
        assert!(!said.exists());
    }

    /// One Voice server a folder: a second one says so and touches nothing there. What another
    /// program wrote about itself since stays when the first stops, and the folder is free then.
    #[test]
    fn a_second_one_on_its_folder_leaves_it_alone() {
        let dir = idn_common::testing::TempDir::new("idn-voice-server-two");
        let site = dir.join("site");
        let start = || {
            let mut cfg = Config::new(&site);
            (cfg.https, cfg.link) = (None, None);
            run(cfg)
        };
        let first = start().unwrap();
        assert!(crate::runs_on(&site));
        first.remote.event("error", "it waits", json!({}));
        let voice = site.join("voice");
        let files = [
            voice.join(crate::wire::SERVER_FILE),
            voice.join(crate::queue::FILE),
        ];
        // (Written anew, the queue would lose this.)
        let mut queue = std::fs::OpenOptions::new()
            .append(true)
            .open(&files[1])
            .unwrap();
        std::io::Write::write_all(&mut queue, b"no record\n").unwrap();
        let now = || files.each_ref().map(|f| std::fs::read(f).unwrap());
        let before = now();
        let e = start().err().expect("a second one");
        assert_eq!(idn_common::code::code_of(&e), idn_common::code::Code::InUse);
        // (The first one goes on, and may have put something in.)
        let after = now();
        assert_eq!(after[0], before[0]);
        assert!(after[1].starts_with(&before[1]));
        std::fs::write(&files[0], "another's").unwrap();
        first.stop();
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"another's");
        assert!(!crate::runs_on(&site));
        start().unwrap().stop();
    }
}
