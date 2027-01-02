//! What the Voice server and its Site Manager say to each other: a few calls on 127.0.0.1,
//! at a port of the Site Manager's own for them, over TLS with a certificate the Voice server
//! pins, with a key only this machine's account can read. (TLS on loopback: another account's
//! program that took the port while the Site Manager is away gets neither the key nor a
//! password.)
//!
//! The Site Manager writes two files into Voice's folder: [`KEY_FILE`], once, and
//! [`DOOR_FILE`] at each start. The Voice server reads them at each call, so a Site Manager
//! back at another port is found at once.
//!
//! | call | body | answer |
//! |---|---|---|
//! | `GET` [`SITE`] | | [`SiteNow`] |
//! | `POST` [`WHO`] | [`WhoAsk`] | [`WhoNow`], one each in order |
//! | `POST` [`LOGIN`] | [`LoginAsk`] | [`LoginNow`] |
//! | `POST` [`RECORDS`] | [`Records`] | [`Taken`] |
//! | `POST` [`HERE`] | [`Here`](crate::Here) | `{}` |
//! | `POST` [`STATE`] | [`State`] | `{}` |
//! | `POST` [`FORGOT`] | [`Forgot`] | `{}` |
//! | `POST` [`DATA`] | [`Said`] | `{}` |
//!
//! The other way round it is the same: the Voice server listens on 127.0.0.1 at a port of its
//! own, with a certificate of its own, said in [`SERVER_FILE`] while it runs, and takes the
//! same key. There the Site Manager passes on the requests that came under its own `/voice`
//! ([`crate::pass`]) and asks ([`crate::asks`]):
//!
//! | call | body | answer |
//! |---|---|---|
//! | `POST` [`LOOK`] | | `{}`: the Site Manager is there, ask it now |
//! | `POST` [`FEATURES`] | [`FeaturesAsk`] | [`Features`](crate::here::Features) |
//! | `POST` [`ORIGINS`] | [`OriginsAsk`] | `{}` |
//! | `GET` [`SESSIONS`] | | [`SessionsNow`] |
//! | `POST` [`PUSH`] | [`PushAsk`] | [`DataPushed`](idn_voice::DataPushed) |
//! | `POST` [`PUSH_STATE`] | [`PushStateAsk`] | [`PushStateNow`] |
//! | `POST` [`ANSWER`] | [`AnswerSaid`] | `{}` |
//! | `POST` [`STORE`] | | [`Copied`] |
//!
//! A refusal is `{"ok": false, "error", "code"}` in both.

use idn_voice::DataDelivery;
use idn_voice::model::StartOptions;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Where the calls are.
pub const PREFIX: &str = "/api/v1/voice/host/";
/// The site as it is now.
pub const SITE: &str = "/api/v1/voice/host/site";
/// Who cookies and keys belong to.
pub const WHO: &str = "/api/v1/voice/host/who";
/// A name and password checked.
pub const LOGIN: &str = "/api/v1/voice/host/login";
/// Audit records and publications handed over.
pub const RECORDS: &str = "/api/v1/voice/host/records";
/// Where Voice is.
pub const HERE: &str = "/api/v1/voice/host/here";
/// Removed users Voice has forgotten.
pub const FORGOT: &str = "/api/v1/voice/host/forgot";
/// How Voice is, for the Site Manager's health.
pub const STATE: &str = "/api/v1/voice/host/state";
/// App data: requests of people's sessions, and what became of sessions and of pushes.
pub const DATA: &str = "/api/v1/voice/host/data";

/// Where the calls the other way are, at the Voice server.
pub const SERVER_PREFIX: &str = "/api/v1/voice/server/";
/// The Site Manager is there.
pub const LOOK: &str = "/api/v1/voice/server/look";
/// The site's switches read or changed.
pub const FEATURES: &str = "/api/v1/voice/server/features";
/// The other origins whose pages may use Voice.
pub const ORIGINS: &str = "/api/v1/voice/server/origins";
/// The sessions there are.
pub const SESSIONS: &str = "/api/v1/voice/server/sessions";
/// App data pushed to people's sessions.
pub const PUSH: &str = "/api/v1/voice/server/data";
/// What became of a push.
pub const PUSH_STATE: &str = "/api/v1/voice/server/data_state";
/// The site's program's answer to a request.
pub const ANSWER: &str = "/api/v1/voice/server/answer";
/// A consistent copy of Voice's open store made, for a backup.
pub const STORE: &str = "/api/v1/voice/server/store";

/// The largest body of a call, either way.
pub const BODY_MOST: usize = 4 << 20;

/// The key, in Voice's folder, this account's alone.
pub const KEY_FILE: &str = "host.key";
/// Where the Site Manager listens for the calls ([`Door`]), in Voice's folder.
pub const DOOR_FILE: &str = "host.addr";

/// Where the Voice server listens for the Site Manager's calls and the requests it passes on
/// ([`Door`]), in Voice's folder while it runs.
pub const SERVER_FILE: &str = "server.addr";

/// What [`DOOR_FILE`] and [`SERVER_FILE`] hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Door {
    pub addr: SocketAddr,
    /// The SHA-256 of the certificate there.
    pub cert_sha256: String,
}

/// The site as the Site Manager has it now. (No `Debug`: password stamps.)
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteNow {
    /// The site's id, as its tokens name it.
    pub site: String,
    /// The site CA's public key (hex): what its tokens are checked with.
    pub ca_public: String,
    /// The TLS server name handsets send to Voice's link.
    #[serde(default)]
    pub link_name: Option<String>,
    /// What the Site Manager starts the site's Voice with
    /// ([`idn_voice::Voice::start_options`]).
    pub options: StartOptions,
    /// The site's users, the built-in administrator among them.
    pub users: Vec<UserNow>,
    /// The site options that withdraw tokens (`tokens.not_before.…`, `tokens.revoked.…`).
    pub marks: Vec<(String, String)>,
    /// Voice's addresses at the Site Manager's public ones.
    #[serde(default)]
    pub public_urls: Vec<String>,
    /// The names and addresses the site's door is reached at from outside, without a port:
    /// Voice's own link is at the same ones.
    #[serde(default)]
    pub link_hosts: Vec<String>,
    /// The other origins whose pages may use Voice, once they were set since the Site Manager
    /// started ([`ORIGINS`]); `None`: as the Voice server was started.
    #[serde(default)]
    pub origins: Option<Vec<String>>,
    /// Users removed, or made anew, whose earlier messages and settings Voice has still to
    /// forget ([`FORGOT`] when done).
    #[serde(default)]
    pub forget: Vec<String>,
    /// The [`tag`](crate::Here::tag) of what it was last told of where Voice is.
    #[serde(default)]
    pub here: Option<String>,
    /// The [`tag`](State::tag) of the last [`State`] it was told since it started.
    #[serde(default)]
    pub state: Option<String>,
}

/// One of the site's users.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserNow {
    #[serde(flatten)]
    pub user: UserIs,
    /// Their password's stamp ([`idn_voice::Host::password_stamp`]).
    #[serde(default)]
    pub stamp: Option<u64>,
}

/// Who somebody is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserIs {
    pub name: String,
    pub roles: Vec<String>,
    #[serde(default)]
    pub admin: bool,
}

impl From<idn_voice::User> for UserIs {
    fn from(u: idn_voice::User) -> UserIs {
        UserIs {
            name: u.name,
            roles: u.roles,
            admin: u.admin,
        }
    }
}

impl From<UserIs> for idn_voice::User {
    fn from(u: UserIs) -> idn_voice::User {
        idn_voice::User {
            name: u.name,
            roles: u.roles,
            admin: u.admin,
        }
    }
}

/// Whose a request's credentials are, several at once. (No `Debug`: credentials.)
#[derive(Clone, Serialize, Deserialize)]
pub struct WhoAsk {
    pub ask: Vec<Credential>,
}

/// One credential of a request: its session cookie's value or its Bearer. (No `Debug`.)
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Credential {
    Cookie(String),
    Bearer(String),
}

/// Whose they are, in the order asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoNow {
    pub who: Vec<Who>,
}

/// Whose one credential is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Who {
    /// Who it signs in now ([`idn_voice::Host::session_user`]).
    #[serde(default)]
    pub user: Option<UserIs>,
    /// It is the site's program's ([`idn_voice::Host::is_program`]).
    #[serde(default)]
    pub program: bool,
    /// It still holds ([`idn_voice::Host::still_signed_in`]).
    #[serde(default)]
    pub holds: bool,
}

impl Who {
    /// Nobody's.
    pub fn is_nobody(&self) -> bool {
        self.user.is_none() && !self.program && !self.holds
    }
}

/// A name and password to check. (No `Debug`.)
#[derive(Clone, Serialize, Deserialize)]
pub struct LoginAsk {
    pub name: String,
    pub password: String,
    /// Whose try it is, for the site's limits.
    pub from: std::net::IpAddr,
}

/// What came of it: the user, or why not. (No `Debug`: a password stamp.)
#[derive(Clone, Serialize, Deserialize)]
pub struct LoginNow {
    #[serde(default)]
    pub user: Option<UserNow>,
    #[serde(default)]
    pub refused: Option<Refused>,
    /// Voice has still to forget an earlier user of the name ([`SiteNow::forget`]).
    #[serde(default)]
    pub forget: bool,
}

/// Why a login is refused, as [`idn_voice::LoginRefused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refused {
    Wrong,
    TooMany,
    Busy,
}

/// Records handed over, in order. One the Site Manager has already (its queue and number)
/// isn't taken a second time. None in it: only whether records are taken now, answered once the
/// audit is written; nothing is kept of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Records {
    /// The queue they come from ([`crate::queue::Batch::queue`]).
    pub queue: String,
    pub records: Vec<Record>,
}

/// One of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Its number in its queue, each larger than the one before.
    pub seq: u64,
    /// When it happened (Unix ms).
    pub at_ms: u64,
    pub what: What,
}

/// What is handed over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// Into the site's audit.
    Audit {
        who: String,
        action: String,
        detail: Value,
    },
    /// Onto the site's MQTT, under `idn/site/voice/`.
    Publish {
        topic: String,
        body: Value,
        retain: bool,
    },
    /// Into the site's event log: [`FAILED`](crate::FAILED).
    Event {
        level: String,
        text: String,
        fields: Value,
    },
}

/// The records of a queue the Site Manager has: all up to this number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Taken {
    pub taken: u64,
}

/// The removed users Voice has forgotten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forgot {
    pub names: Vec<String>,
}

/// How Voice is now, as its server tells the Site Manager's health.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// How often its server asks the Site Manager, in seconds: not heard for some of these, it
    /// is away.
    pub refresh_s: u64,
    /// What is wrong with it: `not_started`, `https_off` or `link_off`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When a Voice that couldn't start is tried again (Unix ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
    /// How long a request of app data waits for its answer, and an answer's largest payload.
    pub data_timeout_s: u32,
    pub data_max_bytes: u32,
    /// How it keeps what it keeps; `None`: it doesn't run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<crate::health::VoiceHealth>,
}

impl State {
    /// What tells this one from another: the SHA-256 of its JSON.
    pub fn tag(&self) -> String {
        let text = serde_json::to_vec(self).unwrap_or_default();
        idn_open_protocol::hash::sha256_hex(&text)
    }
}

/// App data as it comes from people's sessions, in order. (No `Debug`, nor of those below
/// that hold a payload.)
#[derive(Clone, Serialize, Deserialize)]
pub struct Said {
    pub said: Vec<SaidOne>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaidOne {
    /// A session's request.
    Request {
        /// What [`AnswerSaid::request`] names it by.
        request: String,
        from: SessionIs,
        id: String,
        topic: String,
        payload: String,
    },
    /// What became of a session: `started`, `resumed` or `ended`.
    Session { what: Became, who: SessionIs },
    /// What became of a push for one session.
    Delivery(DataDelivery),
}

/// Whose session it is ([`idn_voice::DataFrom`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIs {
    pub key: String,
    pub session: u64,
    pub name: String,
}

/// What became of it ([`idn_voice::SessionEvent`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Became {
    Started,
    Resumed,
    Ended,
}

/// The site's switches changed, one not given left as it is; none given: read alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturesAsk {
    /// What the Site Manager that asks starts Voice with, as [`SiteNow::options`]: counts
    /// before the change, should the Voice server not have it yet.
    #[serde(default)]
    pub started_with: Option<StartOptions>,
    #[serde(default)]
    pub voice: Option<bool>,
    #[serde(default)]
    pub messaging: Option<bool>,
    #[serde(default)]
    pub data: Option<bool>,
    /// Who changes them, for the audit.
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginsAsk {
    pub origins: Vec<String>,
    pub by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsNow {
    pub sessions: Vec<crate::asks::VoiceSession>,
}

/// App data for the sessions of `keys` ([`idn_voice::Voice::send_data`]).
#[derive(Clone, Serialize, Deserialize)]
pub struct PushAsk {
    pub keys: Vec<String>,
    pub topic: String,
    pub payload: String,
}

/// What became of push `push` ([`idn_voice::Voice::data_state`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushStateAsk {
    pub push: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushStateNow {
    pub sessions: Vec<DataDelivery>,
}

/// The answer to one request, or why there is none.
#[derive(Clone, Serialize, Deserialize)]
pub struct AnswerSaid {
    /// [`SaidOne::Request`]'s.
    pub request: String,
    pub answer: Answer,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Given {
        status: String,
        #[serde(default)]
        payload: Option<String>,
    },
    Refused {
        code: String,
        text: String,
    },
}

/// The copy made: the name of its file in Voice's folder, for whoever asked to read and
/// remove; `None`: the store is a database's schema, no file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    pub file: Option<String>,
}

/// The way to the other program: one call made and its answer (status, body) waited for.
pub trait Wire: Send + Sync + 'static {
    fn ask(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        within: Duration,
    ) -> io::Result<(u16, Vec<u8>)>;
}

/// The real one: the port the other says in Voice's folder. (Its `Debug` names the folder:
/// the key is read at each call and kept nowhere.)
#[derive(Debug, Clone)]
pub struct Loopback {
    /// Voice's folder.
    dir: PathBuf,
    /// [`DOOR_FILE`] or [`SERVER_FILE`].
    file: &'static str,
}

impl Loopback {
    /// To the Site Manager, `dir` Voice's folder.
    pub fn new(dir: impl Into<PathBuf>) -> Loopback {
        Loopback {
            dir: dir.into(),
            file: DOOR_FILE,
        }
    }

    /// To the Voice server.
    pub fn to_server(dir: impl Into<PathBuf>) -> Loopback {
        Loopback {
            dir: dir.into(),
            file: SERVER_FILE,
        }
    }

    /// Where the other is now, the TLS it is dialled with, and the key.
    pub(crate) fn way(&self) -> io::Result<(SocketAddr, Arc<rustls::ClientConfig>, String)> {
        let door = self.door()?;
        Ok((door.addr, pinned(&door.cert_sha256)?, self.key()?))
    }

    fn door(&self) -> io::Result<Door> {
        let path = self.dir.join(self.file);
        let text = std::fs::read(&path).map_err(|e| {
            let by = match self.file {
                SERVER_FILE => "a Voice server writes it while it runs",
                _ => "a Site Manager started with voice \"elsewhere\" writes it",
            };
            io::Error::new(e.kind(), format!("{}: {e} ({by})", path.display()))
        })?;
        let door: Door = serde_json::from_slice(&text)
            .map_err(|e| idn_common::err::invalid_data(format!("{}: {e}", path.display())))?;
        // (The key goes nowhere but to this machine.)
        if !door.addr.ip().is_loopback() {
            return Err(idn_common::err::invalid_data(format!(
                "{}: {} isn't this machine",
                path.display(),
                door.addr
            )));
        }
        Ok(door)
    }

    fn key(&self) -> io::Result<String> {
        let path = self.dir.join(KEY_FILE);
        let key = idn_common::fsutil::read_private(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        Ok(String::from_utf8_lossy(&key).trim().to_owned())
    }
}

/// A client's TLS that takes the certificate with this SHA-256 alone.
fn pinned(sha256: &str) -> io::Result<Arc<rustls::ClientConfig>> {
    let pin = idn_pin::CertFingerprint::parse(sha256).ok_or_else(|| {
        idn_common::err::invalid_data("no certificate's SHA-256 with the address")
    })?;
    let provider = idn_pin::crypto_provider();
    let check = idn_pin::Pin::new(provider.clone()).sha256(pin);
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(check))
            .with_no_client_auth(),
    ))
}

impl Wire for Loopback {
    fn ask(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        within: Duration,
    ) -> io::Result<(u16, Vec<u8>)> {
        let (addr, tls, key) = self.way()?;
        let url = format!("https://{addr}{path}");
        let mut headers = vec![("Authorization".to_owned(), format!("Bearer {key}"))];
        if body.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        let ask = idn_web::httpc::Ask {
            method,
            headers: &headers,
            body,
            tls: Some(&tls),
            until: Some(std::time::Instant::now() + within),
            ..idn_web::httpc::Ask::get(&url, within)
        };
        let answer = idn_web::httpc::open(&ask, &mut |_| Ok(()))?.whole(BODY_MOST)?;
        Ok((answer.status, answer.body))
    }
}
