//! The Node's module settings (spec/extensions/idn-node.md §N.45, §N.47): the types of
//! `node.toml`, `modules/*.toml` and the files the Site Manager pushes (`site/*.toml`),
//! shared by the Node, which runs the modules, and the Site Manager, which checks the
//! files it pushes. Only the types are here; reading, merging and running them are the
//! Node's.
//!
//! Every module has `enabled`, false by default (§N.47): a module runs only once the
//! machine's own file or the site turns it on. Actions have none: they are a list of what
//! a command may run, not something that runs.

use serde::Deserialize;
use serde_json::Value as Json;
use std::collections::BTreeMap;

/// Why `text`, the settings file `file`, wasn't taken, by its place only: line and column.
/// The parser's own error quotes the line, and for a value of the wrong type the value
/// itself: a password's, perhaps, in a log that others read than may read the file.
pub fn unreadable(file: &str, text: &str, e: &toml::de::Error) -> String {
    match e.span().and_then(|s| text.get(..s.start)) {
        Some(before) => {
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            format!("{file} can't be read as settings (line {line}, column {column})")
        }
        None => format!("{file} can't be read as settings"),
    }
}

/// One file's worth (or all of them merged).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Settings {
    /// The machine's name (else the computer's); the machine's own files only.
    pub name: Option<String>,
    /// Machine health (`[health]`, §N.47.1).
    pub health: Option<HealthConfig>,
    /// The local MQTT endpoint (`[mqtt]`, §N.47.5); the machine's own files only.
    pub mqtt: Option<MqttConfig>,
    /// Remote support (`[remote]`, §N.48).
    pub remote: Option<RemoteConfig>,
    /// Modbus TCP devices (`[[modbus]]`, §N.47.2).
    #[serde(default)]
    pub modbus: Vec<Device>,
    /// HTTP polls (`[[http]]`, §N.47.3).
    #[serde(default)]
    pub http: Vec<Poll>,
    /// Webhooks on the local API (`[[webhook]]`, §N.47.3).
    #[serde(default)]
    pub webhook: Vec<Webhook>,
    /// What a command may run (`[[action]]`, §N.47.4); the machine's own files only.
    #[serde(default)]
    pub action: Vec<Action>,
    /// The SQL module (`[sql]`, §N.47.6).
    pub sql: Option<SqlConfig>,
    /// The outbox's limit (`[outbox]`); the machine's own files only.
    pub outbox: Option<OutboxConfig>,
    /// Large files' limits (`[files]`, idn-link.md §L.9.2); the machine's own files only.
    pub files: Option<FilesConfig>,
    /// Live streams' limits (`[streams]`, idn-link.md §L.9.3); the machine's own files only.
    pub streams: Option<StreamsConfig>,
    /// Services the site may open on this machine (`[[service]]`, idn-link.md §L.9.3);
    /// the machine's own files only.
    #[serde(default)]
    pub service: Vec<ServiceConfig>,
    /// Loopback listeners that open a site service per connection (`[[forward]]`,
    /// idn-link.md §L.9.3); the machine's own files only.
    #[serde(default)]
    pub forward: Vec<ForwardConfig>,
}

/// Machine health (`[health]`, §N.47.1).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HealthConfig {
    /// Runs only when on (default off).
    #[serde(default)]
    pub enabled: bool,
    /// Programs that should be running, by executable name (`batching.exe`; `.exe` and
    /// case don't matter on Windows).
    #[serde(default)]
    pub processes: Vec<String>,
    /// Services that should be running (Windows service names; systemd units).
    #[serde(default)]
    pub services: Vec<String>,
    /// Seconds between readings (default 60).
    pub every_s: Option<u64>,
    /// Files to watch, by a name: their size and their volume's free space (a database's
    /// data and log files: `batch = "D:\\SQL\\Batch.mdf"`), as
    /// `health/file/<name>/bytes` and `…/volume_free_bytes`; null while a file is missing.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

/// The local MQTT endpoint (§N.47.5): loopback without a login; the plant's network with
/// one.
#[derive(Clone, Default, Deserialize, PartialEq)]
pub struct MqttConfig {
    /// Runs only when on (default off).
    #[serde(default)]
    pub enabled: bool,
    /// The loopback address (default `127.0.0.1:1883`): this machine's own only, any other is
    /// refused (no login is asked for there).
    pub loopback: Option<String>,
    /// Also on the plant's network, e.g. `0.0.0.0:1884`, with `username` and `password`.
    pub listen: Option<String>,
    /// The login on the plant's network.
    pub username: Option<String>,
    /// The login's password.
    pub password: Option<String>,
    /// Local topics sent up (filters; default everything).
    #[serde(default)]
    pub up: Vec<String>,
}

impl std::fmt::Debug for MqttConfig {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            enabled,
            loopback,
            listen,
            username,
            password: _,
            up,
        } = self;
        f.debug_struct("MqttConfig")
            .field("enabled", enabled)
            .field("loopback", loopback)
            .field("listen", listen)
            .field("username", username)
            .field("password", &idn_common::secret::hidden(&self.password))
            .field("up", up)
            .finish()
    }
}

/// Remote support (§N.48). Roles and notify-or-silent are the Site Manager's to decide, so
/// there is little to set here.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct RemoteConfig {
    /// Screen and input sessions taken only when on (default off); chat works either way.
    #[serde(default)]
    pub enabled: bool,
}

/// The outbox (idn-link.md §L.6.3): bounded by size only, set on the machine itself.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct OutboxConfig {
    /// Megabytes the queue may hold before the oldest values, then messages, go
    /// (default 1024).
    pub max_mb: Option<u64>,
}

/// Large files over the link (`[files]`, idn-link.md §L.9.2), set on the machine itself.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct FilesConfig {
    /// The largest file sent or taken, GiB (default 16).
    pub max_gb: Option<u64>,
    /// The state folder's `files/` at most, GiB (default 50): a new file beyond it is
    /// refused, nothing deleted for it.
    pub keep_gb: Option<u64>,
    /// Bytes per second at most for files each way (default: no cap).
    pub max_rate: Option<u64>,
}

/// Live streams (`[streams]`, idn-link.md §L.9.3).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct StreamsConfig {
    /// Open streams on the link at most, both ways (default 64); more are refused.
    pub max: Option<usize>,
    /// Seconds with no bytes either way before a stream is ended (default 1800).
    pub idle_s: Option<u64>,
}

/// A service the site may open on this machine (`[[service]]`, idn-link.md §L.9.3).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ServiceConfig {
    /// Its name (`remote.preview`): lower-case letters, digits, `.`, `-`, `_`.
    pub name: String,
    /// Where each stream goes: a loopback `host:port` on this machine.
    pub target: String,
}

/// A loopback listener for a site service (`[[forward]]`, idn-link.md §L.9.3): each TCP
/// connection to `listen` opens `service` over the link.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct ForwardConfig {
    /// A loopback `host:port` (`127.0.0.1:29280`); any other is refused.
    pub listen: String,
    /// The site's service to open.
    pub service: String,
}

/// A Modbus TCP device (`[[modbus]]`, §N.47.2), its points sent as values on change,
/// named `<device>/<point>`.
#[derive(Debug, Clone, Deserialize)]
pub struct Device {
    /// Polled only when on (default off).
    #[serde(default)]
    pub enabled: bool,
    /// The device's name, the first part of its points' names.
    pub name: String,
    /// `HOST:PORT`.
    pub address: String,
    /// The Modbus unit id (default 1).
    #[serde(default = "unit_one")]
    pub unit: u8,
    /// Milliseconds between polls (each point may say otherwise; default 1000).
    #[serde(default = "second_ms")]
    pub every_ms: u64,
    /// Its points.
    #[serde(default)]
    pub points: Vec<Point>,
}

fn unit_one() -> u8 {
    1
}

fn second_ms() -> u64 {
    1000
}

/// One point of a Modbus device: a register (or two) or a bit.
#[derive(Debug, Clone, Deserialize)]
pub struct Point {
    /// Its name, after the device's.
    pub name: String,
    /// Which table (default holding registers).
    #[serde(default = "holding")]
    pub kind: PointKind,
    /// The first register's (or the bit's) address.
    pub address: u16,
    /// How the registers read (default `u16`).
    #[serde(rename = "type", default = "u16_type")]
    pub ty: PointType,
    /// 32-bit word order.
    #[serde(default)]
    pub order: WordOrder,
    /// value = raw × scale + offset.
    pub scale: Option<f64>,
    /// See `scale`.
    pub offset: Option<f64>,
    /// Commands may write it (the machine's own files only).
    #[serde(default)]
    pub writable: bool,
    /// Writes below are refused.
    pub min: Option<f64>,
    /// Writes above are refused.
    pub max: Option<f64>,
    /// Milliseconds between polls of this point (default the device's).
    pub every_ms: Option<u64>,
}

/// A Modbus table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PointKind {
    /// Holding registers (read and write).
    Holding,
    /// Input registers (read only).
    Input,
    /// Coils (bits, read and write).
    Coil,
    /// Discrete inputs (bits, read only).
    Discrete,
}

fn holding() -> PointKind {
    PointKind::Holding
}

/// How a register point's registers read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PointType {
    /// One register, unsigned.
    U16,
    /// One register, signed.
    I16,
    /// Two registers, unsigned.
    U32,
    /// Two registers, signed.
    I32,
    /// Two registers, IEEE 754 single precision.
    F32,
}

fn u16_type() -> PointType {
    PointType::U16
}

/// The word order of a two-register point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WordOrder {
    /// The high word first.
    #[default]
    Big,
    /// The low word first.
    Little,
}

/// An HTTP/HTTPS poll (`[[http]]`, §N.47.3).
#[derive(Clone, Deserialize)]
pub struct Poll {
    /// Polled only when on (default off).
    #[serde(default)]
    pub enabled: bool,
    /// Its name.
    pub name: String,
    /// The URL polled.
    pub url: String,
    /// The method (default `GET`).
    #[serde(default = "get")]
    pub method: String,
    /// Seconds between polls (default 60).
    #[serde(default = "minute")]
    pub every_s: u64,
    /// Headers sent; values may hold `${secret:NAME}` (the machine's own files only).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The body sent.
    pub body: Option<String>,
    /// Values taken from a JSON answer.
    #[serde(default)]
    pub values: Vec<Extract>,
    /// The whole answer sent as a message of this type, each poll.
    pub message: Option<String>,
    /// Accept a plant device's self-signed certificate.
    #[serde(default)]
    pub insecure: bool,
}

impl std::fmt::Debug for Poll {
    /// The address by its host, the headers by their names: either may hold a key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            enabled,
            name,
            url: _,
            method,
            every_s,
            headers: _,
            body: _,
            values,
            message,
            insecure,
        } = self;
        f.debug_struct("Poll")
            .field("enabled", enabled)
            .field("name", name)
            .field("url", &idn_common::text::url_host_only(&self.url))
            .field("method", method)
            .field("every_s", every_s)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("body", &idn_common::secret::hidden(&self.body))
            .field("values", values)
            .field("message", message)
            .field("insecure", insecure)
            .finish()
    }
}

fn get() -> String {
    "GET".into()
}

fn minute() -> u64 {
    60
}

/// A value taken from a poll's JSON answer.
#[derive(Debug, Clone, Deserialize)]
pub struct Extract {
    /// The value's name.
    pub name: String,
    /// A JSON pointer into the answer (`/current/temp`).
    pub pointer: String,
}

/// A webhook (`[[webhook]]`, §N.47.3): `POST /webhooks/<name>` on the local API becomes a
/// message.
#[derive(Clone, Deserialize)]
pub struct Webhook {
    /// Taken only when on (default off).
    #[serde(default)]
    pub enabled: bool,
    /// Its name, in the URL.
    pub name: String,
    /// The message's type.
    #[serde(rename = "type")]
    pub kind: String,
    /// Its own token (else the API token's).
    pub token: Option<String>,
}

impl std::fmt::Debug for Webhook {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            enabled,
            name,
            kind,
            token: _,
        } = self;
        f.debug_struct("Webhook")
            .field("enabled", enabled)
            .field("name", name)
            .field("kind", kind)
            .field("token", &idn_common::secret::hidden(&self.token))
            .finish()
    }
}

/// A named action a command may run (`[[action]]`, §N.47.4); the machine's own files only.
#[derive(Debug, Clone, Deserialize)]
pub struct Action {
    /// The name a command asks for.
    pub name: String,
    /// The program and its arguments; an argument that is exactly `{param}` is that
    /// parameter's value.
    #[serde(default)]
    pub run: Vec<String>,
    /// Parameter name → the pattern its value must match in full.
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// Restarts this service instead.
    pub restart_service: Option<String>,
    /// Reboots the machine instead.
    #[serde(default)]
    pub reboot: bool,
    /// Seconds before it is ended (default 60).
    pub timeout_s: Option<u64>,
}

/// The `[sql]` settings (§N.47.6).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SqlConfig {
    /// Runs only when on (default off).
    #[serde(default)]
    pub enabled: bool,
    /// The database's wall-clock zone, in every message.
    pub zone: Option<String>,
    /// The connections (the machine's own files only).
    #[serde(default)]
    pub connection: Vec<Connection>,
    /// The queries.
    #[serde(default)]
    pub query: Vec<Query>,
    /// Cadences set centrally: query → seconds.
    #[serde(default)]
    pub every: BTreeMap<String, u64>,
    /// How often, at most, a query's figures (when it last ran and last worked, its
    /// rows) go to the Site Manager while its state stays the same, seconds (default
    /// 60, held to 5 to 3600). A change of state goes at once.
    pub status_every_s: Option<u64>,
}

impl SqlConfig {
    /// [`status_every_s`](Self::status_every_s) as a time, its default and limits
    /// applied.
    pub fn status_every(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.status_every_s.unwrap_or(60).clamp(5, 3600))
    }
}

/// Who a connection's queries run as.
#[derive(Debug, Clone, Copy, Default, Deserialize, serde::Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    /// The user logged in to Windows (Windows sign-in to the database). Waits while no one
    /// is logged in.
    User,
    /// The service's own account (LocalSystem on Windows).
    #[default]
    System,
    /// A named Windows account (`account`, with its `password`), or a SQL login (`login`).
    Account,
}

/// A database connection (`[[sql.connection]]`).
#[derive(Clone, Deserialize)]
pub struct Connection {
    /// Its name, as queries give it.
    pub name: String,
    /// The ODBC driver.
    pub driver: Option<String>,
    /// The server.
    pub server: Option<String>,
    /// The database.
    pub database: Option<String>,
    /// Added to the connection string.
    pub extra: Option<String>,
    /// The whole connection string instead of the parts.
    pub connect: Option<String>,
    /// Who its queries run as.
    #[serde(rename = "as", default)]
    pub identity: Identity,
    /// `as = "account"`: a Windows account.
    pub account: Option<String>,
    /// A SQL login.
    pub login: Option<String>,
    /// The account's or login's password (`${secret:NAME}`).
    pub password: Option<String>,
    /// SQL Server: never wait behind the program's writes longer than this.
    pub lock_timeout_ms: Option<u64>,
    /// `mssql` (SQL Server: lock timeout and isolation set per query) or `generic`. By
    /// default `mssql` when the driver's name says SQL Server.
    pub dialect: Option<String>,
    /// Statements run on each new connection (the site's own).
    #[serde(default)]
    pub init: Vec<String>,
    /// A command may run a read it brings itself on this connection (`sql.run`): off unless
    /// set here. Connections are the machine's own files', so only they turn it on.
    #[serde(default)]
    pub allow_run: bool,
    /// The most such reads a minute (6 by default; 1 to 60).
    pub run_per_minute: Option<u32>,
}

impl std::fmt::Debug for Connection {
    /// No password, nor the connection string texts that may hold one.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            name,
            driver,
            server,
            database,
            extra: _,
            connect: _,
            identity,
            account,
            login,
            password: _,
            lock_timeout_ms,
            dialect,
            init,
            allow_run,
            run_per_minute,
        } = self;
        f.debug_struct("Connection")
            .field("name", name)
            .field("driver", driver)
            .field("server", server)
            .field("database", database)
            .field("extra", &idn_common::secret::hidden(&self.extra))
            .field("connect", &idn_common::secret::hidden(&self.connect))
            .field("identity", identity)
            .field("account", account)
            .field("login", login)
            .field("password", &idn_common::secret::hidden(&self.password))
            .field("lock_timeout_ms", lock_timeout_ms)
            .field("dialect", dialect)
            .field("init", init)
            .field("allow_run", allow_run)
            .field("run_per_minute", run_per_minute)
            .finish()
    }
}

/// How a query runs and what it sends.
#[derive(Debug, Clone, Copy, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QueryKind {
    /// Every row, each run, as one set.
    Snapshot,
    /// Rows keyed by `key`, sent when they change.
    Latest,
    /// Rows past the last one sent (`cursor`).
    Cursor,
    /// Run only when a command asks.
    Request,
}

/// A named query (`[[sql.query]]`).
#[derive(Debug, Clone, Deserialize)]
pub struct Query {
    /// Its name.
    pub name: String,
    /// The connection it runs on.
    pub connection: String,
    /// How it runs.
    pub kind: QueryKind,
    /// The message type its rows go as.
    #[serde(rename = "type")]
    pub message: String,
    /// The message format's version (default 1).
    #[serde(default = "version_one")]
    pub version: u32,
    /// The statement (one SELECT or WITH).
    pub sql: String,
    /// Seconds between runs.
    pub every_s: Option<u64>,
    /// `latest`: the columns rows are keyed by.
    #[serde(default)]
    pub key: Vec<String>,
    /// `cursor`: the columns whose last values feed the next run.
    #[serde(default)]
    pub cursor: Vec<String>,
    /// `cursor`: where it starts.
    #[serde(default)]
    pub start: Vec<Json>,
    /// The `?`s, in order (cursor columns, or a request's parameters).
    #[serde(default)]
    pub params: Vec<String>,
    /// Rows sharing these become one item …
    #[serde(default)]
    pub group_by: Vec<String>,
    /// … with these columns as its `lines`.
    #[serde(default)]
    pub lines: Vec<String>,
    /// The query's own TOP/LIMIT, so a cut group waits.
    pub page_rows: Option<usize>,
    /// Items per message (default 100).
    pub max_items: Option<usize>,
    /// Bytes per message (default 1 MiB).
    pub max_bytes: Option<usize>,
    /// Seconds a run may take (default 30).
    pub timeout_s: Option<u64>,
    /// SQL Server: read without taking shared locks.
    #[serde(default)]
    pub read_uncommitted: bool,
}

fn version_one() -> u32 {
    1
}

/// JSON (a form's, or an application's) as a settings file's TOML: nulls, empty strings
/// and empty lists and tables left out (they mean "not set"); whole numbers as integers.
/// The Node's local API and the Site Manager's module settings both take JSON this way.
pub fn to_toml(v: &Json) -> std::io::Result<String> {
    fn conv(v: &Json) -> Option<toml::Value> {
        Some(match v {
            Json::Null => return None,
            Json::Bool(b) => toml::Value::Boolean(*b),
            Json::Number(n) => match n.as_i64() {
                Some(i) => toml::Value::Integer(i),
                None => toml::Value::Float(n.as_f64()?),
            },
            Json::String(s) if s.is_empty() => return None,
            Json::String(s) => toml::Value::String(s.clone()),
            Json::Array(a) => {
                let a: Vec<toml::Value> = a.iter().filter_map(conv).collect();
                if a.is_empty() {
                    return None;
                }
                toml::Value::Array(a)
            }
            Json::Object(o) => {
                let t: toml::Table = o
                    .iter()
                    .filter_map(|(k, v)| conv(v).map(|v| (k.clone(), v)))
                    .collect();
                if t.is_empty() {
                    return None;
                }
                toml::Value::Table(t)
            }
        })
    }
    let invalid = |m: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, m);
    let t = match conv(v) {
        Some(toml::Value::Table(t)) => t,
        None => toml::Table::new(),
        Some(_) => return Err(invalid("the settings are a table".into())),
    };
    toml::to_string(&t).map_err(|e| invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_are_off_unless_turned_on() {
        let s: Settings = toml::from_str(
            r#"
            [health]
            processes = ["a.exe"]
            [[modbus]]
            name = "plc"
            address = "127.0.0.1:502"
            [[http]]
            name = "w"
            url = "http://x/"
            enabled = true
            [sql]
            "#,
        )
        .unwrap();
        assert!(!s.health.unwrap().enabled);
        assert!(!s.modbus[0].enabled);
        assert!(s.http[0].enabled);
        assert!(!s.sql.unwrap().enabled);
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    /// A file that isn't TOML, or holds a value of the wrong type, is told by its place.
    #[test]
    fn a_settings_error_has_no_secret() {
        for text in [
            "[mqtt]\npassword = 12345678\n",
            "[mqtt]\npassword = hunter2\n",
        ] {
            let e = toml::from_str::<Settings>(text).unwrap_err();
            let why = unreadable("node.toml", text, &e);
            assert!(why.starts_with("node.toml can't be read"), "{why}");
            assert!(why.contains("line 2"), "{why}");
            assert!(
                !why.contains("12345678") && !why.contains("hunter2"),
                "{why}"
            );
        }
    }

    #[test]
    fn a_debug_line_has_no_secret() {
        let s: Settings = toml::from_str(
            r#"
            [mqtt]
            password = "hunter2"
            [[webhook]]
            name = "w"
            type = "t"
            token = "hunter2"
            [[http]]
            name = "p"
            url = "http://u:hunter2@plc/x?key=hunter2"
            headers = { Authorization = "hunter2" }
            body = "hunter2"
            [sql]
            [[sql.connection]]
            name = "c"
            password = "hunter2"
            connect = "PWD=hunter2"
            extra = "PWD=hunter2"
            "#,
        )
        .expect("settings");
        let line = format!("{:?}", s);
        assert!(!line.contains("hunter2"), "{line}");
    }
}
