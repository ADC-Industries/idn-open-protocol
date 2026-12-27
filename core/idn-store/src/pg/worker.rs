//! A connection's thread: connecting (again), its transactions, and the statements prepared
//! on it.

use super::*;
use postgres::config::SslMode;
use postgres::{NoTls, Statement};

/// How long data sent may go unacknowledged before the connection is given up (Linux's
/// TCP_USER_TIMEOUT), when the URL doesn't say: a statement sent on a dead connection
/// fails instead of waiting for the system's retransmissions (about 15 minutes).
const USER_TIMEOUT: Duration = Duration::from_secs(10);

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

/// The note that `sslmode` doesn't apply to a Unix socket has been logged (once a run,
/// after the name of the first store that found it).
static SOCKET_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The warning about a database reached over the network unchecked, logged once (after
/// the name of the first store that found it).
static UNCHECKED_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The most statements kept prepared on a connection: a store has about 30 for its reads, and
/// a [`pool`]'s connection serves many stores, each with texts of its own (they name the
/// schema).
const STMTS_MOST: usize = 256;

/// Statements prepared on a connection, by their text (which names the schema, so one is never
/// another store's), those used last. One let go of is closed on the server too.
pub(super) struct Stmts<S = Statement> {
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
pub(super) fn connection(cfg: &PgConfig) -> io::Result<(postgres::Config, pgtls::Settings)> {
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
    pub(super) fn new(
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
    pub(super) fn start(mut self, n: usize) -> io::Result<mpsc::Sender<Job>> {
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

    /// A transaction begun, connecting (again) first if needed.
    pub(super) fn begin(&mut self, write: bool) -> io::Result<()> {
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
    pub(super) fn end(&mut self, commit: bool) -> io::Result<()> {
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
                Err(crate::rb::db_err(crate::NOTHING_KEPT))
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
    pub(super) fn ensure(&mut self) -> io::Result<()> {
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
    pub(super) fn run<R>(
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
pub(super) fn prep(
    c: &mut Client,
    stmts: &mut Stmts,
    sql: &str,
) -> Result<Statement, postgres::Error> {
    if let Some(s) = stmts.get(sql) {
        return Ok(s);
    }
    let s = c.prepare(sql)?;
    stmts.keep(sql, s.clone());
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keepalives_unless_the_url_sets_them() {
        let secs = Duration::from_secs;
        let mut c: postgres::Config = "postgres://db/x".parse().unwrap();
        tune_tcp(&mut c);
        // (A connection whose other end is gone is noticed in about ten seconds.)
        assert_eq!(c.get_keepalives_idle(), secs(5));
        assert_eq!(c.get_keepalives_interval(), Some(secs(2)));
        assert_eq!(c.get_keepalives_retries(), Some(3));
        assert_eq!(c.get_tcp_user_timeout(), Some(&secs(10)));
        // Each other than the default.
        let mut c: postgres::Config =
            "host=db dbname=x keepalives_idle=7 keepalives_interval=4 keepalives_retries=9 \
             tcp_user_timeout=7000"
                .parse()
                .unwrap();
        tune_tcp(&mut c);
        assert_eq!(c.get_keepalives_idle(), secs(7));
        assert_eq!(c.get_keepalives_interval(), Some(secs(4)));
        assert_eq!(c.get_keepalives_retries(), Some(9));
        assert_eq!(c.get_tcp_user_timeout(), Some(&secs(7)));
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
}
