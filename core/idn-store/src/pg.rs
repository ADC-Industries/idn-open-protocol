//! The store over an application's Postgres (spec/extensions/idn-store.md).
//!
//! The `postgres` crate's client runs a small runtime of its own and blocks on it, which
//! panics on a thread that is already inside a tokio runtime, and IDN's servers call their
//! store from both blocking threads and tokio's workers. So each connection lives on a
//! thread the store owns, and a transaction's statements are sent to it over a channel and
//! waited for: the caller blocks (as it did on redb's disk), the runtime is never entered
//! twice.
//!
//! - One writer connection, taken for a whole write transaction (one writer at a time, as
//!   redb), holding a session advisory lock for its schema: a second program on the same
//!   schema refuses to start instead of writing beside the first. Being the only
//!   writer, its transactions run at READ COMMITTED and never conflict, so they never have
//!   to be retried (SERIALIZABLE would only add retries for conflicts that can't happen).
//! - Reader connections, each read a REPEATABLE READ, READ ONLY transaction: one consistent
//!   view, as a redb read transaction is. The stores of a process that connect to the same
//!   database alike share them ([`pool`]), or each store has up to [`READERS`] of its own
//!   ([`PgConfig::pool`]). One is open from the start and stays; the others are opened when
//!   reads come while those open are busy, and closed once unused for a while
//!   ([`reader_idle`]). (With its own for each store, all open all the time, a server with a
//!   store for each of its tenants came to the database's limit with connections nobody used.)
//! - One table, `kv (tbl, k, v)`, keyed by (table name, key bytes): ranges are the primary
//!   key's index in order (bytea compares as bytes, the order redb sorts in), and a new
//!   logical table needs no migration.
//! - TLS as the URL's `sslmode` asks ([`super::pgtls`]), or none over a Unix socket.
//! - A server that is gone without a word is noticed in seconds ([`super::reach`]): every
//!   call then fails at once until it answers again.

use super::files::FileSeen;
use super::pgtls;
use super::reach::{self, Reach};
use idn_common::backoff::Backoff;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use postgres::config::SslMode;
use postgres::types::ToSql;
use postgres::{Client, NoTls, Statement};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError, Weak};
use std::time::{Duration, Instant};

mod pool;

/// The most reader connections the stores that share them have together, when
/// `IDN_STORE_POOL` doesn't say ([`PgConfig::pool`]); one store has one less at the most. A
/// process has as many connections as it has stores (their writers) and these; beyond them
/// only for the length of a read made inside another read or a write while all are busy.
pub const POOL: usize = 8;

/// The fewest there may be: one for a store, one it leaves to the others.
const POOL_LEAST: usize = 2;

/// The most reader connections a store has when it shares none ([`PgConfig::pool`]). Most reads are short (a few rows by key), but a long
/// one (a snapshot's copy, a scan) holds its reader until it ends: four leave the rest of
/// a server's reads room meanwhile.
pub const READERS: usize = 4;

/// Connections a store that shares no readers may keep open, what the application budgets for each store
/// (`max_connections`, a pooler's pool): the writer, the readers, and one more for reads
/// made inside a write. A store at rest has [`CONNECTIONS_IDLE`].
pub const CONNECTIONS: usize = READERS + 2;

/// Connections a store at rest keeps: the writer, which holds the schema's lock, and one
/// reader (one for all the stores that share their readers).
pub const CONNECTIONS_IDLE: usize = 2;

/// The schema version this build's tables are ([`INIT_SQL`] and the ones after it).
pub const SCHEMA_VERSION: i64 = 1;

/// The tables' first migration, as the application runs it (in the tenant's schema), or
/// as the program runs it on start when allowed ([`PgConfig::migrate`]).
pub const INIT_SQL: &str = include_str!("../migrations/postgres/0001_init.sql");

/// The advisory lock's first number, so the store's locks don't meet an application's own
/// (the second is the schema's hash). IDN's port block's first number.
const LOCK_CLASS: i32 = 29200;

/// How long the writer tries for the schema's lock before another program is taken to
/// hold it: a store just dropped may still hold it while the server ends its session.
const LOCK_WAIT: Duration = Duration::from_secs(3);

/// How long the writer waits between tries for the schema's lock.
const LOCK_RETRY: Duration = Duration::from_millis(100);

/// How long the writer keeps trying for the schema's lock when it connects again after
/// losing its connection: the server may not have seen the old session end yet (a
/// connection dropped by a NAT on the way is only noticed by keepalives), and the lock
/// is the writer's own, not another program's.
const LOCK_WAIT_AGAIN: Duration = Duration::from_secs(180);

/// The longest wait between tries for the lock when connecting again (the waits double
/// from [`LOCK_RETRY`] up to this).
const LOCK_RETRY_MAX: Duration = Duration::from_secs(5);

/// TCP keepalives on the store's connections when the URL doesn't set them: a connection
/// whose other end is gone (a NAT that dropped it) is noticed in about ten seconds, not the
/// system's two hours. Idle time before the first probe, the time between probes, and
/// the probes unanswered before the connection is given up. (A server busy with a slow
/// statement answers them: its system does.)
const KEEPALIVE_IDLE: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const KEEPALIVE_RETRIES: u32 = 3;

/// How long data sent may go unacknowledged before the connection is given up (Linux's
/// TCP_USER_TIMEOUT), when the URL doesn't say: a statement sent on a dead connection
/// fails instead of waiting for the system's retransmissions (about 15 minutes).
const USER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a call waits before the server is asked whether it is still there, when
/// `IDN_STORE_ANSWER_TIMEOUT` doesn't say ([`answer_timeout`]).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a call waits before the server is asked whether it is still there
/// ([`super::reach`]): `IDN_STORE_ANSWER_TIMEOUT` in seconds (0: never asked), else
/// [`ANSWER_TIMEOUT`].
fn answer_timeout(log_name: Option<&str>) -> Option<Duration> {
    let given = idn_common::switches::value("IDN_STORE_ANSWER_TIMEOUT");
    seconds("IDN_STORE_ANSWER_TIMEOUT", given, ANSWER_TIMEOUT, log_name)
}

/// The longest one statement of the writer may run when `IDN_STORE_STATEMENT_TIMEOUT`
/// doesn't say ([`statement_timeout`]): the store's statements are short, so one this
/// long is stuck, and it would hold the only writer.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(60);

/// The writer's statement timeout: `IDN_STORE_STATEMENT_TIMEOUT` in seconds (0: none),
/// else [`STATEMENT_TIMEOUT`].
fn statement_timeout(log_name: Option<&str>) -> Option<Duration> {
    let given = idn_common::switches::value("IDN_STORE_STATEMENT_TIMEOUT");
    seconds(
        "IDN_STORE_STATEMENT_TIMEOUT",
        given,
        STATEMENT_TIMEOUT,
        log_name,
    )
}

/// How long a connection beyond [`CONNECTIONS_IDLE`] stays open unused when
/// `IDN_STORE_READER_IDLE` doesn't say ([`reader_idle`]).
const READER_IDLE: Duration = Duration::from_secs(300);

/// How long a connection beyond [`CONNECTIONS_IDLE`] stays open unused: what the program said
/// ([`PgConfig::reader_idle`]), else `IDN_STORE_READER_IDLE` in seconds (0: for good), else
/// [`READER_IDLE`].
fn reader_idle(cfg: &PgConfig) -> Option<Duration> {
    if let Some(d) = cfg.reader_idle {
        return Some(d).filter(|d| !d.is_zero());
    }
    let given = idn_common::switches::value("IDN_STORE_READER_IDLE");
    seconds(
        "IDN_STORE_READER_IDLE",
        given,
        READER_IDLE,
        cfg.log_name.as_deref(),
    )
}

/// How many readers the stores share: what the program said ([`PgConfig::pool`]), else
/// `IDN_STORE_POOL`, else [`POOL`]; 0: none, each store has its own.
fn pool_size(cfg: &PgConfig, given: Option<String>) -> usize {
    let n = cfg.pool.unwrap_or_else(|| {
        let Some(v) = given else {
            return POOL;
        };
        v.trim().parse().unwrap_or_else(|_| {
            cfg.log(&format!(
                "store: IDN_STORE_POOL {v:?} is not a number of connections: using {POOL}"
            ));
            POOL
        })
    });
    if n == 0 { 0 } else { n.max(POOL_LEAST) }
}

/// The switch `name`'s value `given`, a number of seconds (0: `None`); `default` when it
/// isn't set, or isn't a number (said in the log).
fn seconds(
    name: &str,
    given: Option<String>,
    default: Duration,
    log_name: Option<&str>,
) -> Option<Duration> {
    let Some(v) = given else {
        return Some(default);
    };
    match v.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(n) => Some(Duration::from_secs(n)),
        Err(_) => {
            idn_common::log::log_as(
                log_name,
                &format!(
                    "store: {name} {v:?} is not a number of seconds: using {}",
                    default.as_secs()
                ),
            );
            Some(default)
        }
    }
}

/// The keepalive and user-timeout defaults set on a connection's config where the URL
/// left them unset. (The crate's idle time has no "unset": its own default, two hours,
/// is taken as unset.)
fn tune_tcp(c: &mut postgres::Config) {
    if c.get_keepalives_idle() == Duration::from_secs(2 * 60 * 60) {
        c.keepalives_idle(KEEPALIVE_IDLE);
    }
    if c.get_keepalives_interval().is_none() {
        c.keepalives_interval(KEEPALIVE_INTERVAL);
    }
    if c.get_keepalives_retries().is_none() {
        c.keepalives_retries(KEEPALIVE_RETRIES);
    }
    if c.get_tcp_user_timeout().is_none() {
        c.tcp_user_timeout(USER_TIMEOUT);
    }
}

/// How long a connection may take to open when the URL doesn't say.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// After a connection that couldn't be opened, calls fail at once for a while instead of
/// each waiting for the database in turn (the writer's calls stand in one queue): the
/// first such time, and the longest (they double while it stays away).
const DOWN_FIRST: Duration = Duration::from_millis(500);
const DOWN_MOST: Duration = Duration::from_secs(5);

/// The program's name to the database when it gives none ([`PgConfig::program`]).
const PROGRAM: &str = "idn-store";

/// The note that `sslmode` doesn't apply to a Unix socket has been logged (once a run,
/// after the name of the first store that found it).
static SOCKET_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The warning about a database reached over the network unchecked, logged once (after
/// the name of the first store that found it).
static UNCHECKED_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Where the store is, in Postgres.
#[derive(Clone)]
pub struct PgConfig {
    pub(super) url: String,
    schema: String,
    migrate: bool,
    program: String,
    /// The root CA file the server is checked against when the URL's `sslrootcert`
    /// names none ([`PgConfig::ca`]).
    ca: Option<std::path::PathBuf>,
    /// The key the state folder's files are sealed under in the database, and the one
    /// they were sealed under before ([`PgConfig::files_key`]).
    files_key: Option<[u8; 32]>,
    files_key_old: Option<[u8; 32]>,
    /// Rows not sealed are taken again ([`PgConfig::files_seal_again`]).
    files_seal_again: bool,
    /// The name the store's own log lines start with ([`PgConfig::log_name`]).
    log_name: Option<String>,
    /// How long a connection beyond those of a store at rest stays open unused
    /// ([`PgConfig::reader_idle`]).
    reader_idle: Option<Duration>,
    /// How many readers the stores that connect alike share ([`PgConfig::pool`]).
    pool: Option<usize>,
}

impl std::fmt::Debug for PgConfig {
    /// Never the URL: it may hold a password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgConfig")
            .field("schema", &self.schema)
            .field("migrate", &self.migrate)
            .field("program", &self.program)
            .field("ca", &self.ca)
            .field("files_key", &self.files_key.is_some())
            .field("log_name", &self.log_name)
            .finish_non_exhaustive()
    }
}

impl PgConfig {
    /// A database (`postgres://user:password@host:port/database?…`, or the key=value
    /// form) and the schema in it the store's tables are in (one per tenant: lower-case
    /// letters, digits and `_`, at most 63, not starting with a digit, no `__`, which only
    /// [`sibling`](Self::sibling) schemas have).
    pub fn new(url: &str, schema: &str) -> io::Result<PgConfig> {
        if !schema_ok(schema) {
            return Err(idn_common::err::invalid_input(format!(
                "the store's schema {schema:?}: lower-case letters, digits and _, at most 63, \
                 not starting with a digit, no __"
            )));
        }
        Ok(PgConfig::named(url, schema))
    }

    /// A config for a schema name already checked.
    fn named(url: &str, schema: &str) -> PgConfig {
        PgConfig {
            url: url.to_owned(),
            schema: schema.to_owned(),
            migrate: false,
            program: PROGRAM.to_owned(),
            ca: None,
            files_key: None,
            files_key_old: None,
            files_seal_again: false,
            log_name: None,
            reader_idle: None,
            pool: None,
        }
    }

    /// The program's name: Postgres's `application_name` when the URL sets none (seen in
    /// `pg_stat_activity`), and named to a second program that finds the schema taken.
    pub fn program(mut self, name: &str) -> PgConfig {
        self.program = name.to_owned();
        self
    }

    /// The name the store's own log lines start with (`[name] store: …`), as the lines of
    /// what opened it do: for a process that runs several stores, each under its own name.
    /// `None` (the default) or a blank name: the lines as they are.
    pub fn log_name(mut self, name: Option<&str>) -> PgConfig {
        self.log_name = name.map(str::to_owned);
        self
    }

    /// How long a connection beyond [`CONNECTIONS_IDLE`] stays open unused (zero: for good),
    /// before what `IDN_STORE_READER_IDLE` says (300 s when neither does).
    pub fn reader_idle(mut self, idle: Duration) -> PgConfig {
        self.reader_idle = Some(idle);
        self
    }

    /// How many reader connections the stores of this process that connect to the same
    /// database with the same settings share, before what `IDN_STORE_POOL` says ([`POOL`]
    /// when neither does; 1 is taken as 2). 0: none are shared, the store has up to
    /// [`READERS`] of its own. Stores share only when they say the same here.
    pub fn pool(mut self, most: usize) -> PgConfig {
        self.pool = Some(most);
        self
    }

    /// One of the store's own lines in the log, after its [`log_name`](Self::log_name).
    pub(crate) fn log(&self, msg: &str) {
        idn_common::log::log_as(self.log_name.as_deref(), msg);
    }

    /// The same database, in the schema `SCHEMA__PART` beside this one: another part of
    /// the program (Voice, the MQTT broker) with its own lock and writer, so parts
    /// whose tables share names never meet. The `__` is never in a schema given to
    /// [`new`](Self::new), so a sibling never meets another tenant's schema. Fails when
    /// the name would be too long.
    pub fn sibling(&self, part: &str) -> io::Result<PgConfig> {
        let name = format!("{}__{part}", self.schema);
        if !schema_ok(part) || !schema_chars_ok(&name) {
            return Err(idn_common::err::invalid_input(format!(
                "the store's part schema {name:?}: lower-case letters, digits and _, at most 63"
            )));
        }
        let mut c = PgConfig::named(&self.url, &name);
        c.migrate = self.migrate;
        c.program = self.program.clone();
        c.ca = self.ca.clone();
        c.files_key = self.files_key;
        c.files_key_old = self.files_key_old;
        c.files_seal_again = self.files_seal_again;
        c.log_name = self.log_name.clone();
        c.reader_idle = self.reader_idle;
        c.pool = self.pool;
        Ok(c)
    }

    /// The same database and settings in another schema.
    pub fn with_schema(&self, schema: &str) -> io::Result<PgConfig> {
        let mut c = PgConfig::new(&self.url, schema)?;
        c.migrate = self.migrate;
        c.program = self.program.clone();
        c.ca = self.ca.clone();
        c.files_key = self.files_key;
        c.files_key_old = self.files_key_old;
        c.files_seal_again = self.files_seal_again;
        c.log_name = self.log_name.clone();
        c.reader_idle = self.reader_idle;
        c.pool = self.pool;
        Ok(c)
    }

    /// Whether the program makes the schema and its tables at the start ([`INIT_SQL`])
    /// when they are missing or older; off: the application runs the migrations, and a
    /// schema without them is an error.
    pub fn migrate(mut self, on: bool) -> PgConfig {
        self.migrate = on;
        self
    }

    /// The root CA file the server's certificate is checked against (PEM), for a
    /// program that names it itself: used when the URL's `sslrootcert` names none, and
    /// before the switch `IDN_STORE_CA`. As with those, `require` or no `sslmode` at all
    /// then checks the server against it (`verify-ca`).
    pub fn ca(mut self, file: &std::path::Path) -> PgConfig {
        self.ca = Some(file.to_path_buf());
        self
    }

    /// Seals the state folder's files in the database (the `files` table: a CA's private
    /// keys among them) under `key`, so a copy of the database alone doesn't give them
    /// away: each row's data encrypted (ChaCha20-Poly1305, a key made from `key`), its
    /// digest keyed. The store's other tables are kept as they are. Rows already there
    /// are sealed at the next start. `old` is the key they were sealed under before: with
    /// it and a new `key` the rows are sealed again under the new one; with it and no
    /// `key` ([`files_key_old`](Self::files_key_old) alone) they are opened and kept
    /// unsealed. Without the key the rows were sealed under, the start fails.
    pub fn files_key(mut self, key: [u8; 32], old: Option<[u8; 32]>) -> PgConfig {
        self.files_key = Some(key);
        self.files_key_old = old;
        self
    }

    /// The key the files were sealed under, to stop sealing them (see
    /// [`files_key`](Self::files_key)).
    pub fn files_key_old(mut self, old: [u8; 32]) -> PgConfig {
        self.files_key = None;
        self.files_key_old = Some(old);
        self
    }

    /// At the next start the state folder's files are taken from the database as they are,
    /// and sealed again, though the folder knows they were sealed before: for an application
    /// that put a copy of its database back from before the sealing. Else such a start is
    /// refused, as rows that whoever can write to the database put there look the same.
    pub fn files_seal_again(mut self, on: bool) -> PgConfig {
        self.files_seal_again = on;
        self
    }

    /// The schema the store's tables are in.
    pub fn schema(&self) -> &str {
        &self.schema
    }
}

/// A schema name given by a user: as [`schema_chars_ok`], and no `__` (a sibling's mark).
fn schema_ok(s: &str) -> bool {
    schema_chars_ok(s) && !s.contains("__")
}

/// A schema name the store may use: lower-case letters, digits and `_`, at most 63, not
/// starting with a digit or `pg_`.
fn schema_chars_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !s.starts_with("pg_")
}

/// The store's error for one of the database's: the server's own words when it answered
/// with an error (its message, detail, hint and SQLSTATE code), else the client's, with
/// the system's reason for a failed connection. Never the connection string: neither
/// part holds it.
fn pg_err(e: postgres::Error) -> io::Error {
    let kind = if e.is_closed() {
        io::ErrorKind::ConnectionAborted
    } else {
        io::ErrorKind::Other
    };
    let text = match e.as_db_error() {
        Some(db) => server_said(db.message(), db.code().code(), db.detail(), db.hint()),
        None => {
            let io_cause =
                std::error::Error::source(&e).and_then(|s| s.downcast_ref::<io::Error>());
            match io_cause {
                Some(cause) => format!("database: {e}: {cause}"),
                None => format!("database: {e}"),
            }
        }
    };
    io::Error::new(kind, text)
}

/// An error the server answered with, in one line.
fn server_said(message: &str, code: &str, detail: Option<&str>, hint: Option<&str>) -> String {
    let mut s = format!("database: {message}");
    if let Some(d) = detail.filter(|d| !d.trim().is_empty()) {
        s.push_str(&format!("; {}", d.trim()));
    }
    if let Some(h) = hint.filter(|h| !h.trim().is_empty()) {
        s.push_str(&format!("; hint: {}", h.trim()));
    }
    s.push_str(&format!(" (SQLSTATE {code})"));
    s
}

fn lost() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "database: the connection was lost",
    )
}

/// A job for a connection's thread.
type Job = Box<dyn FnOnce(&mut Worker) + Send>;

/// How often a call that waits for the database looks whether the store is being closed.
const CLOSING_LOOK: Duration = Duration::from_millis(100);

/// While a store is closed, the time a call has beside its own for each megabyte it sends.
const CLOSING_PER_MB: Duration = Duration::from_secs(1);

/// How long calls may still take once the store is being closed ([`Pg::closing`]).
#[derive(Clone, Copy)]
struct Limits {
    /// When the closing began: a call on its way then has its time from there.
    from: Instant,
    /// No call goes on past this.
    until: Instant,
    /// The most one call waits for its answer.
    call: Duration,
}

/// The limits a store's connections share; none while it is in use.
type Closing = Arc<Mutex<Option<Limits>>>;

/// A call given up as the store closes.
fn unanswered() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "database: no answer in time while the store closes",
    )
}

/// `f`, which may wait: on a worker thread of a tokio runtime the runtime is told first
/// (`block_in_place`), so its other tasks go on meanwhile on another thread. (With every
/// worker waiting for a database that was gone, not even a page that needs no database was
/// answered.) Not to be called while a `LocalSet` is polled on a runtime of several
/// threads; no part of IDN uses one.
fn off_runtime<R>(f: impl FnOnce() -> R) -> R {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// A connection: its thread takes jobs in order.
#[derive(Clone)]
pub(super) struct Conn {
    cfg: Arc<PgConfig>,
    writer: bool,
    /// One of a [`pool`]: whatever store has it now, `cfg` and the rest here are that one's.
    shared: bool,
    n: usize,
    /// How long it stays connected unused; `None`: for good.
    idle: Option<Duration>,
    /// Its thread now, the same for every clone.
    seat: Arc<Mutex<Seat>>,
    closing: Closing,
    /// Whether the server is there: the store's.
    reach: Arc<Reach>,
    /// A call was given up as the store closes: its thread may be held by the database
    /// still, so no other is made.
    silent: Arc<AtomicBool>,
}

/// The thread a connection is on: another one takes its place when the server went while it
/// waited for an answer ([`Conn::leave`]).
struct Seat {
    jobs: mpsc::Sender<Job>,
    /// Goes up with each thread.
    turn: u64,
    /// The thread's own [`Worker::backend`].
    backend: Arc<AtomicI32>,
}

impl Conn {
    fn spawn(
        cfg: Arc<PgConfig>,
        writer: bool,
        n: usize,
        closing: &Closing,
        reach: &Arc<Reach>,
    ) -> io::Result<Conn> {
        Conn::spawn_for(cfg, writer, false, n, None, closing, reach)
    }

    /// [`spawn`](Self::spawn) for one whose connection is closed once unused for `idle`, and
    /// made again when it is used; `shared`: one of a [`pool`].
    fn spawn_for(
        cfg: Arc<PgConfig>,
        writer: bool,
        shared: bool,
        n: usize,
        idle: Option<Duration>,
        closing: &Closing,
        reach: &Arc<Reach>,
    ) -> io::Result<Conn> {
        let backend = Arc::new(AtomicI32::new(0));
        let mut w = Worker::new(&cfg, writer, closing, reach, backend.clone());
        w.idle = idle;
        w.shared = shared;
        let jobs = w.start(n)?;
        Ok(Conn {
            cfg,
            writer,
            shared,
            n,
            idle,
            seat: Arc::new(Mutex::new(Seat {
                jobs,
                turn: 0,
                backend,
            })),
            closing: closing.clone(),
            reach: reach.clone(),
            silent: Arc::default(),
        })
    }

    /// Begins a read's transaction, the connection being this store's from now on: a [`pool`]'s
    /// may have been another's before.
    fn begin_read(&self) -> io::Result<()> {
        let (cfg, closing) = (self.cfg.clone(), self.closing.clone());
        let reach = Arc::downgrade(&self.reach);
        self.call(move |w| {
            w.cfg = cfg;
            w.closing = closing;
            w.reach = reach;
            w.begin(false)
        })
    }

    /// Runs `f` on the connection's thread and waits for it: as long as it takes while the
    /// server is there ([`Reach`]), or while the store closes as long as [`Limits`] say.
    fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Worker) -> io::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        self.call_sending(0, f)
    }

    /// [`call`](Self::call) for one that sends `bytes` of data: while the store closes it
    /// has longer by [`CLOSING_PER_MB`].
    fn call_sending<R: Send + 'static>(
        &self,
        bytes: usize,
        f: impl FnOnce(&mut Worker) -> io::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        let began = Instant::now();
        let limits = || *self.closing.lock_ok();
        let closing = limits();
        if self.silent.load(Ordering::SeqCst) || closing.is_some_and(|l| began >= l.until) {
            return Err(unanswered());
        }
        // While the store closes, each connection asks for itself (nothing comes after it).
        let changes = match self.reach.begin() {
            Ok(n) => n,
            Err(_) if closing.is_some() => self.reach.changes(),
            Err(e) => return Err(e),
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let turn = {
            let seat = self.seat.lock_ok();
            seat.jobs
                .send(Box::new(move |w: &mut Worker| {
                    let _ = tx.send(f(w));
                }))
                .map_err(|_| lost())?;
            seat.turn
        };
        // Most answers are here at once: only a longer wait is told to the runtime.
        match rx.recv_timeout(CLOSING_LOOK) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(lost()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let more = CLOSING_PER_MB.mul_f64(bytes as f64 / (1 << 20) as f64);
        off_runtime(|| {
            loop {
                if let Some(l) = limits() {
                    if Instant::now() >= l.until.min(began.max(l.from) + l.call + more) {
                        self.silent.store(true, Ordering::SeqCst);
                        return Err(unanswered());
                    }
                } else if self.reach.changes() != changes {
                    // (Answered just before the server went.)
                    if let Ok(r) = rx.try_recv() {
                        return r;
                    }
                    self.leave(turn);
                    return Err(self.reach.error());
                } else {
                    self.reach.wonder(began.elapsed());
                }
                match rx.recv_timeout(CLOSING_LOOK) {
                    Ok(r) => return r,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(lost()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        })
    }

    /// The thread of `turn` is held by a server that is gone: a new one takes its place, and
    /// the old one ends by itself when its connection does, or when the server answers after
    /// all. A transaction that was open is lost with it.
    fn leave(&self, turn: u64) {
        let mut seat = self.seat.lock_ok();
        if seat.turn != turn {
            return;
        }
        // (The old session may hold the schema's lock still.)
        let backend = Arc::new(AtomicI32::new(seat.backend.load(Ordering::SeqCst)));
        let mut w = Worker::new(
            &self.cfg,
            self.writer,
            &self.closing,
            &self.reach,
            backend.clone(),
        );
        w.idle = self.idle;
        w.shared = self.shared;
        // What is asked of that transaction now, its commit too, fails.
        w.in_tx = true;
        w.failed = true;
        // (No thread to be had: the old one stays, and what is asked of it waits its turn.)
        if let Ok(jobs) = w.start(self.n) {
            *seat = Seat {
                jobs,
                turn: turn + 1,
                backend,
            };
        }
    }
}

/// A connection's own state, on its thread.
pub(super) struct Worker {
    cfg: Arc<PgConfig>,
    writer: bool,
    /// One of a [`pool`] ([`Conn::shared`]).
    shared: bool,
    /// The store's: while it closes, a call goes to the database however the last one
    /// ended (nothing comes after it).
    closing: Closing,
    /// The last connection couldn't be opened: until when calls fail at once, and why.
    /// (And when that try began: a server that went or came back since is tried at once.)
    down: Option<(Instant, io::ErrorKind, String, Instant)>,
    /// How long they do, growing while the database stays away.
    down_waits: Backoff,
    client: Option<Client>,
    /// Whether the server is there (held weakly: a thread the server holds doesn't keep it
    /// asked).
    reach: Weak<Reach>,
    /// When the client began to connect: one from before the server went is not used again.
    /// (A time, not [`Reach::changes`]: each store counts those for itself, and a [`pool`]'s
    /// connection goes from one to another.)
    since: Instant,
    /// The writer's last session on the server (its process id), once it has had one (0:
    /// none): connecting again, that session may still hold the schema's lock.
    backend: Arc<AtomicI32>,
    /// Statements prepared on this connection.
    stmts: Stmts,
    /// How long the connection stays open unused ([`Conn::spawn_for`]).
    idle: Option<Duration>,
    in_tx: bool,
    /// A statement in this transaction failed: Postgres has aborted it, and its COMMIT
    /// would quietly roll back. Commit then reports the failure.
    failed: bool,
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// The most statements kept prepared on a connection: a store has about 30 for its reads, and
/// a [`pool`]'s connection serves many stores, each with texts of its own (they name the
/// schema).
const STMTS_MOST: usize = 256;

/// Statements prepared on a connection, by their text (which names the schema, so one is never
/// another store's), those used last. One let go of is closed on the server too.
struct Stmts<S = Statement> {
    /// Each with when it was last used, by `uses`.
    by_text: HashMap<String, (S, u64)>,
    uses: u64,
}

impl<S: Clone> Stmts<S> {
    fn new() -> Stmts<S> {
        Stmts {
            by_text: HashMap::new(),
            uses: 0,
        }
    }

    fn clear(&mut self) {
        self.by_text.clear();
    }

    fn get(&mut self, sql: &str) -> Option<S> {
        self.uses += 1;
        let (s, used) = self.by_text.get_mut(sql)?;
        *used = self.uses;
        Some(s.clone())
    }

    /// Keeps `s`, in place of the one unused the longest when there are [`STMTS_MOST`].
    fn keep(&mut self, sql: &str, s: S) {
        if self.by_text.len() >= STMTS_MOST {
            let oldest = self.by_text.iter().min_by_key(|(_, (_, used))| *used);
            if let Some(k) = oldest.map(|(k, _)| k.clone()) {
                self.by_text.remove(&k);
            }
        }
        self.uses += 1;
        self.by_text.insert(sql.to_owned(), (s, self.uses));
    }
}

/// The settings `cfg`'s connections are made with, and those of their TLS: what the URL says,
/// and the store's own where it says nothing.
fn connection(cfg: &PgConfig) -> io::Result<(postgres::Config, pgtls::Settings)> {
    let tls = pgtls::settings_with(&cfg.url, cfg.ca.as_deref())?;
    let mut c: postgres::Config = tls.url.parse().map_err(pg_err)?;
    if c.get_connect_timeout().is_none() {
        c.connect_timeout(CONNECT_TIMEOUT);
    }
    if c.get_application_name().is_none() {
        c.application_name(&cfg.program);
    }
    tune_tcp(&mut c);
    Ok((c, tls))
}

impl Worker {
    fn new(
        cfg: &Arc<PgConfig>,
        writer: bool,
        closing: &Closing,
        reach: &Arc<Reach>,
        backend: Arc<AtomicI32>,
    ) -> Worker {
        Worker {
            cfg: cfg.clone(),
            writer,
            shared: false,
            closing: closing.clone(),
            down: None,
            down_waits: Backoff::new(DOWN_FIRST, DOWN_MOST).jitter(0.25),
            client: None,
            reach: Arc::downgrade(reach),
            since: Instant::now(),
            backend,
            stmts: Stmts::new(),
            idle: None,
            in_tx: false,
            failed: false,
        }
    }

    /// Its thread, which takes the jobs sent (`n`: a reader's number, for its name).
    fn start(mut self, n: usize) -> io::Result<mpsc::Sender<Job>> {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name(if self.writer {
                "idn-store-pg-w".to_owned()
            } else {
                format!("idn-store-pg-r{n}")
            })
            .spawn(move || {
                let w = &mut self;
                // Ends when every sender is gone (the store dropped); the client closes
                // with it.
                while let Some(job) = w.next_job(&rx) {
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(w)));
                    if r.is_err() {
                        // A state half changed: the connection starts again.
                        w.client = None;
                        w.stmts.clear();
                        w.in_tx = false;
                    }
                }
            })?;
        Ok(tx)
    }

    /// The next job; `None` once there are no more to come. A connection unused for
    /// [`idle`](Self::idle) is closed meanwhile (never in a transaction: whoever has it may be
    /// doing something else for long).
    fn next_job(&mut self, rx: &mpsc::Receiver<Job>) -> Option<Job> {
        while let Some(idle) = self.idle.filter(|_| self.client.is_some()) {
            match rx.recv_timeout(idle) {
                Ok(job) => return Some(job),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) if self.in_tx => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.client = None;
                    self.stmts.clear();
                }
            }
        }
        rx.recv().ok()
    }

    /// Whether the server went or came back at `t` or later.
    fn changed_since(&self, t: Instant) -> bool {
        self.reach.upgrade().is_some_and(|r| r.changed_since(t))
    }

    /// The connection was lost, or couldn't be made: is the server there at all?
    fn doubt(&self) {
        if let Some(r) = self.reach.upgrade() {
            r.doubt();
        }
    }

    /// Lets go of a connection from before the server went: its other end may be gone, and
    /// a statement on it would wait to find that out.
    fn let_go_if_old(&mut self) {
        if self.client.is_some() && self.changed_since(self.since) {
            self.client = None;
            self.stmts.clear();
            self.in_tx = false;
            self.failed = false;
        }
    }

    /// A new connection, unless the last try failed a moment ago ([`DOWN_FIRST`]): then
    /// that failure again, at once.
    fn connect(&mut self) -> io::Result<()> {
        self.client = None;
        self.stmts.clear();
        self.in_tx = false;
        if let Some((until, kind, why, then)) = &self.down
            && Instant::now() < *until
            && !self.changed_since(*then)
            && self.closing.lock_ok().is_none()
        {
            return Err(io::Error::new(*kind, why.clone()));
        }
        self.since = Instant::now();
        let r = self.open();
        match &r {
            Ok(()) => {
                self.down = None;
                self.down_waits.reset();
            }
            Err(e) => {
                let until = Instant::now() + self.down_waits.next();
                self.down = Some((until, e.kind(), e.to_string(), self.since));
                self.doubt();
            }
        }
        r
    }

    fn open(&mut self) -> io::Result<()> {
        let (mut c, tls) = connection(&self.cfg)?;
        if let Some(r) = self.reach.upgrade() {
            r.at(reach::places(&c));
        }
        // A statement timeout the URL sets (`options=-c statement_timeout=…`) is kept.
        let own_timeout = c
            .get_options()
            .is_some_and(|o| o.contains("statement_timeout"));
        // As libpq, `sslmode` says nothing about a Unix socket ([`pgtls::plan`]).
        let plan = pgtls::plan(tls.mode, &c);
        if plan == pgtls::Plan::PlainSocket
            && tls.mode != pgtls::Mode::Prefer
            && !SOCKET_SAID.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            self.cfg.log(&format!(
                "store: sslmode {} doesn't apply to a Unix socket: connecting without TLS, as libpq does",
                tls.mode.word()
            ));
        }
        if let Some(host) = pgtls::unchecked_remote(tls.mode, plan, &c)
            && !UNCHECKED_SAID.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            self.cfg.log(&format!(
                "store: WARNING: the database at {host} is reached over the network without \
                 checking who it is (sslmode {}): it holds the site's keys, so anyone between \
                 here and it could read them. Set sslmode=verify-full in IDN_STORE (and \
                 IDN_STORE_CA for a private CA)",
                tls.mode.word()
            ));
        }
        let mut client = if plan != pgtls::Plan::AsAsked {
            c.ssl_mode(SslMode::Disable)
                .connect(NoTls)
                .map_err(pg_err)?
        } else {
            let t = pgtls::Tls::new(tls.mode, tls.ca.as_deref())?;
            c.ssl_mode(t.ssl_mode()).connect(t).map_err(pg_err)?
        };
        let schema = quote_ident(&self.cfg.schema);
        if self.writer {
            // (First: a table held by another program's open transaction kept the check of
            // the schema waiting with no limit, and a stop during a start with it.)
            if !own_timeout && let Some(t) = statement_timeout(self.cfg.log_name.as_deref()) {
                client
                    .batch_execute(&format!("SET statement_timeout = {}", t.as_millis()))
                    .map_err(pg_err)?;
            }
            self.writer_setup(&mut client)?;
            self.writer_session(&mut client);
        }
        // (A shared one is no store's: a statement that doesn't name its schema fails.)
        let path = if self.shared {
            "pg_catalog"
        } else {
            schema.as_str()
        };
        client
            .batch_execute(&format!("SET search_path TO {path}"))
            .map_err(pg_err)?;
        self.client = Some(client);
        Ok(())
    }

    /// The writer's session settings once it holds the lock: the server's own keepalives
    /// on this session (so that a session whose client is gone ends, and its lock with
    /// it, in about ten seconds rather than the server's system default), and the session's
    /// process id kept for connecting again.
    fn writer_session(&mut self, c: &mut Client) {
        // Settable per session; a server (or pooler) that refuses them keeps its own.
        let _ = c.batch_execute(&format!(
            "SET tcp_keepalives_idle = {}; SET tcp_keepalives_interval = {}; \
             SET tcp_keepalives_count = {}",
            KEEPALIVE_IDLE.as_secs(),
            KEEPALIVE_INTERVAL.as_secs(),
            KEEPALIVE_RETRIES
        ));
        let pid = c
            .query_one("SELECT pg_backend_pid()", &[])
            .and_then(|r| r.try_get(0));
        self.backend.store(pid.unwrap_or(0), Ordering::SeqCst);
    }

    /// The writer's lock on the schema, then its tables checked (or made).
    fn writer_setup(&self, c: &mut Client) -> io::Result<()> {
        // A store of this schema dropped just now may hold the lock a little longer: the
        // server ends its session after the connection closes. Connecting again after a
        // lost connection, the lock is most likely this writer's own old session's, which
        // the server ends only when it notices the connection gone: then the writer asks
        // the server to end that session, and keeps trying for longer.
        let again = Some(self.backend.load(Ordering::SeqCst)).filter(|pid| *pid != 0);
        let start = std::time::Instant::now();
        let until = start
            + if again.is_some() {
                LOCK_WAIT_AGAIN
            } else {
                LOCK_WAIT
            };
        let mut pause = LOCK_RETRY;
        let mut longer = Backoff::new(LOCK_RETRY, LOCK_RETRY_MAX);
        longer.next();
        let mut said = false;
        let got = loop {
            let got: bool = c
                .query_one(
                    "SELECT pg_try_advisory_lock($1, hashtext($2))",
                    &[&LOCK_CLASS, &self.cfg.schema],
                )
                .and_then(|r| r.try_get(0))
                .map_err(pg_err)?;
            if got || std::time::Instant::now() >= until {
                break got;
            }
            if let Some(old) = again {
                if !said {
                    said = true;
                    self.cfg.log(&format!(
                        "store: connected again; the schema {:?}'s lock is still held \
                         (the lost session, process {old}): waiting up to {} s",
                        self.cfg.schema,
                        LOCK_WAIT_AGAIN.as_secs()
                    ));
                    self.end_old_session(c, old);
                }
                pause = longer.next();
            }
            std::thread::sleep(pause);
        };
        if got && said {
            self.cfg.log(&format!(
                "store: the schema {:?}'s lock taken again after {} s",
                self.cfg.schema,
                start.elapsed().as_secs()
            ));
        }
        if !got {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "database: another program is using the schema {:?} (this is {})",
                    self.cfg.schema, self.cfg.program
                ),
            ));
        }
        let schema = quote_ident(&self.cfg.schema);
        let version = |c: &mut Client| -> io::Result<Option<i64>> {
            let has_meta: bool = c
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM information_schema.tables \
                     WHERE table_schema = $1 AND table_name = 'meta')",
                    &[&self.cfg.schema],
                )
                .and_then(|r| r.try_get(0))
                .map_err(pg_err)?;
            if !has_meta {
                return Ok(None);
            }
            let v: Option<String> = c
                .query_opt(
                    format!("SELECT value FROM {schema}.meta WHERE key = 'schema_version'")
                        .as_str(),
                    &[],
                )
                .map_err(pg_err)?
                .map(|r| r.try_get(0))
                .transpose()
                .map_err(pg_err)?;
            Ok(Some(v.and_then(|v| v.trim().parse().ok()).unwrap_or(0)))
        };
        let have = version(c)?;
        if have.is_some_and(|v| v > SCHEMA_VERSION) {
            return Err(idn_common::err::other(format!(
                "database: the schema {:?} is version {}, newer than this {} ({SCHEMA_VERSION})",
                self.cfg.schema,
                have.unwrap_or(0),
                self.cfg.program
            )));
        }
        if have.is_some_and(|v| v == SCHEMA_VERSION) {
            return Ok(());
        }
        if !self.cfg.migrate {
            return Err(idn_common::err::other(format!(
                "database: the schema {:?} has no store tables (or older ones): run \
                 idn-store's migrations/postgres/*.sql in it, or let {} make them \
                 (IDN_STORE_MIGRATE=on where it takes the store from the environment; \
                 `migrate` where the program names the store)",
                self.cfg.schema, self.cfg.program
            )));
        }
        // The migration in its schema, all or nothing, for as long as it takes.
        let sql = format!(
            "BEGIN;\nSET LOCAL statement_timeout = 0;\nCREATE SCHEMA IF NOT EXISTS {schema};\nSET LOCAL search_path TO {schema};\n{INIT_SQL}\nCOMMIT;"
        );
        if let Err(e) = c.batch_execute(&sql) {
            let _ = c.batch_execute("ROLLBACK");
            return Err(pg_err(e));
        }
        self.cfg.log(&format!(
            "store: Postgres schema {:?} made (version {SCHEMA_VERSION})",
            self.cfg.schema
        ));
        Ok(())
    }

    /// Asks the server to end the writer's old session `pid` when it still holds the
    /// schema's lock (a process id the server since gave another session holds no such
    /// lock, so is never touched). Allowed for a session of the same role; a refusal
    /// leaves the wait for the server to notice the session gone.
    fn end_old_session(&self, c: &mut Client, pid: i32) {
        let r = c.query_one(
            "SELECT coalesce((SELECT pg_terminate_backend(l.pid) FROM pg_locks l \
             WHERE l.locktype = 'advisory' AND l.granted AND l.pid = $1 \
             AND l.classid = $2::int4::oid AND l.objid = hashtext($3)::oid \
             AND l.objsubid = 2 LIMIT 1), false)",
            &[&pid, &LOCK_CLASS, &self.cfg.schema],
        );
        match r.and_then(|r| r.try_get::<_, bool>(0)) {
            Ok(true) => self.cfg.log(&format!(
                "store: ended the lost session (process {pid}) holding the schema {:?}'s lock",
                self.cfg.schema
            )),
            Ok(false) => {}
            Err(e) => self.cfg.log(&format!(
                "store: couldn't end the lost session (process {pid}): {}",
                pg_err(e)
            )),
        }
    }

    /// A transaction begun, connecting (again) first if needed.
    fn begin(&mut self, write: bool) -> io::Result<()> {
        self.let_go_if_old();
        if self.in_tx {
            // Left open by a caller that went away: never carried into the next.
            let _ = self.end(false);
        }
        let sql = if write {
            "BEGIN"
        } else {
            "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY"
        };
        for attempt in 0..2 {
            if self.client.as_ref().is_none_or(|c| c.is_closed()) {
                self.connect()?;
            }
            let Some(c) = self.client.as_mut() else {
                return Err(lost());
            };
            match c.batch_execute(sql) {
                Ok(()) => {
                    self.in_tx = true;
                    self.failed = false;
                    return Ok(());
                }
                // A connection that went while idle: once more on a new one.
                Err(_) if attempt == 0 && c.is_closed() => {
                    self.client = None;
                }
                Err(e) => return Err(pg_err(e)),
            }
        }
        Err(lost())
    }

    /// Commits (or rolls back) the transaction.
    fn end(&mut self, commit: bool) -> io::Result<()> {
        if !self.in_tx {
            return Ok(());
        }
        self.in_tx = false;
        let failed = std::mem::take(&mut self.failed);
        let Some(c) = self.client.as_mut() else {
            return if commit { Err(lost()) } else { Ok(()) };
        };
        let r = if commit && !failed {
            c.batch_execute("COMMIT").map_err(pg_err)
        } else {
            let r = c.batch_execute("ROLLBACK").map_err(pg_err);
            if commit {
                Err(super::rb::db_err(super::NOTHING_KEPT))
            } else {
                r
            }
        };
        if c.is_closed() {
            self.client = None;
            self.stmts.clear();
        }
        r
    }

    /// Connected, for statements outside a transaction (each its own).
    fn ensure(&mut self) -> io::Result<()> {
        self.let_go_if_old();
        if self.in_tx {
            // Left open by one that couldn't end it (the server was away): a statement of
            // its own is never part of it.
            let _ = self.end(false);
        }
        if self.client.as_ref().is_none_or(|c| c.is_closed()) {
            self.connect()?;
        }
        Ok(())
    }

    /// Runs `f` with the client and the prepared statements; a failure marks the
    /// transaction failed, and a lost connection is let go of.
    fn run<R>(
        &mut self,
        f: impl FnOnce(&mut Client, &mut Stmts) -> Result<R, postgres::Error>,
    ) -> io::Result<R> {
        let Some(c) = self.client.as_mut() else {
            self.failed = true;
            return Err(lost());
        };
        match f(c, &mut self.stmts) {
            Ok(r) => Ok(r),
            Err(e) => {
                let closed = c.is_closed();
                self.failed = true;
                if closed {
                    self.client = None;
                    self.stmts.clear();
                    self.doubt();
                }
                Err(pg_err(e))
            }
        }
    }
}

/// A statement prepared once per connection.
fn prep(c: &mut Client, stmts: &mut Stmts, sql: &str) -> Result<Statement, postgres::Error> {
    if let Some(s) = stmts.get(sql) {
        return Ok(s);
    }
    let s = c.prepare(sql)?;
    stmts.keep(sql, s.clone());
    Ok(s)
}

/// The `AND k …` conditions for a range, numbering parameters from `next`; the keys in
/// their order.
fn bounds_sql(lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>, mut next: usize) -> (String, Vec<Vec<u8>>) {
    let mut sql = String::new();
    let mut keys = Vec::new();
    for (b, incl, excl) in [(lo, ">=", ">"), (hi, "<=", "<")] {
        let (op, k) = match b {
            Bound::Included(k) => (incl, k),
            Bound::Excluded(k) => (excl, k),
            Bound::Unbounded => continue,
        };
        sql.push_str(&format!(" AND k {op} ${next}"));
        next += 1;
        keys.push(k.clone());
    }
    (sql, keys)
}

/// A transaction's connection, as the store's [`super::Read`] and [`super::Write`] use it.
pub(crate) struct Session {
    conn: Conn,
    /// The store's table as its statements name it, the schema with it: the connection may
    /// serve other stores too.
    kv: String,
}

type RawRow = (Vec<u8>, Vec<u8>);

impl Session {
    /// A session on `conn`, which is the store's for now.
    fn new(conn: Conn) -> Session {
        let kv = format!("{}.kv", quote_ident(&conn.cfg.schema));
        Session { conn, kv }
    }

    pub(super) fn get(&self, tbl: &'static str, k: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
        let sql = format!("SELECT v FROM {} WHERE tbl = $1 AND k = $2", self.kv);
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query_opt(&s, &[&tbl, &k])?
                    .map(|r| r.try_get::<_, Vec<u8>>(0))
                    .transpose()
            })
        })
    }

    pub(super) fn page(
        &self,
        tbl: &'static str,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        rev: bool,
        limit: usize,
    ) -> io::Result<Vec<RawRow>> {
        let kv = self.kv.clone();
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let order = if rev { "DESC" } else { "ASC" };
                let sql = format!(
                    "SELECT k, v FROM {kv} WHERE tbl = $1{cond} ORDER BY k {order} LIMIT ${}",
                    2 + keys.len()
                );
                let s = prep(c, st, &sql)?;
                let limit = i64::try_from(limit).unwrap_or(i64::MAX);
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                p.push(&limit);
                c.query(&s, &p)?
                    .iter()
                    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
                    .collect()
            })
        })
    }

    pub(super) fn count(
        &self,
        tbl: &'static str,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> io::Result<u64> {
        let kv = self.kv.clone();
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let s = prep(
                    c,
                    st,
                    &format!("SELECT count(*) FROM {kv} WHERE tbl = $1{cond}"),
                )?;
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                let n: i64 = c.query_one(&s, &p)?.try_get(0)?;
                Ok(n.max(0) as u64)
            })
        })
    }

    pub(super) fn tables(&self) -> io::Result<Vec<String>> {
        // The distinct names by skipping through the index: one probe per table, not a scan of
        // every row.
        let sql = format!(
            "WITH RECURSIVE t AS ( \
               (SELECT tbl FROM {kv} ORDER BY tbl LIMIT 1) \
               UNION ALL \
               SELECT (SELECT r.tbl FROM {kv} r WHERE r.tbl > t.tbl ORDER BY r.tbl LIMIT 1) \
               FROM t WHERE t.tbl IS NOT NULL) \
             SELECT tbl FROM t WHERE tbl IS NOT NULL",
            kv = self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query(&s, &[])?.iter().map(|r| r.try_get(0)).collect()
            })
        })
    }

    pub(super) fn insert(&self, tbl: &'static str, k: Vec<u8>, v: Vec<u8>) -> io::Result<()> {
        let sql = format!(
            "INSERT INTO {} (tbl, k, v) VALUES ($1, $2, $3) \
             ON CONFLICT (tbl, k) DO UPDATE SET v = EXCLUDED.v",
            self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.execute(&s, &[&tbl, &k, &v])?;
                Ok(())
            })
        })
    }

    pub(super) fn remove(&self, tbl: &'static str, k: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
        let sql = format!(
            "DELETE FROM {} WHERE tbl = $1 AND k = $2 RETURNING v",
            self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query_opt(&s, &[&tbl, &k])?
                    .map(|r| r.try_get::<_, Vec<u8>>(0))
                    .transpose()
            })
        })
    }

    pub(super) fn pop(&self, tbl: &'static str, last: bool) -> io::Result<Option<RawRow>> {
        let order = if last { "DESC" } else { "ASC" };
        let sql = format!(
            "DELETE FROM {kv} WHERE tbl = $1 AND k = \
             (SELECT k FROM {kv} WHERE tbl = $1 ORDER BY k {order} LIMIT 1) \
             RETURNING k, v",
            kv = self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query_opt(&s, &[&tbl])?
                    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
                    .transpose()
            })
        })
    }

    pub(super) fn remove_range(
        &self,
        tbl: &'static str,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> io::Result<u64> {
        let kv = self.kv.clone();
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let s = prep(c, st, &format!("DELETE FROM {kv} WHERE tbl = $1{cond}"))?;
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                c.execute(&s, &p)
            })
        })
    }

    pub(super) fn remove_keys(&self, tbl: &'static str, keys: Vec<Vec<u8>>) -> io::Result<u64> {
        let sql = format!("DELETE FROM {} WHERE tbl = $1 AND k = ANY($2)", self.kv);
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.execute(&s, &[&tbl, &keys])
            })
        })
    }
}

thread_local! {
    /// The reads this thread is inside now, by store: a read inside a read uses the same
    /// connection and view, rather than wait for a second reader that every thread
    /// reading at once might be holding.
    static READING: RefCell<Vec<(usize, Conn)>> = const { RefCell::new(Vec::new()) };

    /// The stores this thread is writing in now, by store: a read inside a write never waits
    /// for a reader, which threads waiting for the writer might be holding.
    static WRITING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Every store's number, for [`READING`].
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

/// Ends a transaction however its closure ended (a panic included): rolled back unless
/// it was committed.
struct TxGuard {
    conn: Conn,
    done: bool,
}

impl Drop for TxGuard {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.call(|w| w.end(false));
        }
    }
}

/// Takes the write off [`WRITING`] when it ends.
struct WritingMark(usize);

impl Drop for WritingMark {
    fn drop(&mut self) {
        WRITING.with(|w| {
            let mut w = w.borrow_mut();
            if let Some(i) = w.iter().rposition(|id| *id == self.0) {
                w.remove(i);
            }
        });
    }
}

/// Takes the read off [`READING`] when it ends.
struct ReadingMark(usize);

impl Drop for ReadingMark {
    fn drop(&mut self) {
        READING.with(|r| {
            let mut r = r.borrow_mut();
            if let Some(i) = r.iter().rposition(|(id, _)| *id == self.0) {
                r.remove(i);
            }
        });
    }
}

/// The `meta` rows that are notes ([`Pg::notes`]): this, then the note's own key.
const NOTE: &str = "note.";

/// What a store opened beside its program refuses ([`Pg::open_beside`]).
fn refused_beside() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "store: opened beside its program: reads and notes only",
    )
}

/// The connections a store reads on.
enum Source {
    /// Its own.
    Own(Readers),
    /// Those of the stores that connect alike, and what this one brings to them.
    Shared(Arc<pool::Pool>, pool::Owner),
}

/// A store's own readers: those made so far that no read has now, made up to `most` as reads
/// come while the others are busy.
struct Readers {
    free: Mutex<FreeReaders>,
    returned: Condvar,
    most: usize,
    /// Another one, by its number, not connected yet.
    make: Box<dyn Fn(usize) -> io::Result<Conn> + Send + Sync>,
}

struct FreeReaders {
    conns: Vec<Conn>,
    made: usize,
}

impl Readers {
    /// Those of a store whose first reader is `first` (number 0, connected for good), `most`
    /// of them, each other's connection closed once unused for `idle`.
    fn new(first: Conn, most: usize, idle: Option<Duration>) -> Readers {
        let (cfg, closing, reach) = (
            first.cfg.clone(),
            first.closing.clone(),
            first.reach.clone(),
        );
        let make = Box::new(move |n| {
            Conn::spawn_for(cfg.clone(), false, false, n, idle, &closing, &reach)
        });
        Readers {
            free: Mutex::new(FreeReaders {
                conns: vec![first],
                made: 1,
            }),
            returned: Condvar::new(),
            most,
            make,
        }
    }

    /// A reader for one read: the free one with the lowest number, so the ones after it are
    /// left unused when few are needed; one more when none is free and there may be; else
    /// waited for. `first`: the first one alone.
    fn take(&self, first: bool) -> Conn {
        let mut free = self.free.lock_ok();
        loop {
            let at = (0..free.conns.len())
                .filter(|i| !first || free.conns[*i].n == 0)
                .min_by_key(|i| free.conns[*i].n);
            if let Some(i) = at {
                return free.conns.swap_remove(i);
            }
            if !first && free.made < self.most {
                // (No thread to be had: one that is out is waited for.)
                if let Ok(c) = (self.make)(free.made) {
                    free.made += 1;
                    return c;
                }
            }
            free = off_runtime(|| self.returned.wait_ok(free));
        }
    }

    fn give_back(&self, c: Conn) {
        self.free.lock_ok().conns.push(c);
        // (All of them: one may wait for the first reader alone.)
        self.returned.notify_all();
    }
}

/// The store's connections.
pub(crate) struct Pg {
    id: usize,
    cfg: Arc<PgConfig>,
    /// The writer; opened beside the program ([`Pg::open_beside`]), a connection for the
    /// notes only, which takes no lock.
    writer: Mutex<Conn>,
    /// Opened beside the program that owns the schema: every write, the files and the
    /// restore mark refused.
    beside: bool,
    readers: Source,
    /// The reader for reads inside a write, with readers of its own: only the thread holding the writer uses it,
    /// so it is never waited for. Made at the first such read, and closed while unused as the
    /// readers beyond the first are.
    in_write: OnceLock<Conn>,
    /// The state folder's files as last sent or written (files.rs).
    pub(super) files_seen: Mutex<HashMap<String, FileSeen>>,
    /// The files the last sync couldn't read, with why (files.rs).
    pub(super) files_unread: Mutex<BTreeMap<String, String>>,
    /// Since when the database's copy of the folder isn't whole (files.rs).
    pub(super) files_behind: Mutex<Option<crate::FilesBehind>>,
    /// The largest file the database holds a copy of (files.rs), in bytes.
    pub(super) files_cap: std::sync::atomic::AtomicU64,
    /// The share (percent) of the files kept that may be gone from the folder at once
    /// (files.rs).
    pub(super) files_hold_back: std::sync::atomic::AtomicU32,
    /// Folders under the state folder whose files are never kept (files.rs): `/`-separated
    /// paths, no slash at either end.
    pub(super) files_skip: Mutex<Vec<String>>,
    /// Which files under one folder are kept, once told (files.rs).
    pub(super) files_rule: Mutex<Option<crate::files::Rule>>,
    /// Held for the threads that send the files now and then: gone with the store, which
    /// wakes them to end at once and not at their next pass.
    pub(super) files_stop: Mutex<Vec<mpsc::Sender<()>>>,
    /// The last sync was asked for: those threads send nothing more (files.rs).
    pub(super) files_over: std::sync::atomic::AtomicBool,
    /// The keys the files are sealed under: the one given and the one before it.
    /// (Boxed: two keys' state would make this by far the larger kind of store.)
    files_keys: Box<(Option<crate::files::Sealer>, Option<crate::files::Sealer>)>,
    /// How long calls may take, once the store is being closed.
    closing: Closing,
    /// Whether the server is there.
    reach: Arc<Reach>,
}

impl Pg {
    pub(crate) fn open(cfg: &PgConfig) -> io::Result<Pg> {
        let cfg = Arc::new(cfg.clone());
        let closing = Closing::default();
        let reach = Reach::new(cfg.clone(), answer_timeout(cfg.log_name.as_deref()));
        // The writer first: its lock and the schema's check fail the start before any
        // reader connects.
        let writer = Conn::spawn(cfg.clone(), true, 0, &closing, &reach)?;
        writer.call(|w| w.ensure())?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let most = pool_size(&cfg, idn_common::switches::value("IDN_STORE_POOL"));
        let readers = if most == 0 {
            let reader = Conn::spawn(cfg.clone(), false, 0, &closing, &reach)?;
            reader.call(|w| w.ensure())?;
            Source::Own(Readers::new(reader, READERS, reader_idle(&cfg)))
        } else {
            let of = pool::Owner {
                id,
                cfg: cfg.clone(),
                closing: closing.clone(),
                reach: reach.clone(),
                // (As long as a statement may run, but never without an end.)
                wait: statement_timeout(cfg.log_name.as_deref()).unwrap_or(STATEMENT_TIMEOUT),
            };
            Source::Shared(pool::Pool::of(&cfg, most)?, of)
        };
        let files_keys = Box::new((
            cfg.files_key.as_ref().map(crate::files::Sealer::new),
            cfg.files_key_old.as_ref().map(crate::files::Sealer::new),
        ));
        let pg = Pg {
            id,
            cfg,
            writer: Mutex::new(writer),
            beside: false,
            readers,
            in_write: OnceLock::new(),
            files_seen: Mutex::new(HashMap::new()),
            files_unread: Mutex::new(BTreeMap::new()),
            files_behind: Mutex::new(None),
            files_cap: crate::files::MAX_FILE.into(),
            files_hold_back: crate::files::HOLD_BACK_PERCENT.into(),
            files_skip: Mutex::new(Vec::new()),
            files_rule: Mutex::new(None),
            files_stop: Mutex::new(Vec::new()),
            files_over: false.into(),
            files_keys,
            closing,
            reach,
        };
        // The pool's first connection is made at the start too, so that one that can't be is
        // an error here. (Other stores already read on the pool: nothing to find out.)
        if let Source::Shared(pool, _) = &pg.readers
            && pool.is_new()
        {
            pg.read(|_| Ok(()))?;
        }
        Ok(pg)
    }

    /// The store opened beside the program that owns the schema, running or not (that
    /// program's own command line): one reader and one connection for the notes, neither
    /// taking the schema's lock, so the program's start and its writes go on as if it
    /// weren't there. Reads and the notes only; every write, the files and the restore
    /// mark are refused. The schema must have the store's tables at this build's version
    /// (nothing is made here).
    pub(crate) fn open_beside(cfg: &PgConfig) -> io::Result<Pg> {
        let cfg = Arc::new(cfg.clone());
        let closing = Closing::default();
        let reach = Reach::new(cfg.clone(), answer_timeout(cfg.log_name.as_deref()));
        let notes = Conn::spawn(cfg.clone(), false, 1, &closing, &reach)?;
        let schema = cfg.schema.clone();
        let have: Option<i64> = notes.call(move |w| {
            w.ensure()?;
            w.run(move |c, _| {
                let has_meta: bool = c
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM information_schema.tables \
                         WHERE table_schema = $1 AND table_name = 'meta')",
                        &[&schema],
                    )?
                    .try_get(0)?;
                if !has_meta {
                    return Ok(None);
                }
                let v: Option<String> = c
                    .query_opt("SELECT value FROM meta WHERE key = 'schema_version'", &[])?
                    .map(|r| r.try_get(0))
                    .transpose()?;
                Ok(Some(v.and_then(|v| v.trim().parse().ok()).unwrap_or(0)))
            })
        })?;
        // (Not made yet: `NotFound`, so the program's command line can tell it from a
        // database it can't reach.)
        if have.is_none_or(|v| v == 0) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "database: the schema {:?} has no store tables yet: start {} once first",
                    cfg.schema, cfg.program
                ),
            ));
        }
        if have != Some(SCHEMA_VERSION) {
            return Err(idn_common::err::other(format!(
                "database: the schema {:?} is not this {}'s version ({SCHEMA_VERSION})",
                cfg.schema, cfg.program
            )));
        }
        let reader = Conn::spawn(cfg.clone(), false, 0, &closing, &reach)?;
        reader.call(|w| w.ensure())?;
        let files_keys = Box::new((
            cfg.files_key.as_ref().map(crate::files::Sealer::new),
            cfg.files_key_old.as_ref().map(crate::files::Sealer::new),
        ));
        Ok(Pg {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            cfg,
            writer: Mutex::new(notes),
            beside: true,
            readers: Source::Own(Readers::new(reader, 1, None)),
            in_write: OnceLock::new(),
            files_seen: Mutex::new(HashMap::new()),
            files_unread: Mutex::new(BTreeMap::new()),
            files_behind: Mutex::new(None),
            files_cap: crate::files::MAX_FILE.into(),
            files_hold_back: crate::files::HOLD_BACK_PERCENT.into(),
            files_skip: Mutex::new(Vec::new()),
            files_rule: Mutex::new(None),
            files_stop: Mutex::new(Vec::new()),
            files_over: false.into(),
            files_keys,
            closing,
            reach,
        })
    }

    /// The store is being closed: from now on a call waits `call` at most for its answer
    /// (one on its way too, from now), and none past `until`; a connection that gave none
    /// in time isn't asked again.
    pub(super) fn closing(&self, until: Instant, call: Duration) {
        *self.closing.lock_ok() = Some(Limits {
            from: Instant::now(),
            until,
            call,
        });
    }

    /// Whether the writer's connection gave no answer in time since
    /// [`closing`](Self::closing). (Not asked of the lock's holder: it may be waiting.)
    pub(super) fn gave_up(&self) -> bool {
        self.writer
            .try_lock()
            .is_ok_and(|c| c.silent.load(Ordering::SeqCst))
    }

    /// Since when the server gives no answer (ms since 1970); `None` while it does, as far
    /// as is known. Never waits.
    pub(super) fn away_since_ms(&self) -> Option<i64> {
        self.reach.away_since_ms()
    }

    /// The writer, waited for (off the runtime, [`off_runtime`]).
    fn writer(&self) -> MutexGuard<'_, Conn> {
        match self.writer.try_lock() {
            Ok(c) => c,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => off_runtime(|| self.writer.lock_ok()),
        }
    }

    /// The one of its own readers for reads inside a write, made at the first of them.
    fn for_reads_in_a_write(&self, readers: &Readers) -> io::Result<Conn> {
        if let Some(c) = self.in_write.get() {
            return Ok(c.clone());
        }
        let c = (readers.make)(READERS)?;
        Ok(self.in_write.get_or_init(|| c).clone())
    }

    /// The key the files are sealed under and the one before it (files.rs).
    pub(super) fn files_keys(
        &self,
    ) -> (Option<&crate::files::Sealer>, Option<&crate::files::Sealer>) {
        (self.files_keys.0.as_ref(), self.files_keys.1.as_ref())
    }

    /// Whether rows not sealed are taken again ([`PgConfig::files_seal_again`]).
    pub(super) fn files_seal_again(&self) -> bool {
        self.cfg.files_seal_again
    }

    pub(super) fn describe(&self) -> String {
        format!("postgres (schema {})", self.cfg.schema)
    }

    /// One of the store's own lines in the log, after its config's
    /// [`log_name`](PgConfig::log_name).
    pub(crate) fn log(&self, msg: &str) {
        self.cfg.log(msg);
    }

    /// The name the store's own log lines start with ([`PgConfig::log_name`]).
    pub(crate) fn log_name(&self) -> Option<&str> {
        self.cfg.log_name.as_deref()
    }

    pub(super) fn read<T>(&self, f: impl FnOnce(&Session) -> io::Result<T>) -> io::Result<T> {
        let inside = READING.with(|r| {
            r.borrow()
                .iter()
                .rev()
                .find(|(id, _)| *id == self.id)
                .map(|(_, c)| c.clone())
        });
        if let Some(conn) = inside {
            return f(&Session::new(conn));
        }
        match &self.readers {
            Source::Own(readers) => self.read_own(readers, f),
            Source::Shared(pool, of) => self.read_shared(pool, of, f),
        }
    }

    /// A read on a connection of the pool.
    fn read_shared<T>(
        &self,
        pool: &pool::Pool,
        of: &pool::Owner,
        f: impl FnOnce(&Session) -> io::Result<T>,
    ) -> io::Result<T> {
        // Whoever has the pool's connections may be waiting for what this thread is in.
        let wait =
            READING.with(|r| r.borrow().is_empty()) && WRITING.with(|w| w.borrow().is_empty());
        let mut lease = pool.take(of, false, wait)?;
        if let Err(e) = lease.conn.begin_read() {
            if !wait || lease.n == Some(0) || self.closing.lock_ok().is_some() {
                return Err(e);
            }
            // (One more connection wasn't to be had, the database at its limit: the one that
            // is always there is waited for.)
            drop(lease);
            lease = pool.take(of, true, wait)?;
            lease.conn.begin_read()?;
        }
        lease.clean = false;
        let (out, ended) = self.on_reader(&lease.conn, f);
        lease.clean = ended;
        out
    }

    /// A read on one of the store's own readers.
    fn read_own<T>(
        &self,
        readers: &Readers,
        f: impl FnOnce(&Session) -> io::Result<T>,
    ) -> io::Result<T> {
        // Back to the pool however the read ends.
        struct Lease<'a>(&'a Readers, Option<Conn>);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                if let Some(c) = self.1.take() {
                    self.0.give_back(c);
                }
            }
        }
        let writing = WRITING.with(|w| w.borrow().contains(&self.id));
        let lease = |first: bool| {
            let conn = readers.take(first);
            (conn.clone(), Some(Lease(readers, Some(conn))))
        };
        let (conn, _lease) = if writing {
            // Its own view of what is committed, as a redb read inside a write sees.
            let conn = self.for_reads_in_a_write(readers)?;
            conn.begin_read()?;
            (conn, None)
        } else {
            let (conn, held) = lease(false);
            match conn.begin_read() {
                Ok(()) => (conn, held),
                // (One more connection wasn't to be had, the database at its limit: the
                // reader that is always there is waited for.)
                Err(_) if conn.n > 0 && self.closing.lock_ok().is_none() => {
                    drop(held);
                    let (conn, held) = lease(true);
                    conn.begin_read()?;
                    (conn, held)
                }
                Err(e) => return Err(e),
            }
        };
        self.on_reader(&conn, f).0
    }

    /// Runs `f` in the read begun on `conn` and ends that read; whether it is ended for sure.
    fn on_reader<T>(
        &self,
        conn: &Conn,
        f: impl FnOnce(&Session) -> io::Result<T>,
    ) -> (io::Result<T>, bool) {
        let mut guard = TxGuard {
            conn: conn.clone(),
            done: false,
        };
        READING.with(|r| r.borrow_mut().push((self.id, conn.clone())));
        let mark = ReadingMark(self.id);
        let out = f(&Session::new(conn.clone()));
        drop(mark);
        // A read keeps nothing: it ends the same way whatever `f` returned, and a
        // rollback that fails doesn't take the place of what `f` read.
        guard.done = true;
        let ended = conn.call(|w| w.end(false));
        if let Err(e) = &ended {
            self.cfg.log(&format!("store: ending a read: {e}"));
        }
        (out, ended.is_ok())
    }

    pub(super) fn write<T>(&self, f: impl FnOnce(&Session) -> io::Result<T>) -> io::Result<T> {
        if self.beside {
            return Err(refused_beside());
        }
        let conn = self.writer();
        conn.call(|w| w.begin(true))?;
        WRITING.with(|w| w.borrow_mut().push(self.id));
        let _mark = WritingMark(self.id);
        let mut guard = TxGuard {
            conn: conn.clone(),
            done: false,
        };
        let out = f(&Session::new(conn.clone()))?;
        guard.done = true;
        conn.call(|w| w.end(true))?;
        Ok(out)
    }

    /// Runs `f` on the writer's connection outside a transaction (each statement its
    /// own), between write transactions.
    pub(super) fn on_writer<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Client) -> Result<R, postgres::Error> + Send + 'static,
    ) -> io::Result<R> {
        self.on_writer_sending(0, f)
    }

    /// [`on_writer`](Self::on_writer) for a statement with `bytes` of data.
    pub(super) fn on_writer_sending<R: Send + 'static>(
        &self,
        bytes: usize,
        f: impl FnOnce(&mut Client) -> Result<R, postgres::Error> + Send + 'static,
    ) -> io::Result<R> {
        if self.beside {
            return Err(refused_beside());
        }
        self.on_own(bytes, f)
    }

    /// [`on_writer`](Self::on_writer), or opened beside the program, on the connection
    /// for the notes: for the notes alone.
    fn on_own<R: Send + 'static>(
        &self,
        bytes: usize,
        f: impl FnOnce(&mut Client) -> Result<R, postgres::Error> + Send + 'static,
    ) -> io::Result<R> {
        let conn = self.writer();
        conn.call_sending(bytes, move |w| {
            w.ensure()?;
            w.run(|c, _| f(c))
        })
    }

    /// [`on_writer`](Self::on_writer) for a statement that only reads: a connection that
    /// went while idle (the server started again) is made anew and asked once more, as a
    /// transaction's beginning is.
    pub(super) fn ask_writer<R: Send + 'static>(
        &self,
        f: impl Fn(&mut Client) -> Result<R, postgres::Error> + Send + 'static,
    ) -> io::Result<R> {
        if self.beside {
            return Err(refused_beside());
        }
        self.ask_own(f)
    }

    /// [`on_own`](Self::on_own), asked once more as [`ask_writer`](Self::ask_writer).
    fn ask_own<R: Send + 'static>(
        &self,
        f: impl Fn(&mut Client) -> Result<R, postgres::Error> + Send + 'static,
    ) -> io::Result<R> {
        let conn = self.writer();
        conn.call(move |w| {
            w.ensure()?;
            match w.run(|c, _| f(c)) {
                // (`run` lets go of a connection that was lost, and of no other.)
                Err(_) if w.client.is_none() => {
                    w.ensure()?;
                    w.run(|c, _| f(c))
                }
                r => r,
            }
        })
    }

    /// The notes whose keys start with `prefix` (each key without [`NOTE`]), in the
    /// order of their keys.
    pub(super) fn notes(&self, prefix: &str) -> io::Result<Vec<(String, String)>> {
        let p = format!("{NOTE}{prefix}");
        let rows = self.ask_own(move |c| {
            c.query(
                "SELECT key, value FROM meta WHERE starts_with(key, $1) ORDER BY key",
                &[&p],
            )?
            .iter()
            .map(|r| Ok((r.try_get::<_, String>(0)?, r.try_get::<_, String>(1)?)))
            .collect::<Result<Vec<(String, String)>, postgres::Error>>()
        })?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(NOTE)?.to_owned(), v)))
            .collect())
    }

    /// Sets the note `key` to `value`.
    pub(super) fn set_note(&self, key: &str, value: &str) -> io::Result<()> {
        let (key, value) = (format!("{NOTE}{key}"), value.to_owned());
        self.on_own(0, move |c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&key, &value],
            )
            .map(drop)
        })
    }

    /// Takes the note `key` away if it is still `value`; whether it was.
    pub(super) fn take_note(&self, key: &str, value: &str) -> io::Result<bool> {
        let (key, value) = (format!("{NOTE}{key}"), value.to_owned());
        self.on_own(0, move |c| {
            c.execute(
                "DELETE FROM meta WHERE key = $1 AND value = $2",
                &[&key, &value],
            )
            .map(|n| n > 0)
        })
    }

    pub(super) fn meta_get(&self, key: &str) -> io::Result<Option<String>> {
        let key = key.to_owned();
        self.ask_writer(move |c| {
            Ok(
                c.query_opt("SELECT value FROM meta WHERE key = $1", &[&key])?
                    .map(|r| r.get::<_, String>(0)),
            )
        })
    }

    pub(super) fn meta_set(&self, key: &str, value: &str) -> io::Result<()> {
        let (key, value) = (key.to_owned(), value.to_owned());
        self.on_writer(move |c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&key, &value],
            )
            .map(drop)
        })
    }

    pub(super) fn restored(&self) -> io::Result<bool> {
        self.ask_writer(|c| {
            Ok(
                c.query_opt("SELECT 1 FROM meta WHERE key = 'restored'", &[])?
                    .is_some(),
            )
        })
    }

    /// Sets the restore mark (kept as it is when already set).
    pub(super) fn mark_restored(&self) -> io::Result<()> {
        self.on_writer(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('restored', '1') \
                 ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map(drop)
        })
    }

    pub(super) fn clear_restored(&self) -> io::Result<()> {
        self.on_writer(|c| {
            c.execute("DELETE FROM meta WHERE key = 'restored'", &[])
                .map(drop)
        })
    }
}

impl Pg {
    /// Drops the schema with everything in it.
    pub(super) fn drop_schema(&self) -> io::Result<()> {
        let schema = quote_ident(&self.cfg.schema);
        self.on_writer(move |c| c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE")))
    }
}

#[cfg(test)]
mod tests {
    use super::super::reach::tests::{Fake, until};
    use super::*;

    #[test]
    fn schema_names() {
        assert!(schema_ok("idn"));
        assert!(schema_ok("tenant_42"));
        assert!(!schema_ok("Tenant"));
        assert!(!schema_ok("4x"));
        assert!(!schema_ok("a-b"));
        assert!(!schema_ok("pg_catalog"));
        assert!(!schema_ok(""));
        assert!(!schema_ok(&"a".repeat(64)));
        // A sibling's mark, never a user's.
        assert!(!schema_ok("a__voice"));
        assert!(schema_chars_ok("a__voice"));
    }

    #[test]
    fn the_url_is_never_shown() {
        let c = PgConfig::new("postgres://u:secret@db/x", "idn").unwrap();
        assert!(!format!("{c:?}").contains("secret"));
    }

    #[test]
    fn a_sibling_is_a_schema_beside() {
        let c = PgConfig::new("postgres://u:secret@db/x", "tenant_a")
            .unwrap()
            .migrate(true)
            .program("idn-site-manager")
            .log_name(Some("acme"));
        let v = c.sibling("voice").unwrap();
        assert_eq!(v.schema(), "tenant_a__voice");
        // Another tenant can't be named as a sibling is.
        assert!(PgConfig::new("postgres://db/x", "tenant_a__voice").is_err());
        assert!(c.sibling("").is_err());
        assert!(v.migrate && v.program == "idn-site-manager" && v.url == c.url);
        assert_eq!(v.log_name.as_deref(), Some("acme"));
        let t = c.with_schema("tenant_b").unwrap();
        assert_eq!(t.log_name.as_deref(), Some("acme"));
        assert!(c.sibling("Voice").is_err());
        let long = PgConfig::new("postgres://db/x", &"a".repeat(60)).unwrap();
        assert!(long.sibling("voice").is_err());
    }

    #[test]
    fn range_conditions() {
        let (sql, keys) = bounds_sql(&Bound::Included(vec![1]), &Bound::Excluded(vec![9]), 2);
        assert_eq!(sql, " AND k >= $2 AND k < $3");
        assert_eq!(keys, vec![vec![1], vec![9]]);
        let (sql, keys) = bounds_sql(&Bound::Unbounded, &Bound::Included(vec![9]), 2);
        assert_eq!(sql, " AND k <= $2");
        assert_eq!(keys.len(), 1);
        let (sql, _) = bounds_sql(&Bound::Unbounded, &Bound::Unbounded, 2);
        assert!(sql.is_empty());
    }

    #[test]
    fn keepalives_unless_the_url_sets_them() {
        let mut c: postgres::Config = "postgres://db/x".parse().unwrap();
        tune_tcp(&mut c);
        assert_eq!(c.get_keepalives_idle(), KEEPALIVE_IDLE);
        assert_eq!(c.get_keepalives_interval(), Some(KEEPALIVE_INTERVAL));
        assert_eq!(c.get_keepalives_retries(), Some(KEEPALIVE_RETRIES));
        assert_eq!(c.get_tcp_user_timeout(), Some(&USER_TIMEOUT));
        let mut c: postgres::Config =
            "host=db dbname=x keepalives_idle=5 keepalives_retries=9 tcp_user_timeout=7000"
                .parse()
                .unwrap();
        tune_tcp(&mut c);
        assert_eq!(c.get_keepalives_idle(), Duration::from_secs(5));
        assert_eq!(c.get_keepalives_retries(), Some(9));
        assert_eq!(c.get_tcp_user_timeout(), Some(&Duration::from_secs(7)));
    }

    #[test]
    fn the_servers_words_are_passed_on() {
        let s = server_said(
            "permission denied for database idn",
            "42501",
            None,
            Some("Grant CREATE on it."),
        );
        assert_eq!(
            s,
            "database: permission denied for database idn; hint: Grant CREATE on it. \
             (SQLSTATE 42501)"
        );
        let s = server_said("relation \"kv\" does not exist", "42P01", Some(" "), None);
        assert_eq!(
            s,
            "database: relation \"kv\" does not exist (SQLSTATE 42P01)"
        );
    }

    #[test]
    fn a_failed_connection_says_why_without_the_url() {
        // Nothing listens on port 1: the system's reason comes with the client's words.
        let mut c: postgres::Config = "postgres://u:secret@127.0.0.1:1/x".parse().unwrap();
        c.connect_timeout(Duration::from_secs(2));
        let Err(e) = c.connect(NoTls) else {
            panic!("connected to port 1");
        };
        let e = pg_err(e).to_string();
        assert!(e.starts_with("database: "), "{e}");
        assert!(!e.contains("secret") && !e.contains("://"), "{e}");
    }

    /// A database that takes the connection and never answers: a call that waits for it
    /// ends soon after the store is told to close, the next one at once, and none is made
    /// past the closing's end.
    #[test]
    fn a_closing_store_gives_up_on_a_database_that_doesnt_answer() {
        const LONG: Duration = Duration::from_secs(60);
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let url = format!("postgres://u@127.0.0.1:{port}/x");
        let cfg = Arc::new(PgConfig::new(&url, "idn").unwrap());
        let closing = Closing::default();
        let reach = Reach::new(cfg.clone(), None);
        let conn = Conn::spawn(cfg.clone(), true, 0, &closing, &reach).unwrap();
        let waiting = conn.clone();
        let t = std::thread::spawn(move || waiting.call(|w| w.ensure()));
        std::thread::sleep(CLOSING_LOOK * 3);
        assert!(!t.is_finished(), "in use it waits");
        let began = Instant::now();
        *closing.lock_ok() = Some(Limits {
            from: began,
            until: began + LONG,
            call: Duration::from_millis(200),
        });
        let e = t.join().unwrap().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() >= Duration::from_millis(200));
        assert!(began.elapsed() < LONG / 2, "{:?}", began.elapsed());
        // (Its thread is held still: nothing more is handed to it.)
        assert!(conn.call(|_| Ok(())).is_err());
        // One that answers is asked as ever, until the end.
        let other = Conn::spawn(cfg, false, 0, &closing, &reach).unwrap();
        assert!(other.call(|_| Ok(())).is_ok());
        closing.lock_ok().as_mut().unwrap().until = began;
        assert!(other.call(|_| Ok(())).is_err());
    }

    /// After a connection that couldn't be opened the next call fails with the same words
    /// at once, the database not asked, until its time is over or the store closes.
    #[test]
    fn a_database_that_is_down_is_not_waited_for_by_every_call() {
        // (A port just let go of: nothing listens there.)
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("postgres://u@127.0.0.1:{port}/x");
        let cfg = Arc::new(PgConfig::new(&url, "idn").unwrap());
        let closing = Closing::default();
        // (Not asked after: this is the connection's own wait.)
        let reach = Reach::new(cfg.clone(), None);
        let conn = Conn::spawn(cfg, true, 0, &closing, &reach).unwrap();
        let until = |c: &Conn| c.call(|w| Ok(w.down.as_ref().map(|d| d.0))).unwrap();
        let first = conn.call(|w| w.ensure()).unwrap_err();
        // (Held for longer than the test takes.)
        conn.call(|w| {
            w.down.as_mut().unwrap().0 += Duration::from_secs(600);
            Ok(())
        })
        .unwrap();
        let held = until(&conn);
        let again = conn.call(|w| w.ensure()).unwrap_err();
        assert_eq!(
            (again.kind(), again.to_string()),
            (first.kind(), first.to_string())
        );
        assert_eq!(until(&conn), held, "not tried");
        // Its time over: tried, and a new time begins.
        conn.call(|w| {
            w.down.as_mut().unwrap().0 = Instant::now();
            Ok(())
        })
        .unwrap();
        let _ = conn.call(|w| w.ensure()).unwrap_err();
        let tried = until(&conn);
        assert_ne!(tried, held);
        // While the store closes, every call is tried.
        *closing.lock_ok() = Some(Limits {
            from: Instant::now(),
            until: Instant::now() + Duration::from_secs(60),
            call: Duration::from_secs(60),
        });
        let _ = conn.call(|w| w.ensure()).unwrap_err();
        assert_ne!(until(&conn), tried);
    }

    /// Readers are made as reads need them at once, up to the most there may be, the one with
    /// the lowest number used first; past that a read waits, and one that waits for the first
    /// alone gets that one.
    #[test]
    fn readers_are_made_as_they_are_needed() {
        let s = Fake::start(true);
        let cfg = s.config();
        let closing = Closing::default();
        let reach = Reach::new(cfg.clone(), None);
        let first = Conn::spawn(cfg, false, 0, &closing, &reach).unwrap();
        let readers = Arc::new(Readers::new(first, 3, Some(SHORT)));
        let made = || readers.free.lock_ok().made;
        for _ in 0..5 {
            let c = readers.take(false);
            assert_eq!((c.n, made()), (0, 1), "one read after the other");
            readers.give_back(c);
        }
        let out: Vec<Conn> = (0..3).map(|_| readers.take(false)).collect();
        assert_eq!(out.iter().map(|c| c.n).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(
            out.iter().map(|c| c.idle).collect::<Vec<_>>(),
            [None, Some(SHORT), Some(SHORT)]
        );
        let waits = |first: bool| {
            let readers = readers.clone();
            std::thread::spawn(move || {
                let c = readers.take(first);
                let n = c.n;
                readers.give_back(c);
                n
            })
        };
        let (any, only) = (waits(false), waits(true));
        std::thread::sleep(SHORT);
        assert!(!any.is_finished() && !only.is_finished());
        assert_eq!(made(), 3);
        let mut out = out.into_iter();
        let first = out.next().unwrap();
        out.for_each(|c| readers.give_back(c));
        assert_ne!(any.join().unwrap(), 0);
        assert!(!only.is_finished());
        readers.give_back(first);
        assert_eq!(only.join().unwrap(), 0);
        assert_eq!(readers.free.lock_ok().conns.len(), 3);
    }

    #[test]
    fn the_pools_size() {
        let cfg = PgConfig::new("postgres://db/x", "idn").unwrap();
        let of = |v: Option<&str>| pool_size(&cfg, v.map(Into::into));
        assert_eq!(of(None), POOL);
        assert_eq!(of(Some(" 12 ")), 12);
        assert_eq!(of(Some("1")), 2);
        assert_eq!(of(Some("0")), 0);
        assert_eq!(of(Some("many")), POOL);
        // What the program says goes first, its parts' stores too.
        let own = cfg.clone().pool(0).sibling("voice").unwrap();
        assert_eq!(pool_size(&own, Some("5".into())), 0);
    }

    #[test]
    fn the_statements_used_last_are_kept() {
        let mut s: Stmts<usize> = Stmts::new();
        for i in 0..STMTS_MOST {
            s.keep(&i.to_string(), i);
        }
        assert_eq!(s.get("0"), Some(0));
        s.keep("one more", 7);
        assert_eq!(s.by_text.len(), STMTS_MOST);
        assert_eq!((s.get("0"), s.get("1")), (Some(0), None));
        assert_eq!(s.get("one more"), Some(7));
    }

    #[test]
    fn a_switch_in_seconds() {
        let five = Duration::from_secs(5);
        let of =
            |v: Option<&str>| seconds("IDN_STORE_ANSWER_TIMEOUT", v.map(Into::into), five, None);
        assert_eq!(of(None), Some(five));
        assert_eq!(of(Some(" 12 ")), Some(Duration::from_secs(12)));
        assert_eq!(of(Some("0")), None);
        assert_eq!(of(Some("soon")), Some(five));
    }

    const SHORT: Duration = Duration::from_millis(200);

    /// Two connections of a store, a call on each waiting until `held` is dropped.
    struct Waiting {
        reach: Arc<Reach>,
        conns: [Conn; 2],
        calls: [std::thread::JoinHandle<io::Result<u8>>; 2],
        held: Vec<mpsc::Sender<()>>,
    }

    /// [`Waiting`] on `s`, which has `wait` for its answer.
    fn two_waiting(s: &Fake, wait: Duration) -> Waiting {
        let cfg = s.config();
        let closing = Closing::default();
        let reach = Reach::waiting(cfg.clone(), Some(SHORT), wait);
        reach.at(vec![s.place()]);
        let conns =
            [true, false].map(|w| Conn::spawn(cfg.clone(), w, 0, &closing, &reach).unwrap());
        let mut held = Vec::new();
        let calls = conns.clone().map(|c| {
            let (tx, rx) = mpsc::channel::<()>();
            held.push(tx);
            std::thread::spawn(move || {
                c.call(move |w| {
                    w.in_tx = true;
                    let _ = rx.recv();
                    Ok(7)
                })
            })
        });
        Waiting {
            reach,
            conns,
            calls,
            held,
        }
    }

    /// A server that is gone without a word: every call waiting fails with the same error in
    /// a moment, the ones after it at once, and when it answers again the connections work
    /// though their old threads are held still. The transactions that were open can't be
    /// committed any more.
    #[test]
    fn a_server_gone_without_a_word_fails_every_call() {
        let s = Fake::start(false);
        let Waiting {
            reach,
            conns,
            calls,
            held,
        } = two_waiting(&s, SHORT);
        let said: Vec<String> = calls
            .into_iter()
            .map(|t| {
                let e = t.join().unwrap().unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
                e.to_string()
            })
            .collect();
        assert_eq!(said[0], said[1]);
        for c in &conns {
            let e = c.call(|_| Ok(())).unwrap_err();
            assert_eq!(e.to_string(), said[0], "the next one");
        }
        s.answers.store(true, Ordering::SeqCst);
        until("back", || reach.away_since_ms().is_none());
        for c in &conns {
            let e = c.call(|w| w.end(true)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
            assert_eq!(c.call(|_| Ok(1)).unwrap(), 1);
        }
        drop(held);
    }

    /// A slow statement on a server that answers is waited for.
    #[test]
    fn a_slow_statement_is_not_cut_off() {
        let s = Fake::start(true);
        let Waiting {
            reach, calls, held, ..
        } = two_waiting(&s, Duration::from_secs(10));
        std::thread::sleep(SHORT * 6);
        assert!(calls.iter().all(|t| !t.is_finished()));
        assert_eq!(reach.away_since_ms(), None);
        drop(held);
        for t in calls {
            assert_eq!(t.join().unwrap().unwrap(), 7);
        }
    }

    /// A call that waits on a runtime's worker leaves the runtime's other tasks running.
    #[test]
    fn a_waiting_call_doesnt_hold_the_runtime() {
        let s = Fake::start(true);
        let cfg = s.config();
        let reach = Reach::new(cfg.clone(), None);
        let conn = Conn::spawn(cfg, false, 0, &Closing::default(), &reach).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        let (began, waits) = mpsc::channel::<()>();
        let call = rt.spawn(async move {
            conn.call(move |_| {
                let _ = began.send(());
                Ok(rx.recv_timeout(Duration::from_secs(20)).is_ok())
            })
        });
        waits.recv().unwrap();
        // The one worker waits for the call, which waits for this task.
        rt.spawn(async move {
            let _ = tx.send(());
        });
        assert!(rt.block_on(call).unwrap().unwrap(), "the other task ran");
    }

    #[test]
    fn the_migration_is_the_one_shipped() {
        assert!(INIT_SQL.contains("CREATE TABLE IF NOT EXISTS kv"));
        assert!(INIT_SQL.contains("'schema_version', '1'"));
    }
}
