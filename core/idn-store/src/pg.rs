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
use postgres::Client;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError, Weak};
use std::time::{Duration, Instant};

mod config;
mod conn;
mod notes;
mod pool;
mod readers;
mod session;
mod tx;
mod worker;
mod writer;

use config::{STATEMENT_TIMEOUT, answer_timeout, pool_size, reader_idle, statement_timeout};
use readers::Readers;
pub(crate) use session::Session;
use worker::{Stmts, connection};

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

/// TCP keepalives on the store's connections when the URL doesn't set them: a connection
/// whose other end is gone (a NAT that dropped it) is noticed in about ten seconds, not the
/// system's two hours. Idle time before the first probe, the time between probes, and
/// the probes unanswered before the connection is given up. (A server busy with a slow
/// statement answers them: its system does.)
const KEEPALIVE_IDLE: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const KEEPALIVE_RETRIES: u32 = 3;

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

/// Every store's number, for [`READING`].
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use postgres::NoTls;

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

    pub(super) const SHORT: Duration = Duration::from_millis(200);

    #[test]
    fn the_migration_is_the_one_shipped() {
        assert!(INIT_SQL.contains("CREATE TABLE IF NOT EXISTS kv"));
        assert!(INIT_SQL.contains("'schema_version', '1'"));
    }
}
