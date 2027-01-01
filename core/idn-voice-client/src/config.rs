//! What a client is given: where the server is (QUIC on the link, the WebSocket), how to
//! trust it (each one's certificate SHA-256), who it is (the credential), and a session to
//! resume. From JSON for the C ABI; the enrolment answer's fields keep their names
//! (`urls`, `cert_sha256`, `link`, `link_cert_sha256`, `link_server_name`), so an app may
//! pass it as it came, with the credential; so do the Site Manager's `GET /api/v1/voice`
//! answer's (`https`, `cert_sha256`, `link` as an object), with a site token as the
//! credential.

use idn_nat::upgrade::BusyTimings;
use idn_voice_audio::hello as H;
use serde_json::Value;
use std::time::Duration;

/// How the client reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportChoice {
    /// QUIC first, the WebSocket when it doesn't connect (the default).
    #[default]
    Auto,
    /// QUIC only.
    Quic,
    /// The WebSocket only.
    WebSocket,
}

/// The site's Voice latency mode (`hello`'s `latency`; idn-voice.md §V.13.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Latency {
    /// 20 ms frames, sound on the reliable stream or the WebSocket.
    #[default]
    Standard,
    /// 10 ms frames and a shorter jitter buffer, still reliable.
    Low,
    /// As `Low`, sound as QUIC datagrams on the link (no hold, no resend).
    Datagram,
}

impl Latency {
    pub fn name(self) -> &'static str {
        match self {
            Latency::Standard => "standard",
            Latency::Low => "low",
            Latency::Datagram => "datagram",
        }
    }

    /// As `hello` writes it; `None` for a name not known.
    pub fn from_name(s: &str) -> Option<Latency> {
        match s {
            "standard" => Some(Latency::Standard),
            "low" => Some(Latency::Low),
            "datagram" => Some(Latency::Datagram),
            _ => None,
        }
    }
}

/// A session to come back to: the newest `resume` token of a `hello`, and `have` (the
/// last `seq` received from each talker, `TALKER:SEQ,…`). An app that restarts within the
/// site's `resume_s` keeps its channels and gets what it missed.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ResumeState {
    pub token: String,
    pub have: String,
}

impl std::fmt::Debug for ResumeState {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self { token: _, have } = self;
        f.debug_struct("ResumeState")
            .field("token", &idn_common::secret::Hidden)
            .field("have", have)
            .finish()
    }
}

/// A client's configuration (see [`Config::from_json`] for the JSON).
#[derive(Clone)]
pub struct Config {
    /// Who the client is: a handset's credential (`idnv1.<id>.<secret>`), a program's API
    /// key, or a Site Manager site token for Voice (`idn1.…`, audience engine
    /// `app:voice`): sent as the WebSocket's `Authorization: Bearer` and as the QUIC
    /// sign-in's `credential`.
    pub credential: String,
    /// The link's addresses for QUIC (`host:port`, UDP), tried in order.
    pub link: Vec<String>,
    /// The SHA-256 of the link listener's leaf certificate. QUIC is tried only with it.
    pub link_cert_sha256: Option<[u8; 32]>,
    /// The TLS server name sent on the link (the site's name, `<32 hex>.site.idn`, as
    /// the enrolment answer and the Site Manager's answer give it): on a UDP port several
    /// sites share it picks this site's Voice. `None`: `hello`'s (`link.quic.server_name`),
    /// else the address's host. Only a name: the server is trusted by its pin alone.
    pub link_server_name: Option<String>,
    /// When the link's port, having no room now (a door closes the connection as busy,
    /// or refuses it), is tried again: soon and at random within these waits, a few times
    /// in a row, before that counts as QUIC failing (1–5 s, then 2–10 s, 5 times).
    pub link_busy: BusyTimings,
    /// The WebSocket's addresses (`wss://…/voice/ws`), tried in order.
    pub urls: Vec<String>,
    /// The SHA-256 of the HTTPS port's leaf certificate; `None`: public authorities.
    pub cert_sha256: Option<[u8; 32]>,
    pub resume: Option<ResumeState>,
    /// The app's name and version (the WebSocket's User-Agent, the QUIC sign-in's).
    pub app: String,
    pub app_version: String,
    pub transport: TransportChoice,
    /// Until the first `hello` tells them: how long QUIC may take to connect, how often
    /// it is tried again while on the WebSocket, and its keep-alive.
    pub link_connect_ms: u64,
    pub link_retry_s: u64,
    pub link_keepalive_ms: u64,
    /// How long a WebSocket may take to connect and say `hello`.
    pub ws_connect_ms: u64,
    /// While reconnecting, a fresh try starts this often while the earlier ones still
    /// wait (at most three at once), so a try begun while the network was gone doesn't
    /// hold the session for its whole timeout once it's back. 0: one try at a time.
    pub retry_overlap_ms: u64,
    /// How long the server may take to answer after [`Client::awake`](crate::Client::awake)
    /// before the link counts as dead, ms (200–30,000; 1,500), beside the time what was sent
    /// ahead takes on a slow uplink.
    pub awake_ms: u64,
    /// How much of a talk is kept while the link is down, seconds (0–300): sent when it
    /// comes back. Past it the oldest goes.
    pub hold_mic_s: u64,
    /// How long a command (a call, an answer, a hang-up, any other but a message, an SOS,
    /// a join or a leave) may wait to be sent, seconds (1–3,600; 30): one that waited
    /// longer (the link down) is dropped when it would go, not sent late, and an
    /// [`Event::Error`](crate::Event::Error) with its `t` as `what` says so. Joins and
    /// leaves are never dropped (the session puts the channels right after a reconnect).
    pub hold_cmd_s: u64,
    /// The same for a text message, seconds (1–86,400; 600).
    pub hold_message_s: u64,
    /// The same for an SOS, seconds (1–86,400; 3,600; at least `hold_cmd_s` and
    /// `hold_message_s`: an SOS never goes before the others).
    pub hold_sos_s: u64,
    /// Commands waiting kept at most (1–10,000; 100; joins and leaves not counted): past
    /// it the oldest goes, an SOS only when no other is left, told as for `hold_cmd_s`.
    pub hold_cmds: u64,
    /// The loss the microphone's Opus plans its in-band FEC for, % (0–50; 0: no FEC).
    /// Each packet then carries a coarse copy of the one before, so a frame the server
    /// dropped is rebuilt from the next. Opus adds it only from about 10 % on, out of
    /// the same 24 kbit/s.
    pub fec_loss_pct: u8,
    /// Whether what others say is decoded for [`Client::pull_speaker_f32`](crate::Client::pull_speaker_f32)
    /// (true by default). False for an app that only talks (talkback): sound that comes
    /// is let go at once, and the speaker stays silent.
    pub listen: bool,
    /// Whether the credential may go over plain `ws://` (`http://`) to another machine
    /// (false by default). Off, such `urls` are left out by [`Config::check`] and never
    /// dialled, so the credential crosses the network only inside TLS (QUIC, `wss://`);
    /// a loopback address (`localhost`, `127.0.0.0/8`, `::1`) is taken either way. On
    /// only for a site that allows plain handsets on a network the app trusts.
    pub allow_plain: bool,
}

impl std::fmt::Debug for Config {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            credential: _,
            link,
            link_cert_sha256,
            link_server_name,
            link_busy,
            urls,
            cert_sha256,
            resume,
            app,
            app_version,
            transport,
            link_connect_ms,
            link_retry_s,
            link_keepalive_ms,
            ws_connect_ms,
            retry_overlap_ms,
            awake_ms,
            hold_mic_s,
            hold_cmd_s,
            hold_message_s,
            hold_sos_s,
            hold_cmds,
            fec_loss_pct,
            listen,
            allow_plain,
        } = self;
        f.debug_struct("Config")
            .field("credential", &idn_common::secret::Hidden)
            .field("link", link)
            .field("link_cert_sha256", link_cert_sha256)
            .field("link_server_name", link_server_name)
            .field("link_busy", link_busy)
            .field("urls", urls)
            .field("cert_sha256", cert_sha256)
            .field("resume", resume)
            .field("app", app)
            .field("app_version", app_version)
            .field("transport", transport)
            .field("link_connect_ms", link_connect_ms)
            .field("link_retry_s", link_retry_s)
            .field("link_keepalive_ms", link_keepalive_ms)
            .field("ws_connect_ms", ws_connect_ms)
            .field("retry_overlap_ms", retry_overlap_ms)
            .field("awake_ms", awake_ms)
            .field("hold_mic_s", hold_mic_s)
            .field("hold_cmd_s", hold_cmd_s)
            .field("hold_message_s", hold_message_s)
            .field("hold_sos_s", hold_sos_s)
            .field("hold_cmds", hold_cmds)
            .field("fec_loss_pct", fec_loss_pct)
            .field("listen", listen)
            .field("allow_plain", allow_plain)
            .finish()
    }
}

impl Config {
    /// A configuration with this credential and the defaults (no addresses yet).
    pub fn new(credential: &str) -> Config {
        Config {
            credential: credential.to_owned(),
            link: Vec::new(),
            link_cert_sha256: None,
            link_server_name: None,
            link_busy: BusyTimings::default(),
            urls: Vec::new(),
            cert_sha256: None,
            resume: None,
            app: String::new(),
            app_version: String::new(),
            transport: TransportChoice::Auto,
            link_connect_ms: H::LINK_CONNECT_MS.default as u64,
            link_retry_s: H::LINK_RETRY_S.default as u64,
            link_keepalive_ms: H::LINK_KEEPALIVE_MS.default as u64,
            ws_connect_ms: 10_000,
            retry_overlap_ms: 3_000,
            awake_ms: 1_500,
            hold_mic_s: 30,
            hold_cmd_s: 30,
            hold_message_s: 600,
            hold_sos_s: 3_600,
            hold_cmds: 100,
            fec_loss_pct: 10,
            listen: true,
            allow_plain: false,
        }
    }

    /// From the Site Manager's `GET /api/v1/voice` answer (where Voice is: `https`,
    /// `cert_sha256`, `link` with its `port`, `addrs` and `cert_sha256`) and a credential
    /// (a site token for Voice, `idn1.…`). The rest as [`Config::from_json`]'s defaults;
    /// an answer saying Voice is off (`"enabled": false`) is refused.
    pub fn from_voice_info(info: &str, credential: &str) -> Result<Config, String> {
        let mut v: Value = serde_json::from_str(info).map_err(|e| format!("voice: {e}"))?;
        if !v.is_object() {
            return Err("voice: not a JSON object".into());
        }
        if v["enabled"].as_bool() == Some(false) {
            return Err("voice: Voice is off on this site".into());
        }
        v["credential"] = Value::String(credential.to_owned());
        Config::from_value(v)
    }

    /// From JSON (fields not named here are ignored, so an enrolment answer may be
    /// passed as it is):
    ///
    /// ```json
    /// {"credential": "idnv1.h4kq2x7ma.n3…",
    ///  "link": ["192.168.1.5:29206"], "link_cert_sha256": "3F:1A:…",
    ///  "link_server_name": "3f1a…(32 hex).site.idn",
    ///  "urls": ["https://192.168.1.5:29203/voice"], "cert_sha256": "3F:1A:…",
    ///  "resume": "q3…", "have": "17:204,22:9",
    ///  "app": "Fleet Driver", "version": "2.4.0",
    ///  "transport": "auto", "link_connect_ms": 3000, "link_retry_s": 60,
    ///  "link_keepalive_ms": 5000, "ws_connect_ms": 10000, "retry_overlap_ms": 3000,
    ///  "awake_ms": 1500, "hold_mic_s": 30, "hold_cmd_s": 30, "hold_message_s": 600, "hold_sos_s": 3600,
    ///  "hold_cmds": 100, "fec_loss_pct": 10, "listen": true, "allow_plain": false,
    ///  "link_busy_first_ms": [1000, 5000], "link_busy_then_ms": [2000, 10000],
    ///  "link_busy_tries": 5}
    /// ```
    ///
    /// `urls` may be the enrolment's base addresses (`https://…/voice`) or WebSocket ones
    /// (`wss://…/voice/ws`); `http://`/`ws://` to another machine only with
    /// `"allow_plain": true` (where the site allows plain handsets), else left out.
    /// Fingerprints: 64 hex digits, colons optional, any case.
    ///
    /// The Site Manager's `GET /api/v1/voice` answer is read too: `https` (Voice's HTTPS
    /// origin, `https://HOST:PORT`; its `/voice` added) joins `urls`, and `link` may be
    /// its object, `{"port", "addrs", "cert_sha256", "server_name"}`: the addresses (and the
    /// port on each `urls` host) for QUIC, its certificate's SHA-256 as `link_cert_sha256`
    /// and its server name as `link_server_name` unless those are given.
    pub fn from_json(text: &str) -> Result<Config, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("config: {e}"))?;
        if !v.is_object() {
            return Err("config: not a JSON object".into());
        }
        Config::from_value(v)
    }

    fn from_value(v: Value) -> Result<Config, String> {
        let credential = v["credential"].as_str().unwrap_or_default();
        let mut c = Config::new(credential);
        c.urls = strings(&v["urls"], "urls")?;
        for origin in strings(&v["https"], "https")? {
            let origin = origin.trim().trim_end_matches('/');
            // An origin alone is Voice's HTTPS port: Voice is under /voice there.
            let bare = origin
                .split_once("://")
                .is_some_and(|(_, rest)| !rest.contains('/'));
            let url = if bare {
                format!("{origin}/voice")
            } else {
                origin.to_owned()
            };
            if !c.urls.contains(&url) {
                c.urls.push(url);
            }
        }
        c.link_cert_sha256 = cert_fingerprint(&v["link_cert_sha256"], "link_cert_sha256")?;
        c.link_server_name = name(&v["link_server_name"], "link_server_name")?;
        match &v["link"] {
            l @ Value::Object(_) => {
                c.link = strings(&l["addrs"], "link.addrs")?;
                if let Some(port) = l["port"].as_u64().filter(|p| (1..=65_535).contains(p)) {
                    for u in c.urls.iter().filter_map(|u| websocket_url(u)) {
                        let Some(u) = parse_url(&u) else { continue };
                        let a = if u.host.contains(':') {
                            format!("[{}]:{port}", u.host)
                        } else {
                            format!("{}:{port}", u.host)
                        };
                        if !c.link.contains(&a) {
                            c.link.push(a);
                        }
                    }
                }
                if c.link_cert_sha256.is_none() {
                    c.link_cert_sha256 = cert_fingerprint(&l["cert_sha256"], "link.cert_sha256")?;
                }
                if c.link_server_name.is_none() {
                    c.link_server_name = name(&l["server_name"], "link.server_name")?;
                }
            }
            l => c.link = strings(l, "link")?,
        }
        c.cert_sha256 = cert_fingerprint(&v["cert_sha256"], "cert_sha256")?;
        if let Some(token) = v["resume"].as_str().filter(|t| !t.is_empty()) {
            c.resume = Some(ResumeState {
                token: token.to_owned(),
                have: v["have"].as_str().unwrap_or_default().to_owned(),
            });
        }
        c.app = v["app"].as_str().unwrap_or_default().to_owned();
        c.app_version = v["version"].as_str().unwrap_or_default().to_owned();
        c.transport = match v["transport"].as_str().unwrap_or("auto") {
            "auto" => TransportChoice::Auto,
            "quic" => TransportChoice::Quic,
            "websocket" => TransportChoice::WebSocket,
            t => return Err(format!("transport: auto, quic or websocket, not {t:?}")),
        };
        let num = |key: &str, default: u64| -> Result<u64, String> {
            match &v[key] {
                Value::Null => Ok(default),
                n => n.as_u64().ok_or_else(|| format!("{key}: a whole number")),
            }
        };
        c.link_connect_ms = num("link_connect_ms", c.link_connect_ms)?;
        c.link_retry_s = num("link_retry_s", c.link_retry_s)?;
        c.link_keepalive_ms = num("link_keepalive_ms", c.link_keepalive_ms)?;
        c.ws_connect_ms = num("ws_connect_ms", c.ws_connect_ms)?;
        c.retry_overlap_ms = num("retry_overlap_ms", c.retry_overlap_ms)?;
        c.awake_ms = num("awake_ms", c.awake_ms)?;
        c.hold_mic_s = num("hold_mic_s", c.hold_mic_s)?;
        c.hold_cmd_s = num("hold_cmd_s", c.hold_cmd_s)?;
        c.hold_message_s = num("hold_message_s", c.hold_message_s)?;
        c.hold_sos_s = num("hold_sos_s", c.hold_sos_s)?;
        c.hold_cmds = num("hold_cmds", c.hold_cmds)?;
        c.fec_loss_pct = num("fec_loss_pct", c.fec_loss_pct as u64)?.min(255) as u8;
        let window = |key: &str, default: (Duration, Duration)| match &v[key] {
            Value::Null => Ok(default),
            Value::Array(a) if a.len() == 2 => match (a[0].as_u64(), a[1].as_u64()) {
                (Some(least), Some(most)) => {
                    Ok((Duration::from_millis(least), Duration::from_millis(most)))
                }
                _ => Err(format!("{key}: [least, most] in ms")),
            },
            _ => Err(format!("{key}: [least, most] in ms")),
        };
        c.link_busy = BusyTimings {
            first: window("link_busy_first_ms", c.link_busy.first)?,
            then: window("link_busy_then_ms", c.link_busy.then)?,
            tries: num("link_busy_tries", c.link_busy.tries.into())?.min(u32::MAX.into()) as u32,
        };
        c.listen = match &v["listen"] {
            Value::Null => true,
            Value::Bool(b) => *b,
            _ => return Err("listen: true or false".into()),
        };
        c.allow_plain = match &v["allow_plain"] {
            Value::Null => false,
            Value::Bool(b) => *b,
            _ => return Err("allow_plain: true or false".into()),
        };
        c.check()?;
        Ok(c)
    }

    /// Checked as [`Client::connect`](crate::Client::connect) takes it: a credential, an
    /// address for each transport chosen, timings in range. `urls` become WebSocket ones;
    /// plain ones to another machine are left out unless [`Config::allow_plain`].
    pub fn check(&mut self) -> Result<(), String> {
        let cred = self.credential.trim();
        // (A site token may be up to 4,096 characters.)
        if cred.is_empty() || cred.len() > 4096 || cred.chars().any(|c| c.is_control()) {
            return Err("credential: missing or not one".into());
        }
        self.credential = cred.to_owned();
        for l in &self.link {
            if split_host_port(l).is_none() {
                return Err(format!("link: {l:?} is not host:port"));
            }
        }
        if let Some(n) = self.link_server_name.take() {
            let checked = server_name(&n)
                .ok_or_else(|| format!("link_server_name: {n:?} is not a host name"))?;
            self.link_server_name = Some(checked);
        }
        self.urls = self
            .urls
            .iter()
            .map(|u| websocket_url(u).ok_or_else(|| format!("urls: {u:?} is not an address")))
            .collect::<Result<_, _>>()?;
        // The credential never in the clear on the network.
        let given = self.urls.len();
        if !self.allow_plain {
            self.urls.retain(|u| may_carry_credential(u));
        }
        let plain_left_out = if self.urls.len() < given {
            " (plain ws:// to another machine would carry the credential in the clear: \
             give https/wss addresses, or allow_plain)"
        } else {
            ""
        };
        let quic = !self.link.is_empty() && self.link_cert_sha256.is_some();
        match self.transport {
            TransportChoice::Quic if !quic => {
                return Err("transport quic: give link and link_cert_sha256".into());
            }
            TransportChoice::WebSocket if self.urls.is_empty() => {
                return Err(format!("transport websocket: give urls{plain_left_out}"));
            }
            TransportChoice::Auto if !quic && self.urls.is_empty() => {
                return Err(format!(
                    "give urls, or link with link_cert_sha256{plain_left_out}"
                ));
            }
            _ => {}
        }
        // The ranges the server checks the same settings against (`hello.link`).
        for (h, v) in [
            (H::LINK_CONNECT_MS, self.link_connect_ms),
            (H::LINK_RETRY_S, self.link_retry_s),
            (H::LINK_KEEPALIVE_MS, self.link_keepalive_ms),
        ] {
            range(h.name, v, h.min.into(), h.max.into())?;
        }
        range("ws_connect_ms", self.ws_connect_ms, 1_000, 120_000)?;
        if self.retry_overlap_ms != 0 {
            range("retry_overlap_ms", self.retry_overlap_ms, 500, 60_000)?;
        }
        range("awake_ms", self.awake_ms, 200, 30_000)?;
        range("hold_mic_s", self.hold_mic_s, 0, 300)?;
        range("hold_cmd_s", self.hold_cmd_s, 1, 3_600)?;
        range("hold_message_s", self.hold_message_s, 1, 86_400)?;
        range("hold_sos_s", self.hold_sos_s, 1, 86_400)?;
        if self.hold_sos_s < self.hold_cmd_s.max(self.hold_message_s) {
            return Err("hold_sos_s: at least hold_cmd_s and hold_message_s".into());
        }
        range("hold_cmds", self.hold_cmds, 1, 10_000)?;
        range("fec_loss_pct", self.fec_loss_pct as u64, 0, 50)?;
        for (key, (least, most)) in [
            ("link_busy_first_ms", self.link_busy.first),
            ("link_busy_then_ms", self.link_busy.then),
        ] {
            let (least, most) = (least.as_millis() as u64, most.as_millis() as u64);
            range(key, least, 0, 60_000)?;
            range(key, most, least, 60_000)?;
        }
        range("link_busy_tries", self.link_busy.tries.into(), 0, 20)?;
        Ok(())
    }
}

/// A TLS server name as the link sends it: a DNS name (not an address), lower case;
/// `None` if it can't be one.
pub(crate) fn server_name(n: &str) -> Option<String> {
    let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
    match rustls::pki_types::ServerName::try_from(n.as_str()) {
        Ok(rustls::pki_types::ServerName::DnsName(_)) => Some(n),
        _ => None,
    }
}

/// An optional name (an empty one: none); its check is [`Config::check`]'s.
fn name(v: &Value, key: &str) -> Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(format!("{key}: a host name")),
    }
}

fn range(key: &str, v: u64, lo: u64, hi: u64) -> Result<(), String> {
    if (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(format!("{key}: {lo} to {hi}"))
    }
}

fn strings(v: &Value, key: &str) -> Result<Vec<String>, String> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => Ok(vec![s.clone()]),
        Value::Array(a) => a
            .iter()
            .map(|s| {
                s.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{key}: a list of strings"))
            })
            .collect(),
        _ => Err(format!("{key}: a list of strings")),
    }
}

fn cert_fingerprint(v: &Value, key: &str) -> Result<Option<[u8; 32]>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => parse_fingerprint(s)
            .map(Some)
            .ok_or_else(|| format!("{key}: 64 hex digits (colons optional)")),
        _ => Err(format!("{key}: 64 hex digits (colons optional)")),
    }
}

/// A SHA-256 as people and the server write it: 64 hex digits, colons or spaces
/// optional, any case (idn-pin's parse, shared with idn-iem).
pub use idn_pin::parse_fingerprint;

/// `host:port` (IPv6 in brackets) split by `idn_common::net::split_host`, the port
/// required and not 0. A bare IPv6 address (`fd00::5`) is refused rather than read as
/// `fd00:` port 5.
pub(crate) fn split_host_port(s: &str) -> Option<(String, u16)> {
    let (host, port) = idn_common::net::split_host(s);
    let port = port.filter(|&p| p != 0)?;
    if host.is_empty() || host.contains(['/', ' ', '[', ']']) {
        return None;
    }
    Some((host.to_owned(), port))
}

/// A server address as a WebSocket one: `https://H/voice` → `wss://H/voice/ws`,
/// `http://` → `ws://`; `wss://`/`ws://` as they are. A trailing `/` is dropped.
pub(crate) fn websocket_url(u: &str) -> Option<String> {
    let u = u.trim().trim_end_matches('/');
    let (given, rest) = u.split_once("://")?;
    let given = given.to_ascii_lowercase();
    let scheme = match given.as_str() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        _ => return None,
    };
    if rest.is_empty() || rest.contains(['?', '#', ' ']) {
        return None;
    }
    // A WebSocket address is taken as it is; a base address gets the socket's path.
    let path = if given.starts_with("ws") || rest.ends_with("/ws") {
        rest.to_owned()
    } else {
        format!("{rest}/ws")
    };
    let url = format!("{scheme}://{path}");
    parse_url(&url).map(|_| url)
}

/// Whether a WebSocket address may be sent the credential without
/// [`Config::allow_plain`]: `wss://` anywhere, `ws://` to a loopback address only.
pub(crate) fn may_carry_credential(url: &str) -> bool {
    parse_url(url).is_some_and(|u| u.tls || loopback_host(&u.host))
}

/// Whether a URL's host is this machine: `localhost` or a loopback address.
pub(crate) fn loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A WebSocket address's parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// From the `/` on.
    pub path: String,
}

pub(crate) fn parse_url(u: &str) -> Option<Url> {
    let (scheme, rest) = u.split_once("://")?;
    let tls = match scheme {
        "wss" => true,
        "ws" => false,
        _ => return None,
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_owned()),
        None => (rest, "/".to_owned()),
    };
    let default = if tls { 443 } else { 80 };
    // `[v6]:port`, `[v6]`, `host:port`, `host`.
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default,
            None => return None,
        };
        (h.to_owned(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        // A bare IPv6 address isn't a URL's host.
        if h.contains(':') {
            return None;
        }
        (h.to_owned(), p.parse().ok()?)
    } else {
        (authority.to_owned(), default)
    };
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(Url {
        tls,
        host,
        port,
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "3F:1A:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd";

    #[test]
    fn an_enrolment_answer_with_the_credential_is_a_configuration() {
        let c = Config::from_json(&format!(
            r#"{{"handset": {{"id": "h4kq2x7ma", "name": "Truck 12"}},
               "credential": " idnv1.h4kq2x7ma.secret ",
               "urls": ["https://192.168.1.5:29203/voice", "https://voice.example.com/voice/"],
               "cert_sha256": "{FP}",
               "link": ["192.168.1.5:29206", "[fe80::1]:29206"],
               "link_cert_sha256": "{}",
               "resume": "tok", "have": "17:204",
               "app": "Fleet Driver", "version": "2.4.0"}}"#,
            FP.replace(':', "")
        ))
        .unwrap();
        assert_eq!(c.credential, "idnv1.h4kq2x7ma.secret");
        assert_eq!(
            c.urls,
            [
                "wss://192.168.1.5:29203/voice/ws",
                "wss://voice.example.com/voice/ws"
            ]
        );
        assert_eq!(c.cert_sha256.unwrap()[0], 0x3f);
        assert_eq!(c.cert_sha256, c.link_cert_sha256);
        assert_eq!(c.link.len(), 2);
        assert_eq!(
            c.resume,
            Some(ResumeState {
                token: "tok".into(),
                have: "17:204".into()
            })
        );
        assert_eq!(c.transport, TransportChoice::Auto);
        assert_eq!(
            (c.link_connect_ms, c.link_retry_s, c.link_keepalive_ms),
            (3000, 60, 5000)
        );
        assert_eq!(c.hold_mic_s, 30);
        assert_eq!(
            (c.hold_cmd_s, c.hold_message_s, c.hold_sos_s, c.hold_cmds),
            (30, 600, 3600, 100)
        );
        assert_eq!(c.fec_loss_pct, 10);
    }

    #[test]
    fn the_command_limits_are_read_and_checked() {
        let c = Config::from_json(
            r#"{"credential": "c", "urls": ["https://h"], "hold_cmd_s": 10,
                "hold_message_s": 60, "hold_sos_s": 60, "hold_cmds": 5}"#,
        )
        .unwrap();
        assert_eq!(
            (c.hold_cmd_s, c.hold_message_s, c.hold_sos_s, c.hold_cmds),
            (10, 60, 60, 5)
        );
        let bad = |j: &str| Config::from_json(j).unwrap_err();
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "hold_cmd_s": 0}"#)
                .contains("hold_cmd_s")
        );
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "hold_cmds": 0}"#)
                .contains("hold_cmds")
        );
        // An SOS never waits less than the other commands.
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "hold_sos_s": 60}"#)
                .contains("hold_sos_s")
        );
    }

    #[test]
    fn a_wrong_configuration_says_what_is_wrong() {
        let bad = |j: &str| Config::from_json(j).unwrap_err();
        assert!(bad("[]").contains("object"));
        assert!(bad(r#"{"urls": ["https://h/voice"]}"#).contains("credential"));
        assert!(bad(r#"{"credential": "c"}"#).contains("urls"));
        assert!(bad(r#"{"credential": "c", "urls": ["ftp://h"]}"#).contains("ftp"));
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "cert_sha256": "12"}"#)
                .contains("cert_sha256")
        );
        assert!(
            bad(r#"{"credential": "c", "link": ["h:1"], "transport": "quic"}"#)
                .contains("link_cert_sha256")
        );
        assert!(bad(r#"{"credential": "c", "link": ["nope"]}"#).contains("host:port"));
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "link_retry_s": 0}"#)
                .contains("link_retry_s")
        );
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "hold_mic_s": 301}"#)
                .contains("hold_mic_s")
        );
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "fec_loss_pct": 51}"#)
                .contains("fec_loss_pct")
        );
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "transport": "udp"}"#)
                .contains("transport")
        );
        // QUIC without its pin waits for hello's; the WebSocket alone is enough.
        let c = Config::from_json(
            r#"{"credential": "c", "link": ["h:1"], "urls": ["ws://h:8/voice/ws"],
                "allow_plain": true}"#,
        )
        .unwrap();
        assert_eq!(c.link_cert_sha256, None);
        assert_eq!(c.urls, ["ws://h:8/voice/ws"]);
        assert!(
            bad(r#"{"credential": "c", "urls": ["https://h"], "allow_plain": 1}"#)
                .contains("allow_plain")
        );
    }

    /// The credential never goes over plain ws:// to another machine unless allowed:
    /// such addresses are left out (only them: a refusal saying why); loopback and TLS
    /// ones stay.
    #[test]
    fn plain_addresses_to_other_machines_are_left_out() {
        let c = Config::from_json(
            r#"{"credential": "idn1.t", "urls": ["http://10.0.0.5:29202/voice",
                "https://10.0.0.5:29203/voice", "http://127.0.0.1:9/voice",
                "ws://localhost:9/voice/ws", "ws://[::1]:9/voice/ws"]}"#,
        )
        .unwrap();
        assert!(!c.allow_plain);
        assert_eq!(
            c.urls,
            [
                "wss://10.0.0.5:29203/voice/ws",
                "ws://127.0.0.1:9/voice/ws",
                "ws://localhost:9/voice/ws",
                "ws://[::1]:9/voice/ws"
            ]
        );
        let e = Config::from_json(
            r#"{"credential": "idn1.t", "urls": ["http://voice.example.com/voice"]}"#,
        )
        .unwrap_err();
        assert!(e.contains("in the clear"), "{e}");
        let e = Config::from_json(
            r#"{"credential": "idn1.t", "transport": "websocket",
                "urls": ["ws://10.0.0.5:8/voice/ws"]}"#,
        )
        .unwrap_err();
        assert!(e.contains("allow_plain"), "{e}");
        // Built in code: the same at check().
        let mut c = Config::new("idn1.t");
        c.urls = vec!["http://10.0.0.5:29202/voice".into()];
        assert!(c.check().is_err());
        c.urls = vec!["http://10.0.0.5:29202/voice".into()];
        c.allow_plain = true;
        c.check().unwrap();
        assert_eq!(c.urls, ["ws://10.0.0.5:29202/voice/ws"]);
        assert!(!may_carry_credential("ws://localhost.example.com/voice/ws"));
        assert!(!may_carry_credential("ws://127.0.0.1.example.com/voice/ws"));
        assert!(may_carry_credential("wss://voice.example.com/voice/ws"));
    }

    #[test]
    fn the_site_manager_s_voice_answer_with_a_site_token_is_a_configuration() {
        let info = format!(
            r#"{{"https": "https://192.168.1.5:29203", "cert_sha256": "{FP}",
               "link": {{"port": 29206, "addrs": ["voice.example.com:29206"],
                         "cert_sha256": "{}"}},
               "latency": "datagram", "talkback": ["Desk"]}}"#,
            "ab".repeat(32)
        );
        let c = Config::from_voice_info(&info, "idn1.token").unwrap();
        assert_eq!(c.credential, "idn1.token");
        assert_eq!(c.urls, ["wss://192.168.1.5:29203/voice/ws"]);
        assert_eq!(c.cert_sha256.unwrap()[0], 0x3f);
        assert_eq!(c.link, ["voice.example.com:29206", "192.168.1.5:29206"]);
        assert_eq!(c.link_cert_sha256, Some([0xab; 32]));
        assert!(c.listen);
        let c = Config::from_json(&format!(
            r#"{{"credential": "idn1.t", "https": "https://h:29203", "listen": false,
                "link": {{"port": 29206, "cert_sha256": "{}"}}}}"#,
            "cd".repeat(32)
        ))
        .unwrap();
        assert!(!c.listen);
        assert_eq!(c.link, ["h:29206"]);
        assert!(
            Config::from_voice_info(r#"{"enabled": false}"#, "idn1.t")
                .unwrap_err()
                .contains("off")
        );
    }

    /// The link's server name from the enrolment answer (`link_server_name`) or the Site
    /// Manager's (`link.server_name`), lower case; an address or a bad name refused. The
    /// busy waits: the defaults, or as given, in range.
    #[test]
    fn the_link_s_server_name_and_busy_waits_are_read_and_checked() {
        let pin = "ab".repeat(32);
        let site = "00112233445566778899AABBCCDDEEFF.site.idn";
        let c = Config::from_json(&format!(
            r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}",
                "link_server_name": "{site}"}}"#
        ))
        .unwrap();
        assert_eq!(
            c.link_server_name.as_deref(),
            Some("00112233445566778899aabbccddeeff.site.idn")
        );
        assert_eq!(c.link_busy, BusyTimings::default());
        let c = Config::from_voice_info(
            &format!(
                r#"{{"link": {{"port": 29206, "addrs": ["h:29206"], "cert_sha256": "{pin}",
                    "server_name": "{site}"}}}}"#
            ),
            "idn1.t",
        )
        .unwrap();
        assert_eq!(
            c.link_server_name.as_deref(),
            Some("00112233445566778899aabbccddeeff.site.idn")
        );
        // None given, or an empty one: none.
        let c = Config::from_json(&format!(
            r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}",
                "link_server_name": ""}}"#
        ))
        .unwrap();
        assert_eq!(c.link_server_name, None);
        let bad = |extra: &str| {
            Config::from_json(&format!(
                r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}", {extra}}}"#
            ))
            .unwrap_err()
        };
        assert!(bad(r#""link_server_name": "10.0.0.5""#).contains("link_server_name"));
        assert!(bad(r#""link_server_name": "a b""#).contains("link_server_name"));
        assert!(bad(r#""link_server_name": 5"#).contains("link_server_name"));
        // The busy waits as given.
        let c = Config::from_json(&format!(
            r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}",
                "link_busy_first_ms": [10, 50], "link_busy_then_ms": [20, 80],
                "link_busy_tries": 9}}"#
        ))
        .unwrap();
        let ms = Duration::from_millis;
        assert_eq!(
            c.link_busy,
            BusyTimings {
                first: (ms(10), ms(50)),
                then: (ms(20), ms(80)),
                tries: 9,
            }
        );
        assert!(bad(r#""link_busy_first_ms": [50, 10]"#).contains("link_busy_first_ms"));
        assert!(bad(r#""link_busy_then_ms": [0, 60001]"#).contains("link_busy_then_ms"));
        assert!(bad(r#""link_busy_then_ms": 5"#).contains("link_busy_then_ms"));
        assert!(bad(r#""link_busy_tries": 21"#).contains("link_busy_tries"));
    }

    #[test]
    fn addresses_are_read_as_written() {
        assert_eq!(
            parse_url("wss://[::1]:29203/voice/ws"),
            Some(Url {
                tls: true,
                host: "::1".into(),
                port: 29203,
                path: "/voice/ws".into()
            })
        );
        assert_eq!(parse_url("ws://h/voice/ws").unwrap().port, 80);
        assert_eq!(parse_url("wss://h").unwrap().path, "/");
        assert_eq!(parse_url("wss://u@h/"), None);
        assert_eq!(
            split_host_port("[fe80::1]:29203"),
            Some(("fe80::1".into(), 29203))
        );
        assert_eq!(split_host_port("h:0"), None);
        assert_eq!(split_host_port("fd00::5"), None);
        assert_eq!(split_host_port("fd00::5:29203"), None);
        assert_eq!(split_host_port("[fd00::5"), None);
        assert_eq!(split_host_port("h:29203"), Some(("h".into(), 29203)));
        assert_eq!(parse_url("ws://fd00::5/voice/ws"), None);
        assert_eq!(
            websocket_url("HTTP://h:8080/voice").unwrap(),
            "ws://h:8080/voice/ws"
        );
        assert_eq!(parse_fingerprint(&"ab".repeat(32)), Some([0xab; 32]));
        assert_eq!(parse_fingerprint(&"zz".repeat(32)), None);
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn a_debug_line_has_no_secret() {
        let mut config = Config::new("hunter2");
        config.resume = Some(ResumeState {
            token: "hunter2".into(),
            have: String::new(),
        });
        let line = format!("{:?}", config);
        assert!(!line.contains("hunter2"), "{line}");
    }
}
