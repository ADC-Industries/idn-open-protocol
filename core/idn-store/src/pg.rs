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
//! - [`READERS`] reader connections, each read a REPEATABLE READ, READ ONLY transaction:
//!   one consistent view, as a redb read transaction is.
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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak};
use std::time::{Duration, Instant};

/// Reader connections a store keeps. Most reads are short (a few rows by key), but a long
/// one (a snapshot's copy, a scan) holds its reader until it ends: four leave the rest of
/// a server's reads room meanwhile.
pub const READERS: usize = 4;

/// Connections a store may keep open, what the application budgets for each store
/// (`max_connections`, a pooler's pool): the writer, the readers, and one more for reads
/// made inside a write (opened the first time one is).
pub const CONNECTIONS: usize = READERS + 2;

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
    /// The name the store's own log lines start with ([`PgConfig::log_name`]).
    log_name: Option<String>,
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
            log_name: None,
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

    /// One of the store's own lines in the log, after its [`log_name`](Self::log_name).
    pub(crate) fn log(&self, msg: &str) {
        idn_common::log::log_as(self.log_name.as_deref(), msg);
    }

    /// The same database, in the schema `SCHEMA__PART` beside this one: another part of
    /// the program (Voice, the MQTT broker) with its own lock and connections, so parts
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
        c.log_name = self.log_name.clone();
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
        c.log_name = self.log_name.clone();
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
    n: usize,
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
        let backend = Arc::new(AtomicI32::new(0));
        let w = Worker::new(&cfg, writer, closing, reach, backend.clone());
        let jobs = w.start(n)?;
        Ok(Conn {
            cfg,
            writer,
            n,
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
    /// The store's: while it closes, a call goes to the database however the last one
    /// ended (nothing comes after it).
    closing: Closing,
    /// The last connection couldn't be opened: until when calls fail at once, and why.
    /// ([`Reach::changes`] then: a server that went or came back since is tried at once.)
    down: Option<(Instant, io::ErrorKind, String, u64)>,
    /// How long they do, growing while the database stays away.
    down_waits: Backoff,
    client: Option<Client>,
    /// Whether the server is there (held weakly: a thread the server holds doesn't keep it
    /// asked).
    reach: Weak<Reach>,
    /// [`Reach::changes`] when the client connected: one from before the server went is not
    /// used again.
    changes: u64,
    /// The writer's last session on the server (its process id), once it has had one (0:
    /// none): connecting again, that session may still hold the schema's lock.
    backend: Arc<AtomicI32>,
    /// Statements prepared on this connection, by their text.
    stmts: HashMap<String, Statement>,
    in_tx: bool,
    /// A statement in this transaction failed: Postgres has aborted it, and its COMMIT
    /// would quietly roll back. Commit then reports the failure.
    failed: bool,
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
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
            closing: closing.clone(),
            down: None,
            down_waits: Backoff::new(DOWN_FIRST, DOWN_MOST).jitter(0.25),
            client: None,
            reach: Arc::downgrade(reach),
            changes: reach.changes(),
            backend,
            stmts: HashMap::new(),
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
                for job in rx {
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

    /// [`Reach::changes`] now.
    fn changes_now(&self) -> u64 {
        self.reach.upgrade().map_or(self.changes, |r| r.changes())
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
        if self.client.is_some() && self.changes != self.changes_now() {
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
        let changes = self.changes_now();
        if let Some((until, kind, why, then)) = &self.down
            && Instant::now() < *until
            && *then == changes
            && self.closing.lock_ok().is_none()
        {
            return Err(io::Error::new(*kind, why.clone()));
        }
        self.changes = changes;
        let r = self.open();
        match &r {
            Ok(()) => {
                self.down = None;
                self.down_waits.reset();
            }
            Err(e) => {
                let until = Instant::now() + self.down_waits.next();
                self.down = Some((until, e.kind(), e.to_string(), changes));
                self.doubt();
            }
        }
        r
    }

    fn open(&mut self) -> io::Result<()> {
        let tls = pgtls::settings_with(&self.cfg.url, self.cfg.ca.as_deref())?;
        let mut c: postgres::Config = tls.url.parse().map_err(pg_err)?;
        if c.get_connect_timeout().is_none() {
            c.connect_timeout(CONNECT_TIMEOUT);
        }
        if c.get_application_name().is_none() {
            c.application_name(&self.cfg.program);
        }
        tune_tcp(&mut c);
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
            self.writer_setup(&mut client)?;
            self.writer_session(&mut client, own_timeout)?;
        }
        client
            .batch_execute(&format!("SET search_path TO {schema}"))
            .map_err(pg_err)?;
        self.client = Some(client);
        Ok(())
    }

    /// The writer's session settings once it holds the lock: the server's own keepalives
    /// on this session (so that a session whose client is gone ends, and its lock with
    /// it, in about ten seconds rather than the server's system default), the statement
    /// timeout, and the session's process id kept for connecting again.
    fn writer_session(&mut self, c: &mut Client, own_timeout: bool) -> io::Result<()> {
        // Settable per session; a server (or pooler) that refuses them keeps its own.
        let _ = c.batch_execute(&format!(
            "SET tcp_keepalives_idle = {}; SET tcp_keepalives_interval = {}; \
             SET tcp_keepalives_count = {}",
            KEEPALIVE_IDLE.as_secs(),
            KEEPALIVE_INTERVAL.as_secs(),
            KEEPALIVE_RETRIES
        ));
        if !own_timeout && let Some(t) = statement_timeout(self.cfg.log_name.as_deref()) {
            c.batch_execute(&format!("SET statement_timeout = {}", t.as_millis()))
                .map_err(pg_err)?;
        }
        let pid = c
            .query_one("SELECT pg_backend_pid()", &[])
            .and_then(|r| r.try_get(0));
        self.backend.store(pid.unwrap_or(0), Ordering::SeqCst);
        Ok(())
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
        // The migration in its schema, all or nothing.
        let sql = format!(
            "BEGIN;\nCREATE SCHEMA IF NOT EXISTS {schema};\nSET LOCAL search_path TO {schema};\n{INIT_SQL}\nCOMMIT;"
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
                Err(idn_common::err::other(
                    "database: a statement in the transaction failed; nothing of it was kept",
                ))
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
        f: impl FnOnce(&mut Client, &mut HashMap<String, Statement>) -> Result<R, postgres::Error>,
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
fn prep(
    c: &mut Client,
    stmts: &mut HashMap<String, Statement>,
    sql: &str,
) -> Result<Statement, postgres::Error> {
    if let Some(s) = stmts.get(sql) {
        return Ok(s.clone());
    }
    let s = c.prepare(sql)?;
    stmts.insert(sql.to_owned(), s.clone());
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
}

type RawRow = (Vec<u8>, Vec<u8>);

impl Session {
    pub(super) fn get(&self, tbl: &'static str, k: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, "SELECT v FROM kv WHERE tbl = $1 AND k = $2")?;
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
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let order = if rev { "DESC" } else { "ASC" };
                let sql = format!(
                    "SELECT k, v FROM kv WHERE tbl = $1{cond} ORDER BY k {order} LIMIT ${}",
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
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let s = prep(
                    c,
                    st,
                    &format!("SELECT count(*) FROM kv WHERE tbl = $1{cond}"),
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
        self.conn.call(move |w| {
            w.run(|c, st| {
                // The distinct names by skipping through the index: one probe per table,
                // not a scan of every row.
                let s = prep(
                    c,
                    st,
                    "WITH RECURSIVE t AS ( \
                       (SELECT tbl FROM kv ORDER BY tbl LIMIT 1) \
                       UNION ALL \
                       SELECT (SELECT kv.tbl FROM kv WHERE kv.tbl > t.tbl ORDER BY kv.tbl LIMIT 1) \
                       FROM t WHERE t.tbl IS NOT NULL) \
                     SELECT tbl FROM t WHERE tbl IS NOT NULL",
                )?;
                c.query(&s, &[])?.iter().map(|r| r.try_get(0)).collect()
            })
        })
    }

    pub(super) fn insert(&self, tbl: &'static str, k: Vec<u8>, v: Vec<u8>) -> io::Result<()> {
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(
                    c,
                    st,
                    "INSERT INTO kv (tbl, k, v) VALUES ($1, $2, $3) \
                     ON CONFLICT (tbl, k) DO UPDATE SET v = EXCLUDED.v",
                )?;
                c.execute(&s, &[&tbl, &k, &v])?;
                Ok(())
            })
        })
    }

    pub(super) fn remove(&self, tbl: &'static str, k: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(
                    c,
                    st,
                    "DELETE FROM kv WHERE tbl = $1 AND k = $2 RETURNING v",
                )?;
                c.query_opt(&s, &[&tbl, &k])?
                    .map(|r| r.try_get::<_, Vec<u8>>(0))
                    .transpose()
            })
        })
    }

    pub(super) fn pop(&self, tbl: &'static str, last: bool) -> io::Result<Option<RawRow>> {
        self.conn.call(move |w| {
            w.run(|c, st| {
                let order = if last { "DESC" } else { "ASC" };
                let s = prep(
                    c,
                    st,
                    &format!(
                        "DELETE FROM kv WHERE tbl = $1 AND k = \
                         (SELECT k FROM kv WHERE tbl = $1 ORDER BY k {order} LIMIT 1) \
                         RETURNING k, v"
                    ),
                )?;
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
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let s = prep(c, st, &format!("DELETE FROM kv WHERE tbl = $1{cond}"))?;
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                c.execute(&s, &p)
            })
        })
    }

    pub(super) fn remove_keys(&self, tbl: &'static str, keys: Vec<Vec<u8>>) -> io::Result<u64> {
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, "DELETE FROM kv WHERE tbl = $1 AND k = ANY($2)")?;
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

    /// The stores this thread is writing in now, by store: a read inside a write takes
    /// the store's own reader for it, never one of the pool, which threads waiting for
    /// the writer might be holding.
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
    readers: Mutex<Vec<Conn>>,
    reader_free: Condvar,
    /// The reader for reads inside a write: only the thread holding the writer uses it,
    /// so it is never waited for. Connects at its first read.
    in_write: Conn,
    /// The state folder's files as last sent or written (files.rs).
    pub(super) files_seen: Mutex<HashMap<String, FileSeen>>,
    /// The files the last sync couldn't read, with why (files.rs).
    pub(super) files_unread: Mutex<BTreeMap<String, String>>,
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
        let mut readers = Vec::with_capacity(READERS);
        for n in 0..READERS {
            let r = Conn::spawn(cfg.clone(), false, n, &closing, &reach)?;
            r.call(|w| w.ensure())?;
            readers.push(r);
        }
        let in_write = Conn::spawn(cfg.clone(), false, READERS, &closing, &reach)?;
        let files_keys = Box::new((
            cfg.files_key.as_ref().map(crate::files::Sealer::new),
            cfg.files_key_old.as_ref().map(crate::files::Sealer::new),
        ));
        Ok(Pg {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            cfg,
            writer: Mutex::new(writer),
            beside: false,
            readers: Mutex::new(readers),
            reader_free: Condvar::new(),
            in_write,
            files_seen: Mutex::new(HashMap::new()),
            files_unread: Mutex::new(BTreeMap::new()),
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
        let notes = Conn::spawn(cfg.clone(), false, 0, &closing, &reach)?;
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
        let reader = Conn::spawn(cfg.clone(), false, 1, &closing, &reach)?;
        reader.call(|w| w.ensure())?;
        let in_write = Conn::spawn(cfg.clone(), false, READERS, &closing, &reach)?;
        let files_keys = Box::new((
            cfg.files_key.as_ref().map(crate::files::Sealer::new),
            cfg.files_key_old.as_ref().map(crate::files::Sealer::new),
        ));
        Ok(Pg {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            cfg,
            writer: Mutex::new(notes),
            beside: true,
            readers: Mutex::new(vec![reader]),
            reader_free: Condvar::new(),
            in_write,
            files_seen: Mutex::new(HashMap::new()),
            files_unread: Mutex::new(BTreeMap::new()),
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

    /// The key the files are sealed under and the one before it (files.rs).
    pub(super) fn files_keys(
        &self,
    ) -> (Option<&crate::files::Sealer>, Option<&crate::files::Sealer>) {
        (self.files_keys.0.as_ref(), self.files_keys.1.as_ref())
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
            return f(&Session { conn });
        }
        // Back to the pool however the read ends.
        struct Lease<'a>(&'a Pg, Option<Conn>);
        impl Drop for Lease<'_> {
            fn drop(&mut self) {
                if let Some(c) = self.1.take() {
                    self.0.readers.lock_ok().push(c);
                    self.0.reader_free.notify_one();
                }
            }
        }
        let writing = WRITING.with(|w| w.borrow().contains(&self.id));
        let (conn, _lease) = if writing {
            // Its own view of what is committed, as a redb read inside a write sees.
            (self.in_write.clone(), None)
        } else {
            let conn = {
                let mut free = self.readers.lock_ok();
                loop {
                    if let Some(c) = free.pop() {
                        break c;
                    }
                    free = off_runtime(|| self.reader_free.wait_ok(free));
                }
            };
            (conn.clone(), Some(Lease(self, Some(conn))))
        };
        conn.call(|w| w.begin(false))?;
        let mut guard = TxGuard {
            conn: conn.clone(),
            done: false,
        };
        READING.with(|r| r.borrow_mut().push((self.id, conn.clone())));
        let mark = ReadingMark(self.id);
        let out = f(&Session { conn: conn.clone() });
        drop(mark);
        // A read keeps nothing: it ends the same way whatever `f` returned, and a
        // rollback that fails doesn't take the place of what `f` read.
        guard.done = true;
        if let Err(e) = conn.call(|w| w.end(false)) {
            self.cfg.log(&format!("store: ending a read: {e}"));
        }
        out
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
        let out = f(&Session { conn: conn.clone() })?;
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
