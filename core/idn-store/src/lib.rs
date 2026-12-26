//! IDN's store (spec/extensions/idn-store.md): named tables of keys and values, in
//! transactions, over a redb file (the default) or over an application's Postgres (the
//! `postgres` feature), so an application that keeps everything in its own database backs
//! up, restores and separates tenants for IDN's state too. The Site Manager,
//! Voice, the MQTT broker and the Node's outbox all keep their state through
//! it: one code path for every backend.
//!
//! The API follows how the programs used redb, so moving a call site is mechanical:
//!
//! ```ignore
//! const TOKENS: Table<str, [u8]> = Table::new("tokens");
//! let rec = store.read(|r| r.get(TOKENS, id))?;
//! store.write(|w| w.insert(TOKENS, id, rec.as_slice()))?;
//! let page = store.read(|r| r.range(QUEUE, from.as_slice()..=to.as_slice(), 100))?;
//! ```
//!
//! - [`Store::read`]: a consistent view (redb's read transaction; Postgres's REPEATABLE
//!   READ, read only). Readers run side by side.
//! - [`Store::write`]: one at a time; committed when the closure returns `Ok`, rolled back
//!   on `Err` or a panic. A write inside another write on the same thread is an error, not
//!   the wait for ever it was with redb. A [`Store::read`] inside a write is a read of its
//!   own: it sees what is committed, not the write's changes (the write's own reads,
//!   [`Write`]'s, see those). On Postgres it runs on a connection kept for it, never
//!   waiting for a reader that threads waiting for the writer might hold.
//! - Keys: `u64`, `u32`, `str`, `[u8]`; values: those and `i64`. Keys sort the same in both
//!   stores: integers big-endian, strings as their UTF-8 bytes, so ranges agree. A key made
//!   of parts (a conversation and a sequence, a client and a number) is `[u8]`, the parts
//!   joined with the numbers big-endian, as the programs already kept them in redb.
//! - Ranges ([`KeyRange`]): `..`, `a..b`, `a..=b`, `a..`, `..b`, `..=b` of keys or of
//!   references to them (so `[u8]` and `str` keys take `x.as_slice()..=y.as_slice()`), or a
//!   pair of `Bound`s.
//! - Everything returned is owned (`String`, `Vec<u8>`, numbers): no guard borrows the
//!   transaction, so a table can be changed while its rows are being looked at.

#[cfg(feature = "postgres")]
mod files;
#[cfg(feature = "postgres")]
pub mod pg;
#[cfg(feature = "postgres")]
mod pgtls;
#[cfg(feature = "postgres")]
mod reach;
mod redb;
pub mod snapshot;

use self::redb as rb;
use std::borrow::Borrow;
use std::cell::RefCell;
use std::io;
use std::marker::PhantomData;
use std::ops::{
    Bound, Range, RangeBounds, RangeFrom, RangeFull, RangeInclusive, RangeTo, RangeToInclusive,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use idn_common::code::Code;

#[cfg(feature = "postgres")]
pub use pg::PgConfig;

/// Rows fetched at a time by [`Read::scan`], [`Write::retain`] and the like: a table of
/// any size is walked without holding it in memory.
const PAGE: usize = 512;

/// The most bytes a key may have, as stored: a longer one is refused by
/// [`Write::insert`] on every backend. Postgres keeps a key in an index whose entries end
/// at some 2,700 bytes after its own compression, so whether a longer one went in depended
/// on what it held, and the file store took them all.
pub const KEY_MOST: usize = 2048;

/// `k` as stored, for table `t`; one longer than [`KEY_MOST`] is refused
/// ([`Code::TooLarge`]).
fn key_that_fits<K: KeyCodec + ?Sized>(t: &str, k: &K) -> io::Result<Vec<u8>> {
    let b = K::encode(k);
    if b.len() > KEY_MOST {
        return Err(Code::TooLarge.io(format!(
            "store: a key of {} bytes for the table {t:?}, at most {KEY_MOST}",
            b.len()
        )));
    }
    Ok(b)
}

/// How a key or value is kept. Implemented for the types IDN's programs keep; the
/// encodings are fixed (a database written by one version is read by the next).
pub trait Codec: ToOwned + 'static {
    /// The type redb keeps it as (the programs' existing redb files were made with these,
    /// so they open unchanged).
    #[doc(hidden)]
    type Redb: ::redb::Key + 'static;
    #[doc(hidden)]
    fn to_redb<'a>(v: &'a Self) -> <Self::Redb as ::redb::Value>::SelfType<'a>;
    #[doc(hidden)]
    fn from_redb(v: <Self::Redb as ::redb::Value>::SelfType<'_>) -> Self::Owned;
    /// Its bytes in Postgres. For a key, in the order redb sorts it.
    fn encode(v: &Self) -> Vec<u8>;
    /// Back from [`encode`](Self::encode)'s bytes; damaged bytes are `InvalidData`.
    fn decode(b: &[u8]) -> io::Result<Self::Owned>;
}

/// The types a table may be keyed by: their [`Codec::encode`] sorts as redb sorts them.
pub trait KeyCodec: Codec {}

fn bad_width(what: &str, n: usize) -> io::Error {
    idn_common::err::invalid_data(format!("store: a {what} of {n} bytes"))
}

macro_rules! int_codec {
    ($t:ty, $n:expr) => {
        impl Codec for $t {
            type Redb = $t;
            fn to_redb<'a>(v: &'a $t) -> <Self::Redb as ::redb::Value>::SelfType<'a> {
                *v
            }
            fn from_redb(v: <Self::Redb as ::redb::Value>::SelfType<'_>) -> $t {
                v
            }
            fn encode(v: &$t) -> Vec<u8> {
                v.to_be_bytes().to_vec()
            }
            fn decode(b: &[u8]) -> io::Result<$t> {
                let a: [u8; $n] = b
                    .try_into()
                    .map_err(|_| bad_width(stringify!($t), b.len()))?;
                Ok(<$t>::from_be_bytes(a))
            }
        }
    };
}

int_codec!(u64, 8);
int_codec!(u32, 4);
// Values only: big-endian two's complement doesn't sort negative numbers first.
int_codec!(i64, 8);

impl KeyCodec for u64 {}
impl KeyCodec for u32 {}

impl Codec for str {
    type Redb = &'static str;
    fn to_redb<'a>(v: &'a str) -> <Self::Redb as ::redb::Value>::SelfType<'a> {
        v
    }
    fn from_redb(v: <Self::Redb as ::redb::Value>::SelfType<'_>) -> String {
        v.to_owned()
    }
    fn encode(v: &str) -> Vec<u8> {
        v.as_bytes().to_vec()
    }
    fn decode(b: &[u8]) -> io::Result<String> {
        String::from_utf8(b.to_vec())
            .map_err(|_| idn_common::err::invalid_data("store: a text that isn't UTF-8"))
    }
}

impl KeyCodec for str {}

impl Codec for [u8] {
    type Redb = &'static [u8];
    fn to_redb<'a>(v: &'a [u8]) -> <Self::Redb as ::redb::Value>::SelfType<'a> {
        v
    }
    fn from_redb(v: <Self::Redb as ::redb::Value>::SelfType<'_>) -> Vec<u8> {
        v.to_vec()
    }
    fn encode(v: &[u8]) -> Vec<u8> {
        v.to_vec()
    }
    fn decode(b: &[u8]) -> io::Result<Vec<u8>> {
        Ok(b.to_vec())
    }
}

impl KeyCodec for [u8] {}

/// A named table: its key and value types, as redb's `TableDefinition` had them.
/// `Table<str, [u8]>` is what was `TableDefinition<&str, &[u8]>`.
pub struct Table<K: ?Sized, V: ?Sized> {
    name: &'static str,
    // A function of both, so a table is Send, Sync and Copy whatever its types.
    _types: PhantomData<fn(&K, &V)>,
}

impl<K: ?Sized, V: ?Sized> Table<K, V> {
    pub const fn new(name: &'static str) -> Self {
        Table {
            name,
            _types: PhantomData,
        }
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl<K: ?Sized, V: ?Sized> Clone for Table<K, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: ?Sized, V: ?Sized> Copy for Table<K, V> {}

impl<K: ?Sized, V: ?Sized> std::fmt::Debug for Table<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Table({})", self.name)
    }
}

/// Keys from one to another, as [`Read::range`] and the like take them: what
/// [`RangeBounds`] is, also for keys that are references to an unsized type (`str`,
/// `[u8]`), which `RangeBounds` takes only as a pair of `Bound`s.
pub trait KeyRange<K: ?Sized> {
    /// Where the range starts and ends.
    fn bounds(&self) -> (Bound<&K>, Bound<&K>);
}

impl<K: ?Sized> KeyRange<K> for RangeFull {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (Bound::Unbounded, Bound::Unbounded)
    }
}

impl<K: ?Sized> KeyRange<K> for (Bound<&K>, Bound<&K>) {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (self.0, self.1)
    }
}

impl<K: ?Sized> KeyRange<K> for Range<&K> {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (Bound::Included(self.start), Bound::Excluded(self.end))
    }
}

impl<K: ?Sized> KeyRange<K> for RangeInclusive<&K> {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (Bound::Included(*self.start()), Bound::Included(*self.end()))
    }
}

impl<K: ?Sized> KeyRange<K> for RangeFrom<&K> {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (Bound::Included(self.start), Bound::Unbounded)
    }
}

impl<K: ?Sized> KeyRange<K> for RangeTo<&K> {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (Bound::Unbounded, Bound::Excluded(self.end))
    }
}

impl<K: ?Sized> KeyRange<K> for RangeToInclusive<&K> {
    fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
        (Bound::Unbounded, Bound::Included(self.end))
    }
}

/// Ranges of sized keys by value (`after + 1..`, `2..=9`), as `RangeBounds` has them.
macro_rules! owned_key_range {
    ($($r:ty),*) => {$(
        impl<K> KeyRange<K> for $r {
            fn bounds(&self) -> (Bound<&K>, Bound<&K>) {
                (RangeBounds::<K>::start_bound(self), RangeBounds::<K>::end_bound(self))
            }
        }
    )*};
}

owned_key_range!(
    Range<K>,
    RangeInclusive<K>,
    RangeFrom<K>,
    RangeTo<K>,
    RangeToInclusive<K>,
    (Bound<K>, Bound<K>)
);

/// Where the store is kept. Made directly (`Backend::Redb(path)`,
/// `Backend::Postgres(PgConfig::new(url, schema)?)`), or [`from_env`](Self::from_env) for
/// a program that takes its store from the environment.
#[derive(Debug, Clone)]
pub enum Backend {
    /// A redb file.
    Redb(PathBuf),
    /// An application's Postgres.
    #[cfg(feature = "postgres")]
    Postgres(PgConfig),
}

/// A files key from the switch `name`: 64 hex digits (32 bytes), or unset. What was
/// given is never repeated.
#[cfg(feature = "postgres")]
fn env_key(name: &str) -> io::Result<Option<[u8; 32]>> {
    let Some(v) = idn_common::switches::value(name) else {
        return Ok(None);
    };
    key_from_hex(v.trim())
        .map(Some)
        .ok_or_else(|| idn_common::err::invalid_input(format!("{name}: 64 hex digits (32 bytes)")))
}

/// The 32 bytes that 64 hex digits spell.
#[cfg(feature = "postgres")]
fn key_from_hex(v: &str) -> Option<[u8; 32]> {
    idn_common::hex::unhex(v)?.try_into().ok()
}

/// A Postgres connection string: a `postgres://` or `postgresql://` URL (the scheme as a
/// URL's, either case), or libpq's key=value form (`host=/var/run/postgresql dbname=idn
/// …`), told by its first word being one of libpq's connection keys.
pub fn is_postgres_conn(v: &str) -> bool {
    let scheme = |p: &[u8]| v.len() >= p.len() && v.as_bytes()[..p.len()].eq_ignore_ascii_case(p);
    if scheme(b"postgres://") || scheme(b"postgresql://") {
        return true;
    }
    const KEYS: &[&str] = &[
        "host",
        "hostaddr",
        "port",
        "dbname",
        "user",
        "password",
        "sslmode",
        "sslrootcert",
        "sslcert",
        "sslkey",
        "connect_timeout",
        "application_name",
        "options",
        "target_session_attrs",
        "keepalives",
        "keepalives_idle",
        "channel_binding",
        "load_balance_hosts",
    ];
    v.split_once('=')
        .is_some_and(|(k, _)| KEYS.contains(&k.trim()))
}

impl Backend {
    /// For a program that chooses to take its store from the environment: `IDN_STORE`
    /// unset or `redb` is the redb file `redb`; a `postgres://` (or `postgresql://`) URL, or
    /// libpq's key=value form, is
    /// that database, in the schema `IDN_STORE_SCHEMA` (`idn` when unset), its tables made
    /// at the start when `IDN_STORE_MIGRATE` is on, the state folder's files sealed there
    /// under `IDN_STORE_KEY` when one is set (`IDN_STORE_KEY_OLD`: the key before, see
    /// [`PgConfig::files_key`]). The program then names itself to the
    /// database with [`Backend::program`].
    pub fn from_env(redb: &Path) -> io::Result<Backend> {
        let Some(v) = idn_common::switches::value("IDN_STORE") else {
            return Ok(Backend::Redb(redb.to_path_buf()));
        };
        let v = v.trim();
        if v.eq_ignore_ascii_case("redb") {
            return Ok(Backend::Redb(redb.to_path_buf()));
        }
        if is_postgres_conn(v) {
            return Self::postgres_from_env(v);
        }
        // The value isn't repeated: a mistyped URL may hold a password.
        Err(idn_common::err::invalid_input(
            "IDN_STORE: `redb`, a postgres:// URL or a key=value connection string",
        ))
    }

    /// The redb file it names; `None` for a Postgres.
    pub fn redb_file(&self) -> Option<&Path> {
        match self {
            Backend::Redb(p) => Some(p),
            #[cfg(feature = "postgres")]
            Backend::Postgres(_) => None,
        }
    }

    /// Whether `IDN_STORE` holds a Postgres URL, for a program that has to tell the two
    /// stores apart before it opens one: on Postgres the state folder isn't the state
    /// (backups and restores are the application's), and each tenant needs its own
    /// schema. Unset, `redb` and anything else are not Postgres; what "anything else"
    /// means is [`from_env`](Self::from_env)'s to report, so that the value, which may
    /// hold a password, is never repeated here.
    pub fn env_is_postgres() -> bool {
        idn_common::switches::value("IDN_STORE").is_some_and(|v| is_postgres_conn(v.trim()))
    }

    #[cfg(feature = "postgres")]
    fn postgres_from_env(url: &str) -> io::Result<Backend> {
        let schema =
            idn_common::switches::value("IDN_STORE_SCHEMA").unwrap_or_else(|| "idn".to_owned());
        let cfg =
            PgConfig::new(url, &schema)?.migrate(idn_common::switches::on("IDN_STORE_MIGRATE"));
        let cfg = match (env_key("IDN_STORE_KEY")?, env_key("IDN_STORE_KEY_OLD")?) {
            (Some(key), old) => cfg.files_key(key, old),
            (None, Some(old)) => cfg.files_key_old(old),
            (None, None) => cfg,
        };
        Ok(Backend::Postgres(cfg))
    }

    #[cfg(not(feature = "postgres"))]
    fn postgres_from_env(_url: &str) -> io::Result<Backend> {
        Err(idn_common::err::invalid_input(
            "IDN_STORE: this build has no Postgres store (built without the `postgres` feature)",
        ))
    }

    /// The store of another part of the same program beside this one: on redb the file
    /// `redb` (each part its own file, as before), on Postgres the same database in the
    /// schema `SCHEMA__PART` (each part its own schema, its own lock and writer, so
    /// parts that use the same table names never meet). For a Site Manager's Voice
    /// (`voice`) and MQTT broker (`mqtt`) beside its own store.
    pub fn sibling(&self, redb: &Path, part: &str) -> io::Result<Backend> {
        match self {
            Backend::Redb(_) => {
                let _ = part;
                Ok(Backend::Redb(redb.to_path_buf()))
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => Ok(Backend::Postgres(cfg.sibling(part)?)),
        }
    }

    /// The same database in the schema `schema` (one of several tenants in one process,
    /// each its own); nothing on redb (each tenant has its own file).
    pub fn with_schema(self, schema: &str) -> io::Result<Backend> {
        match self {
            Backend::Redb(p) => {
                let _ = schema;
                Ok(Backend::Redb(p))
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => Ok(Backend::Postgres(cfg.with_schema(schema)?)),
        }
    }

    /// Names the program to the database (Postgres's `application_name`, unless the URL
    /// sets one; and in the message a second program on the schema gets). Nothing on redb.
    pub fn program(self, name: &str) -> Backend {
        match self {
            Backend::Redb(p) => {
                let _ = name;
                Backend::Redb(p)
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => Backend::Postgres(cfg.program(name)),
        }
    }

    /// The name the store's own log lines start with, as the lines of what opened it do
    /// (Postgres's [`PgConfig::log_name`]; its [`sibling`](Self::sibling)s and
    /// [`with_schema`](Self::with_schema) keep it). Nothing on redb, whose store writes
    /// no lines of its own.
    pub fn log_name(self, name: Option<&str>) -> Backend {
        match self {
            Backend::Redb(p) => {
                let _ = name;
                Backend::Redb(p)
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => Backend::Postgres(cfg.log_name(name)),
        }
    }
}

enum Kept {
    Redb(rb::File),
    #[cfg(feature = "postgres")]
    Pg(Box<pg::Pg>),
}

/// What every clone of a store shares: the database, then the mark a [`Probe`] watches.
/// (Fields drop in order: the mark goes only once the database has closed.)
struct Open {
    kept: Kept,
    failing: Arc<Failing>,
    mark: Arc<()>,
}

/// Since when the store's own reads and its own writes fail (ms since 1970; 0: they
/// don't). Apart, as on a full disk every read works and no write does. A caller's own
/// error inside a transaction says nothing of the store.
#[derive(Default)]
struct Failing {
    reads: std::sync::atomic::AtomicI64,
    writes: std::sync::atomic::AtomicI64,
}

impl Failing {
    /// `r`, a read's or a write's outcome (`of`: its own time), noted.
    fn noted<T>(of: &std::sync::atomic::AtomicI64, r: io::Result<T>) -> io::Result<T> {
        use std::sync::atomic::Ordering::Relaxed;
        match &r {
            Ok(_) => of.store(0, Relaxed),
            Err(e) if e.to_string().starts_with(rb::OWN_ERROR) => {
                let now = i64::try_from(idn_common::epoch::millis()).unwrap_or(i64::MAX);
                let _ = of.compare_exchange(0, now.max(1), Relaxed, Relaxed);
            }
            Err(_) => {}
        }
        r
    }

    fn since_ms(&self) -> Option<i64> {
        use std::sync::atomic::Ordering::Relaxed;
        [&self.reads, &self.writes]
            .into_iter()
            .map(|t| t.load(Relaxed))
            .filter(|t| *t != 0)
            .min()
    }
}

impl Open {
    fn new(kept: Kept) -> Arc<Open> {
        Arc::new(Open {
            kept,
            failing: Arc::default(),
            mark: Arc::new(()),
        })
    }
}

/// What a store's copy of the state folder lacks ([`Store::files_behind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilesBehind {
    /// Since when (ms since 1970).
    pub since_ms: i64,
    /// How many files are known to differ, at least; 0 when the last sync couldn't compare
    /// them.
    pub files: u64,
}

/// The store. Cheap to clone; every clone is the same store.
#[derive(Clone)]
pub struct Store(Arc<Open>);

/// Tells when a store has closed ([`Store::probe`]): every clone of it dropped and its
/// database closed to the end, wherever the last clone went. A redb file is then free to
/// be opened again at once (its lock let go); a Postgres store's connections have been
/// told to end, and end on their own threads just after. Holds nothing open itself.
#[derive(Clone)]
pub struct Probe(std::sync::Weak<()>, Arc<Failing>);

impl Probe {
    /// [`Store::failing_since_ms`] of the store it was made from, but for what only the
    /// store itself knows ([`Store::unreachable_since_ms`]). `None` once it is closed.
    pub fn failing_since_ms(&self) -> Option<i64> {
        if self.is_closed() {
            return None;
        }
        self.1.since_ms()
    }

    /// Whether the store is closed.
    pub fn is_closed(&self) -> bool {
        self.0.strong_count() == 0
    }
}

impl std::fmt::Debug for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Probe(closed: {})", self.is_closed())
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Store({})", self.describe())
    }
}

thread_local! {
    /// The stores this thread is writing in now (by address): a second write would wait
    /// for the first, its own, for ever.
    static WRITING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Takes the store off [`WRITING`] when the write ends, a panic included.
struct WritingMark(usize);

impl Drop for WritingMark {
    fn drop(&mut self) {
        WRITING.with(|w| {
            let mut w = w.borrow_mut();
            if let Some(i) = w.iter().rposition(|x| *x == self.0) {
                w.remove(i);
            }
        });
    }
}

impl Store {
    /// Opens (making it if missing) where `b` says.
    pub fn open(b: &Backend) -> io::Result<Store> {
        match b {
            Backend::Redb(path) => Store::open_redb(path),
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => Store::open_postgres(cfg),
        }
    }

    /// A redb file, made if missing; tables are made as they are first written (or by
    /// [`Write::create_table`]).
    pub fn open_redb(path: &Path) -> io::Result<Store> {
        Ok(Store(Open::new(Kept::Redb(rb::File::open(path)?))))
    }

    /// Whether `e`, from [`open_redb`](Self::open_redb) or the first
    /// [`create_table`](Write::create_table), says that the file itself is damaged: opening
    /// it again won't help. Never for one that is in use, can't be reached now, or is on a
    /// full or failing disk.
    pub fn is_damaged(e: &io::Error) -> bool {
        rb::is_damaged(e)
    }

    /// An application's Postgres: connects now (its writer, and one reader unless another
    /// store of this process that connects alike has made one already,
    /// [`PgConfig::pool`]), so a wrong URL, a missing schema or a second program on the same
    /// schema is an error at the start.
    #[cfg(feature = "postgres")]
    pub fn open_postgres(cfg: &PgConfig) -> io::Result<Store> {
        Ok(Store(Open::new(Kept::Pg(Box::new(pg::Pg::open(cfg)?)))))
    }

    /// The store `b` opened beside the program that owns it, running or not: for that
    /// program's own command line. Postgres only: one reader and one connection for the
    /// notes ([`notes`](Self::notes)), neither taking the schema's lock (§ST.5), so the
    /// program's start and its writes go on as if it weren't there. Reads and the notes;
    /// every write, the files and the restore mark are refused. The schema must have the
    /// store's tables already (`NotFound` when it has none yet: the program never started
    /// on it). A redb store is `Unsupported` (its program holds the file while it runs:
    /// [`Store::open_redb`] once it is stopped).
    pub fn open_beside(b: &Backend) -> io::Result<Store> {
        match b {
            Backend::Redb(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "store: only a Postgres store is opened beside its program",
            )),
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => Ok(Store(Open::new(Kept::Pg(Box::new(
                pg::Pg::open_beside(cfg)?,
            ))))),
        }
    }

    /// What tells when this store has closed: every clone dropped and the database
    /// closed ([`Probe`]).
    pub fn probe(&self) -> Probe {
        Probe(Arc::downgrade(&self.0.mark), self.0.failing.clone())
    }

    /// Where it is, for a log line (never a password).
    pub fn describe(&self) -> String {
        match &self.0.kept {
            Kept::Redb(_) => "redb".to_owned(),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.describe(),
        }
    }

    /// One of the store's own lines in the log, after the name it was given
    /// (`PgConfig::log_name`) when it has one.
    pub(crate) fn log(&self, msg: &str) {
        match &self.0.kept {
            Kept::Redb(_) => idn_common::log::log(msg),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.log(msg),
        }
    }

    /// Whether it is an application's Postgres.
    pub fn is_postgres(&self) -> bool {
        !matches!(&self.0.kept, Kept::Redb(_))
    }

    /// Since when the database gives no answer (ms since 1970): every read and write fails at
    /// once meanwhile, and it is asked until it answers again. `None` while it does, as far
    /// as is known, and always on redb. Never waits for the database.
    pub fn unreachable_since_ms(&self) -> Option<i64> {
        match &self.0.kept {
            Kept::Redb(_) => None,
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.away_since_ms(),
        }
    }

    /// Since when the store doesn't work (ms since 1970), whatever the reason: the database
    /// gives no answer ([`unreachable_since_ms`](Self::unreachable_since_ms)), or its own
    /// reads or writes fail (a full disk, a refused login, a database that is read only).
    /// The earliest of them. A read that works says nothing of the writes, nor the other way
    /// round; each is over at its next one that works. `None` while nothing is known to
    /// fail. Never waits for the database.
    pub fn failing_since_ms(&self) -> Option<i64> {
        self.unreachable_since_ms()
            .into_iter()
            .chain(self.0.failing.since_ms())
            .min()
    }

    /// Drops a Postgres store's schema with everything in it (a test's own schema, a
    /// tenant removed for good); the store is no use afterwards. On redb: `Unsupported`
    /// (remove the file).
    pub fn drop_schema(&self) -> io::Result<()> {
        match &self.0.kept {
            Kept::Redb(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a redb store has no schema: remove its file",
            )),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.drop_schema(),
        }
    }

    fn id(&self) -> usize {
        Arc::as_ptr(&self.0) as *const () as usize
    }

    /// An error for what uses the writer's connection on its own (the files, the
    /// restore mark) when asked inside a write on this thread: it would wait for itself.
    fn not_writing(&self) -> io::Result<()> {
        let id = self.id();
        if WRITING.with(|w| w.borrow().contains(&id)) {
            return Err(idn_common::err::other(
                "store: the files or the restore mark asked inside a write transaction",
            ));
        }
        Ok(())
    }

    /// Runs `f` on one consistent view of the store.
    pub fn read<T>(&self, f: impl FnOnce(&Read<'_>) -> io::Result<T>) -> io::Result<T> {
        let out = match &self.0.kept {
            Kept::Redb(file) => file.with(|db| {
                use ::redb::ReadableDatabase as _;
                let r = db.begin_read().map_err(rb::db_err)?;
                f(&Read(Inner::RedbRead(&r)))
            }),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.read(|s| f(&Read(Inner::Pg(s)))),
        };
        Failing::noted(&self.0.failing.reads, out)
    }

    /// Runs `f` in a write transaction: committed if it returns `Ok`, nothing kept if it
    /// returns `Err` or panics. One at a time (others wait); reads go on meanwhile and
    /// don't see it until it is committed.
    ///
    /// A call of `f`'s that the store itself failed can't be passed over: the write is an
    /// error then and nothing of it is kept, whatever `f` returns. (A key refused for its
    /// length, [`KEY_MOST`], is no such failure: nothing was asked of the store.)
    pub fn write<T>(&self, f: impl FnOnce(&Write<'_>) -> io::Result<T>) -> io::Result<T> {
        let id = self.id();
        if WRITING.with(|w| w.borrow().contains(&id)) {
            return Err(idn_common::err::other(
                "store: a write inside another write on the same thread (it would wait for \
                 itself for ever)",
            ));
        }
        WRITING.with(|w| w.borrow_mut().push(id));
        let _mark = WritingMark(id);
        let out = match &self.0.kept {
            Kept::Redb(file) => file.with(|db| {
                let w = db.begin_write().map_err(rb::db_err)?;
                let made = rb::Made::default();
                // A panic in `f` is caught to abort the transaction first: redb skips the
                // abort while unwinding, and the file then needs repairing at the next
                // start.
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    f(&Write(Read(Inner::RedbWrite(&w, &made))))
                }));
                let out = match out {
                    Ok(out) => out,
                    Err(panic) => {
                        let _ = w.abort();
                        std::panic::resume_unwind(panic);
                    }
                };
                match out {
                    Ok(_) if made.failed() => {
                        let _ = w.abort();
                        Err(rb::db_err(NOTHING_KEPT))
                    }
                    Ok(v) => {
                        w.commit().map_err(rb::db_err)?;
                        Ok(v)
                    }
                    Err(e) => {
                        let _ = w.abort();
                        Err(e)
                    }
                }
            }),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.write(|s| f(&Write(Read(Inner::Pg(s))))),
        };
        Failing::noted(&self.0.failing.writes, out)
    }

    /// Puts the files the store keeps into the program's state folder `dir` at the start,
    /// before anything there is opened (a CA's folder, the settings): on Postgres, after a
    /// restore the database's files (it is what is backed up and restored), else the files
    /// the folder lacks written from the database and the folder's changes sent (all of
    /// them the first time). A folder older than the database (an old copy of the volume put
    /// back; told by a number both keep) takes the database's files as after a restore, its
    /// own set aside in `old-files.bad-TIME`. Nothing to do on redb (the files are the folder's). Returns
    /// how many files were written or sent.
    pub fn files_start(&self, dir: &Path) -> io::Result<u64> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = dir;
                Ok(0)
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => files::start(p, dir),
        }
    }

    /// Sends what changed in the state folder's files to the store (Postgres), what was
    /// removed removed: after anything that writes files, and every little while for what
    /// the library writes on its own. Returns how many changed. Nothing to do on redb.
    ///
    /// An error, with nothing sent or removed, when the folder has none of the files the
    /// store keeps, or, with 10 or more kept, when more than a set share is gone at once ([`set_files_hold_back`](Self::set_files_hold_back)): a volume
    /// that isn't mounted leaves an empty folder in its place.
    pub fn files_sync(&self, dir: &Path) -> io::Result<u64> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = dir;
                Ok(0)
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => files::sync(p, dir),
        }
    }

    /// The state folder's files the last [`files_sync`](Self::files_sync) couldn't read (the
    /// wrong owner, a disk error), with why: the store has no copy of them as they are now,
    /// so a new container would start without them. The rest was sent, the log says so once,
    /// and each sync tries them again. Empty on redb.
    pub fn files_unread(&self) -> Vec<(String, String)> {
        match &self.0.kept {
            Kept::Redb(_) => Vec::new(),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => {
                use idn_common::sync::LockOk as _;
                p.files_unread
                    .lock_ok()
                    .iter()
                    .map(|(rel, why)| (rel.clone(), why.clone()))
                    .collect()
            }
        }
    }

    /// Since when the store's copy of the state folder isn't whole, as far as the last
    /// [`files_sync`](Self::files_sync) knows: files it couldn't read or send, or none looked
    /// at because the sync was held back or the database didn't take it. `None` once a sync
    /// has sent everything, and always on redb. Files over the cap
    /// ([`set_files_cap`](Self::set_files_cap)) are in the folder alone by intent: not
    /// counted.
    pub fn files_behind(&self) -> Option<FilesBehind> {
        match &self.0.kept {
            Kept::Redb(_) => None,
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => {
                use idn_common::sync::LockOk as _;
                *p.files_behind.lock_ok()
            }
        }
    }

    /// The largest file the store holds a copy of; 256 MB by default (a row is read
    /// whole). A file over it stays in the state folder alone: it is never sent, never
    /// written over or removed at a restore, and a copy of it from when it was smaller is
    /// taken out of the store. Nothing on redb, where the files are the folder's.
    ///
    /// `0` is not "no cap": every file with anything in it is then left in the folder
    /// (an empty one is still kept in the store). Read once at the start of each pass, so
    /// a change made while one runs takes effect at the next.
    pub fn set_files_cap(&self, bytes: u64) {
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = bytes;
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p
                .files_cap
                .store(bytes, std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// The share, in percent, of the files the store keeps that may be gone from the state
    /// folder at once before a sync is refused ([`files_sync`](Self::files_sync)); 50 by
    /// default, 100 at most; the share counts from 10 files kept. With any share but `0` a
    /// folder with none of them left is refused too, at any number; `0` refuses only a
    /// folder with no files at all. Files left out by [`files_skip`](Self::files_skip) don't count. A folder that
    /// lost its files gets them back at the next [`files_start`](Self::files_start). Nothing
    /// on redb.
    pub fn set_files_hold_back(&self, percent: u32) {
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = percent;
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p
                .files_hold_back
                .store(percent.min(100), std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Folders of the state folder whose files the store keeps no copy of, by their
    /// `/`-separated path under it (`voice/rec`; a slash at either end is ignored, an empty
    /// path is). Their files are never sent, never written from the database or removed at
    /// a restore, and rows the database already holds under them are taken out at the next
    /// sync. Replaces the list given before; set it before
    /// [`files_start`](Self::files_start). Nothing on redb, where the files are the
    /// folder's.
    pub fn files_skip(&self, rel_prefixes: Vec<String>) {
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = rel_prefixes;
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => {
                use idn_common::sync::LockOk as _;
                *p.files_skip.lock_ok() = rel_prefixes
                    .iter()
                    .map(|r| r.trim_matches('/').to_owned())
                    .filter(|r| !r.is_empty())
                    .collect();
            }
        }
    }

    /// Which files under `folder` (a `/`-separated path under the state folder) the store
    /// keeps a copy of, asked at each sync from now on: `keep` is given a file's path under
    /// `folder` and whether the state folder has it now. Until this is called every file
    /// there is kept, and [`files_start`](Self::files_start) writes back every one the
    /// database has. A file not kept stays in the state folder; its row is taken out at the
    /// next sync and doesn't count among the files gone at once
    /// ([`set_files_hold_back`](Self::set_files_hold_back)). One folder: a second call
    /// replaces the first. `keep` runs within a sync: it must not wait, nor call this store.
    /// Nothing on redb.
    pub fn files_keep_if(
        &self,
        folder: &str,
        keep: impl Fn(&str, bool) -> bool + Send + Sync + 'static,
    ) {
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = (folder, keep);
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => {
                use idn_common::sync::LockOk as _;
                *p.files_rule.lock_ok() = Some(files::Rule {
                    folder: folder.trim_matches('/').to_owned(),
                    keep: Arc::new(keep),
                });
            }
        }
    }

    /// The program stops, and closes the store by `until`: from now on each call to the
    /// database (one on its way too) waits `call` at most for its answer, longer by a
    /// second for each megabyte of a file it sends, and none goes on past `until`; then it
    /// is a `TimedOut` error, and that connection isn't asked again. So a database that
    /// doesn't answer holds a stop up once, not at every step. For good: the store is only
    /// to be dropped after. Nothing on redb.
    pub fn closing(&self, until: std::time::Instant, call: std::time::Duration) {
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = (until, call);
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.closing(until, call),
        }
    }

    /// Whether the database gave no answer in time to a write since
    /// [`closing`](Self::closing): no write is taken any more. Never on redb.
    pub fn gave_up(&self) -> bool {
        match &self.0.kept {
            Kept::Redb(_) => false,
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.gave_up(),
        }
    }

    /// The last [`files_sync`](Self::files_sync) of a program that stops, once everything
    /// that writes in the folder has finished: what [`files_sync_every`](Self::files_sync_every)
    /// started ends (a sync it runs now is waited for, none begins after), then what changed
    /// is sent. After `until` no other file is begun and it is a `TimedOut` error; a
    /// statement on its way to a database that doesn't answer may take longer (not once
    /// [`closing`](Self::closing) was called), so a caller with a limit of its own runs
    /// this on a thread and waits no longer than that. Nothing
    /// to do on redb.
    pub fn files_sync_last(&self, dir: &Path, until: std::time::Instant) -> io::Result<u64> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = (dir, until);
                Ok(0)
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => files::sync_last(p, dir, until),
        }
    }

    /// Runs [`files_sync`](Self::files_sync) every `every` on a thread of its own, until
    /// the store is dropped or [`files_sync_last`](Self::files_sync_last) is asked for;
    /// failures are logged and tried again. Nothing on redb.
    pub fn files_sync_every(&self, dir: PathBuf, every: std::time::Duration) {
        #[cfg(feature = "postgres")]
        if let Kept::Pg(p) = &self.0.kept {
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            p.files_over
                .store(false, std::sync::atomic::Ordering::SeqCst);
            p.files_stop
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(stop);
            let weak = Arc::downgrade(&self.0);
            // Taken now: the thread holds the store only weakly.
            let log_name = p.log_name().map(str::to_owned);
            let _ = std::thread::Builder::new()
                .name("idn-store-files".into())
                .spawn(move || {
                    // Nothing is ever sent: the wait ends at the time, or at once when
                    // the store (and the sender with it) is gone, or the last sync is made.
                    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                        stopped.recv_timeout(every)
                    {
                        let Some(s) = weak.upgrade() else {
                            return;
                        };
                        if let Kept::Pg(p) = &s.kept
                            && let Err(e) = files::sync_now_and_then(p, &dir)
                        {
                            idn_common::log::log_as(
                                log_name.as_deref(),
                                &format!("store: files: {e}"),
                            );
                        }
                    }
                });
        }
        #[cfg(not(feature = "postgres"))]
        let _ = (dir, every);
    }

    /// The store's own `meta` value at `key` (Postgres only; `None` on redb).
    pub(crate) fn meta_get(&self, key: &str) -> io::Result<Option<String>> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = key;
                Ok(None)
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.meta_get(key),
        }
    }

    /// Sets the store's own `meta` value at `key` (Postgres only; nothing on redb).
    pub(crate) fn meta_set(&self, key: &str, value: &str) -> io::Result<()> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = (key, value);
                Ok(())
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.meta_set(key, value),
        }
    }

    /// Whether the application marked the store restored (Postgres: the `restored` row in
    /// `meta`, which the application sets after putting a backup back). The mark stays:
    /// the caller does what a restore needs (the Site Manager: a new stream id, unused
    /// tokens voided, the backup's API keys and login tokens switched off), then [`clear_restored`](Self::clear_restored), so a renewal that
    /// fails is done again at the next start. Always `false` on redb (its restores are the
    /// program's own commands, [`snapshot`]).
    pub fn restored(&self) -> io::Result<bool> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => Ok(false),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.restored(),
        }
    }

    /// Marks the store at `b` restored ([`restored`](Self::restored)), for the host
    /// that put a backup of the database back, before the program's next start. Opens the
    /// schema as its program does (its lock taken, so refused with `AddrInUse` while a
    /// program runs on it, in this process or another), sets the mark and closes again.
    /// Nothing is made: a schema without the store's tables is an error. `Unsupported`
    /// on redb (its restores are the program's own commands).
    pub fn mark_restored(b: &Backend) -> io::Result<()> {
        match b {
            Backend::Redb(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "store: only a Postgres store is marked restored (a redb store is restored \
                 from a snapshot)",
            )),
            #[cfg(feature = "postgres")]
            Backend::Postgres(cfg) => pg::Pg::open(&cfg.clone().migrate(false))?.mark_restored(),
        }
    }

    /// Takes the restore mark away ([`restored`](Self::restored)) once what a restore
    /// needs is done. Nothing on redb.
    pub fn clear_restored(&self) -> io::Result<()> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => Ok(()),
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.clear_restored(),
        }
    }

    /// The notes whose keys start with `prefix` (`""`: every one), in the order of their
    /// keys. A note is a small text left for the program by its own command line through
    /// a store opened beside it ([`open_beside`](Self::open_beside)), running or not, and
    /// taken by the program once acted on ([`take_note`](Self::take_note)): Postgres's
    /// `meta` rows `note.<key>` (§ST.3), outside the program's tables. None on redb (its
    /// command line has the folder).
    pub fn notes(&self, prefix: &str) -> io::Result<Vec<(String, String)>> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = prefix;
                Ok(Vec::new())
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.notes(prefix),
        }
    }

    /// Sets the note `key` ([`notes`](Self::notes)) to `value`. `Unsupported` on redb.
    pub fn set_note(&self, key: &str, value: &str) -> io::Result<()> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = (key, value);
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "store: notes are kept in Postgres only",
                ))
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.set_note(key, value),
        }
    }

    /// Takes the note `key` away if it is still `value` (one set again meanwhile stays,
    /// for the next look); whether it was. `false` on redb.
    pub fn take_note(&self, key: &str, value: &str) -> io::Result<bool> {
        self.not_writing()?;
        match &self.0.kept {
            Kept::Redb(_) => {
                let _ = (key, value);
                Ok(false)
            }
            #[cfg(feature = "postgres")]
            Kept::Pg(p) => p.take_note(key, value),
        }
    }
}

/// Why a write isn't kept though its code said it was done.
const NOTHING_KEPT: &str = "a statement in the transaction failed; nothing of it was kept";

enum Inner<'a> {
    RedbRead(&'a ::redb::ReadTransaction),
    /// With what is known of it: the tables it holds, whether a call failed ([`rb::Made`]).
    RedbWrite(&'a ::redb::WriteTransaction, &'a rb::Made),
    #[cfg(feature = "postgres")]
    Pg(&'a pg::Session),
}

/// A transaction's reads ([`Store::read`]; a [`Write`] has them too).
pub struct Read<'a>(Inner<'a>);

/// A write transaction ([`Store::write`]): [`Read`]'s reads, which see its own changes,
/// and the changes.
pub struct Write<'a>(Read<'a>);

impl<'a> std::ops::Deref for Write<'a> {
    type Target = Read<'a>;
    fn deref(&self) -> &Read<'a> {
        &self.0
    }
}

/// A key bound owned, from a borrowed one.
fn owned_bound<K: ?Sized + ToOwned>(b: Bound<&K>) -> Bound<K::Owned> {
    match b {
        Bound::Included(k) => Bound::Included(k.to_owned()),
        Bound::Excluded(k) => Bound::Excluded(k.to_owned()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn borrowed_bound<K: ?Sized + ToOwned>(b: &Bound<K::Owned>) -> Bound<&K> {
    match b {
        Bound::Included(k) => Bound::Included(k.borrow()),
        Bound::Excluded(k) => Bound::Excluded(k.borrow()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

#[cfg(feature = "postgres")]
fn encoded_bound<K: KeyCodec + ?Sized>(b: Bound<&K>) -> Bound<Vec<u8>> {
    match b {
        Bound::Included(k) => Bound::Included(K::encode(k)),
        Bound::Excluded(k) => Bound::Excluded(K::encode(k)),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// A row as stored, decoded: its key and value, owned.
pub type Row<K, V> = (<K as ToOwned>::Owned, <V as ToOwned>::Owned);

impl Read<'_> {
    /// The value at `k`.
    pub fn get<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        k: &K,
    ) -> io::Result<Option<V::Owned>> {
        match &self.0 {
            Inner::RedbRead(r) => rb::get_r(r, t, k),
            Inner::RedbWrite(w, made) => made.noted(rb::get_w(w, made, t, k)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s
                .get(t.name(), K::encode(k))?
                .map(|b| V::decode(&b))
                .transpose(),
        }
    }

    /// Up to `limit` rows from `lo` to `hi`, in key order or (`rev`) from the end.
    fn page<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        lo: Bound<&K>,
        hi: Bound<&K>,
        rev: bool,
        limit: usize,
    ) -> io::Result<Vec<Row<K, V>>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        match &self.0 {
            Inner::RedbRead(r) => rb::page_r(r, t, lo, hi, rev, limit),
            Inner::RedbWrite(w, made) => made.noted(rb::page_w(w, made, t, lo, hi, rev, limit)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s
                .page(t.name(), encoded_bound(lo), encoded_bound(hi), rev, limit)?
                .into_iter()
                .map(|(k, v)| Ok((K::decode(&k)?, V::decode(&v)?)))
                .collect(),
        }
    }

    /// Up to `limit` rows in `range`, in key order (`after + 1..`, `from..=to`, `..`).
    pub fn range<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        range: impl KeyRange<K>,
        limit: usize,
    ) -> io::Result<Vec<Row<K, V>>> {
        let (lo, hi) = range.bounds();
        self.page(t, lo, hi, false, limit)
    }

    /// [`range`](Self::range) from its end: the newest first.
    pub fn range_rev<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        range: impl KeyRange<K>,
        limit: usize,
    ) -> io::Result<Vec<Row<K, V>>> {
        let (lo, hi) = range.bounds();
        self.page(t, lo, hi, true, limit)
    }

    /// Every row in `range` to `f`, in key order (or from the end, `rev`), a page at a
    /// time; `f` returns `false` to stop. For a scan of a table of any size.
    pub fn scan<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        range: impl KeyRange<K>,
        rev: bool,
        mut f: impl FnMut(K::Owned, V::Owned) -> io::Result<bool>,
    ) -> io::Result<()> {
        let (lo, hi) = range.bounds();
        let mut lo = owned_bound(lo);
        let mut hi = owned_bound(hi);
        loop {
            let rows = self.page(t, borrowed_bound(&lo), borrowed_bound(&hi), rev, PAGE)?;
            let full = rows.len() == PAGE;
            let next = rows.last().map(|(k, _)| K::to_owned(k.borrow()));
            for (k, v) in rows {
                if !f(k, v)? {
                    return Ok(());
                }
            }
            match next {
                Some(k) if full => {
                    if rev {
                        hi = Bound::Excluded(k);
                    } else {
                        lo = Bound::Excluded(k);
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    /// The first row (smallest key).
    pub fn first<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<Option<Row<K, V>>> {
        Ok(self
            .page(t, Bound::Unbounded, Bound::Unbounded, false, 1)?
            .pop())
    }

    /// The last row (largest key).
    pub fn last<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<Option<Row<K, V>>> {
        Ok(self
            .page(t, Bound::Unbounded, Bound::Unbounded, true, 1)?
            .pop())
    }

    /// Rows in the table. Postgres counts them (it is a scan there): not for every request.
    pub fn len<K: KeyCodec + ?Sized, V: Codec + ?Sized>(&self, t: Table<K, V>) -> io::Result<u64> {
        match &self.0 {
            Inner::RedbRead(r) => rb::len_r(r, t),
            Inner::RedbWrite(w, made) => made.noted(rb::len_w(w, made, t)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s.count(t.name(), Bound::Unbounded, Bound::Unbounded),
        }
    }

    /// Whether the table has no rows (cheap on both).
    pub fn is_empty<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<bool> {
        Ok(self.first(t)?.is_none())
    }

    /// Rows in `range`.
    pub fn count<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        range: impl KeyRange<K>,
    ) -> io::Result<u64> {
        let (lo, hi) = range.bounds();
        match &self.0 {
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s.count(t.name(), encoded_bound(lo), encoded_bound(hi)),
            _ => {
                let mut n = 0u64;
                self.scan(t, (lo, hi), false, |_, _| {
                    n += 1;
                    Ok(true)
                })?;
                Ok(n)
            }
        }
    }

    /// The tables there are, by name. redb lists every table made, empty or not; Postgres
    /// only those with rows (a table there is its rows).
    pub fn tables(&self) -> io::Result<Vec<String>> {
        match &self.0 {
            Inner::RedbRead(r) => rb::tables_r(r),
            Inner::RedbWrite(w, made) => made.noted(rb::tables_w(w)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s.tables(),
        }
    }
}

impl Write<'_> {
    /// Makes the table if it isn't there (redb: listed by [`Read::tables`] and copied by a
    /// snapshot even while empty). Nothing on Postgres, where a table is its rows. Writing
    /// a row makes it anyway; this is for a program that makes its tables at the start.
    pub fn create_table<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<()> {
        match &self.0.0 {
            Inner::RedbWrite(w, made) => made.noted(rb::create_table(w, t)),
            #[cfg(feature = "postgres")]
            Inner::Pg(_) => Ok(()),
            Inner::RedbRead(_) => Err(read_only()),
        }
    }

    /// Puts `v` at `k` (replacing what was there). A key longer than [`KEY_MOST`] is
    /// refused ([`Code::TooLarge`]) before anything is asked of the store: the write goes
    /// on without it, and keeps the rest when its code passes over the refusal.
    pub fn insert<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        k: &K,
        v: &V,
    ) -> io::Result<()> {
        let _key = key_that_fits(t.name(), k)?;
        match &self.0.0 {
            Inner::RedbWrite(w, made) => made.noted(rb::insert(w, t, k, v)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s.insert(t.name(), _key, V::encode(v)),
            Inner::RedbRead(_) => Err(read_only()),
        }
    }

    /// [`insert`](Self::insert) for a row copied from another store; whether it went in.
    /// A file takes a key of any length (a copy leaves nothing out); Postgres can't, so
    /// such a row is left out there, and the log says which: a program whose old file held
    /// one didn't start at all once it was moved.
    fn insert_copy<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        k: &K,
        v: &V,
    ) -> io::Result<bool> {
        match &self.0.0 {
            Inner::RedbWrite(w, made) => made.noted(rb::insert(w, t, k, v))?,
            #[cfg(feature = "postgres")]
            Inner::Pg(_) => {
                if let Err(e) = key_that_fits(t.name(), k) {
                    idn_common::log::log(&format!("{e}: that row is left out of the copy"));
                    return Ok(false);
                }
                self.insert(t, k, v)?;
            }
            Inner::RedbRead(_) => return Err(read_only()),
        }
        Ok(true)
    }

    /// Removes `k`; what was there.
    pub fn remove<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        k: &K,
    ) -> io::Result<Option<V::Owned>> {
        match &self.0.0 {
            Inner::RedbWrite(w, made) => made.noted(rb::remove(w, t, k)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s
                .remove(t.name(), K::encode(k))?
                .map(|b| V::decode(&b))
                .transpose(),
            Inner::RedbRead(_) => Err(read_only()),
        }
    }

    /// Removes the first row (smallest key) and returns it.
    pub fn pop_first<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<Option<Row<K, V>>> {
        self.pop(t, false)
    }

    /// Removes the last row (largest key) and returns it.
    pub fn pop_last<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<Option<Row<K, V>>> {
        self.pop(t, true)
    }

    fn pop<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        last: bool,
    ) -> io::Result<Option<Row<K, V>>> {
        match &self.0.0 {
            Inner::RedbWrite(w, made) => made.noted(rb::pop(w, t, last)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s
                .pop(t.name(), last)?
                .map(|(k, v)| Ok((K::decode(&k)?, V::decode(&v)?)))
                .transpose(),
            Inner::RedbRead(_) => Err(read_only()),
        }
    }

    /// Removes every row in `range`; how many.
    pub fn remove_range<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        range: impl KeyRange<K>,
    ) -> io::Result<u64> {
        let (lo, hi) = range.bounds();
        match &self.0.0 {
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s.remove_range(t.name(), encoded_bound(lo), encoded_bound(hi)),
            _ => {
                let lo = owned_bound(lo);
                let hi = owned_bound(hi);
                let mut n = 0u64;
                loop {
                    // Each page starts again at the range's start: the rows before it are
                    // gone.
                    let rows =
                        self.page(t, borrowed_bound(&lo), borrowed_bound(&hi), false, PAGE)?;
                    if rows.is_empty() {
                        return Ok(n);
                    }
                    n += self.remove_keys(t, rows.into_iter().map(|(k, _)| k).collect())?;
                }
            }
        }
    }

    /// Removes every row (the table stays).
    pub fn clear<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
    ) -> io::Result<u64> {
        self.remove_range(t, ..)
    }

    /// Keeps only the rows `keep` says yes to; how many went. A page at a time: `keep`
    /// sees every row once.
    pub fn retain<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        mut keep: impl FnMut(&K, &V) -> bool,
    ) -> io::Result<u64> {
        let mut lo: Bound<K::Owned> = Bound::Unbounded;
        let mut n = 0u64;
        loop {
            let rows = self.page(t, borrowed_bound(&lo), Bound::Unbounded, false, PAGE)?;
            let full = rows.len() == PAGE;
            let Some(next) = rows.last().map(|(k, _)| K::to_owned(k.borrow())) else {
                return Ok(n);
            };
            let gone: Vec<K::Owned> = rows
                .into_iter()
                .filter(|(k, v)| !keep(k.borrow(), v.borrow()))
                .map(|(k, _)| k)
                .collect();
            n += self.remove_keys(t, gone)?;
            if !full {
                return Ok(n);
            }
            lo = Bound::Excluded(next);
        }
    }

    fn remove_keys<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
        &self,
        t: Table<K, V>,
        keys: Vec<K::Owned>,
    ) -> io::Result<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        match &self.0.0 {
            Inner::RedbWrite(w, made) => made.noted(rb::remove_keys(w, t, &keys)),
            #[cfg(feature = "postgres")]
            Inner::Pg(s) => s.remove_keys(
                t.name(),
                keys.iter().map(|k| K::encode(k.borrow())).collect(),
            ),
            Inner::RedbRead(_) => Err(read_only()),
        }
    }
}

/// A change asked of a read transaction (never made by this module's own code).
fn read_only() -> io::Error {
    idn_common::err::other("store: a change in a read transaction")
}

/// Copies table `t` as `from` sees it into the write transaction `w` (of another store);
/// how many rows. An empty table is made all the same. For a small copy made in one
/// commit ([`snapshot::copy_tables_in_one`]). Into Postgres, a row whose key is over
/// [`KEY_MOST`] is left out, with a line in the log.
pub fn copy_table_in<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    from: &Read<'_>,
    w: &Write<'_>,
    t: Table<K, V>,
) -> io::Result<u64> {
    let mut rows = 0u64;
    from.scan(t, .., false, |k, v| {
        rows += u64::from(w.insert_copy(t, k.borrow(), v.borrow())?);
        Ok(true)
    })?;
    if rows == 0 {
        w.create_table(t)?;
    }
    Ok(rows)
}

/// Copies table `t` as `from` sees it into `to`, a commit every `per_commit` rows
/// (`from`'s view keeps the one moment however long it takes); how many rows. An empty
/// table is made in `to` all the same. For a snapshot (Postgres or redb into a redb file,
/// [`snapshot::copy_tables`]) and for moving a program's redb file into Postgres (a row
/// whose key is over [`KEY_MOST`] is left out there, with a line in the log).
pub fn copy_table<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    from: &Read<'_>,
    to: &Store,
    t: Table<K, V>,
    per_commit: usize,
) -> io::Result<u64> {
    let per_commit = per_commit.max(1);
    let mut batch: Vec<Row<K, V>> = Vec::new();
    let mut rows = 0u64;
    let flush = |batch: &mut Vec<Row<K, V>>| -> io::Result<u64> {
        if batch.is_empty() {
            return Ok(0);
        }
        let went = to.write(|w| {
            let mut went = 0;
            for (k, v) in batch.iter() {
                went += u64::from(w.insert_copy(t, k.borrow(), v.borrow())?);
            }
            Ok(went)
        })?;
        batch.clear();
        Ok(went)
    };
    from.scan(t, .., false, |k, v| {
        batch.push((k, v));
        if batch.len() >= per_commit {
            rows += flush(&mut batch)?;
        }
        Ok(true)
    })?;
    rows += flush(&mut batch)?;
    if rows == 0 {
        to.write(|w| w.create_table(t))?;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests;
