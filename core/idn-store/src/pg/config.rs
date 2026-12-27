//! What a store is told ([`PgConfig`]): by the program that opens it, and by the environment
//! switches for its waits and its readers.

use super::*;

/// How long a call waits before the server is asked whether it is still there, when
/// `IDN_STORE_ANSWER_TIMEOUT` doesn't say ([`answer_timeout`]).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a call waits before the server is asked whether it is still there
/// ([`super::reach`]): `IDN_STORE_ANSWER_TIMEOUT` in seconds (0: never asked), else
/// [`ANSWER_TIMEOUT`].
pub(super) fn answer_timeout(log_name: Option<&str>) -> Option<Duration> {
    let given = idn_common::switches::value("IDN_STORE_ANSWER_TIMEOUT");
    seconds("IDN_STORE_ANSWER_TIMEOUT", given, ANSWER_TIMEOUT, log_name)
}

/// The longest one statement of the writer may run when `IDN_STORE_STATEMENT_TIMEOUT`
/// doesn't say ([`statement_timeout`]): the store's statements are short, so one this
/// long is stuck, and it would hold the only writer.
pub(super) const STATEMENT_TIMEOUT: Duration = Duration::from_secs(60);

/// The writer's statement timeout: `IDN_STORE_STATEMENT_TIMEOUT` in seconds (0: none),
/// else [`STATEMENT_TIMEOUT`].
pub(super) fn statement_timeout(log_name: Option<&str>) -> Option<Duration> {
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
pub(super) fn reader_idle(cfg: &PgConfig) -> Option<Duration> {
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
pub(super) fn pool_size(cfg: &PgConfig, given: Option<String>) -> usize {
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

/// The program's name to the database when it gives none ([`PgConfig::program`]).
const PROGRAM: &str = "idn-store";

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

#[cfg(test)]
mod tests {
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
    fn a_switch_in_seconds() {
        let five = Duration::from_secs(5);
        let of =
            |v: Option<&str>| seconds("IDN_STORE_ANSWER_TIMEOUT", v.map(Into::into), five, None);
        assert_eq!(of(None), Some(five));
        assert_eq!(of(Some(" 12 ")), Some(Duration::from_secs(12)));
        assert_eq!(of(Some("0")), None);
        assert_eq!(of(Some("soon")), Some(five));
    }
}
