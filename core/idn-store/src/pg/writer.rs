//! What the writer's connection does first: its lock on the schema, and the schema's tables
//! checked or made.

use super::*;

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

impl Worker {
    /// The writer's session settings once it holds the lock: the server's own keepalives
    /// on this session (so that a session whose client is gone ends, and its lock with
    /// it, in about ten seconds rather than the server's system default), and the session's
    /// process id kept for connecting again.
    pub(super) fn writer_session(&mut self, c: &mut Client) {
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
    pub(super) fn writer_setup(&self, c: &mut Client) -> io::Result<()> {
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
}
