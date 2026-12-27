//! The site's users (one list, §SM.3.1, kept by [`crate::users::Users`]) and the site's
//! one audit (§SM.3.3): the `audit` table of the store, kept append-only and published on
//! `idn/site/events`. The users' audit (`web::audit`, written by the API, Voice and the
//! link) goes into it through [`StoreAudit`] while the link component runs.

use super::*;

impl SiteManager {
    /// Checks a login against the site's users (§SM.3.1); `None` if the name or password
    /// is wrong. No name, or `admin`: the built-in administrator, whose password is the
    /// site password (`IDN_SITE_PASSWORD`, the
    /// `admin-password` command). `None` too while the users or the site password can't
    /// be read.
    pub fn verify_user(&self, name: &str, password: &str) -> Option<Role> {
        self.0
            .users
            .check_login(name, password, || {
                crate::read_site_password_hash(self.data_dir())
            })
            .ok()
            .map(|(_, r)| r)
    }

    /// A user's stored password hash (`admin`: the site password's), for IDN Voice's
    /// password stamp: its logins and sessions end when it changes. `None`: no such user
    /// or no password, or it can't be read now.
    pub fn password_hash(&self, name: &str) -> Option<String> {
        if name.is_empty() || name == crate::users::ADMIN {
            return crate::read_site_password_hash(self.data_dir())
                .ok()
                .flatten();
        }
        self.0.users.password_hash(name).ok().flatten()
    }

    /// Adds or changes a user ([`crate::site_api::user_set`], the one way both APIs do
    /// it: their tokens withdrawn first, their LAN sessions ended). An empty password keeps
    /// theirs; no role keeps theirs (a new user: a viewer).
    pub fn set_user(&self, name: &str, password: &str, role: Option<Role>) -> io::Result<()> {
        crate::site_api::user_set(self, name, Some(password), role)
            .map(|_| ())
            .map_err(crate::site_api::ApiError::into_io)
    }

    /// Sets the site password ([`crate::users::set_site_password`]: the built-in
    /// administrator's tokens withdrawn) and sends it to the store's copy of the folder at
    /// once. Refused while the stored one can't be read.
    pub fn set_admin_password(&self, password: &str) -> io::Result<()> {
        crate::users::set_site_password(
            &self.0.authority,
            self.data_dir(),
            &self.0.store,
            password,
            self.0.cfg.log_name.as_deref(),
        )?;
        self.files_changed();
        Ok(())
    }

    /// The site password given at the program's start by whoever runs it
    /// (`IDN_SITE_PASSWORD`): as [`set_admin_password`](Self::set_admin_password), but a
    /// stored one that can't be read is replaced ([`crate::users::reset_site_password`]).
    /// Not for a request from a panel or an API.
    pub fn reset_admin_password(&self, password: &str) -> io::Result<()> {
        crate::users::reset_site_password(
            &self.0.authority,
            self.data_dir(),
            &self.0.store,
            password,
            self.0.cfg.log_name.as_deref(),
        )?;
        self.files_changed();
        Ok(())
    }

    /// The users (name, role); the built-in administrator isn't listed.
    pub fn users(&self) -> io::Result<Vec<(String, Role)>> {
        Ok(self.0.users.list())
    }

    /// Removes a user ([`crate::site_api::user_remove`]: their tokens withdrawn first);
    /// `false` if there was none.
    pub fn remove_user(&self, name: &str) -> io::Result<bool> {
        match crate::site_api::user_remove(self, name) {
            Ok(()) => Ok(true),
            Err(crate::site_api::ApiError::NotFound(_)) => Ok(false),
            Err(e) => Err(e.into_io()),
        }
    }

    /// The caller a token on the API is (§SM.3.5, §SM.11): a named API key or an access
    /// token for [`crate::tokens::SITE_API`] that holds now, with the role
    /// [`crate::tokens::verify_site_token`] gives it, and the name its changes are audited
    /// under (`key:<id>` for a key). `None`: not one, or the users can't be read.
    pub(crate) fn token_caller(&self, tok: &str) -> Option<(Role, String)> {
        let t = self.site_api_token(tok)?;
        if let Some(id) = t.sub.strip_prefix("key:").filter(|_| t.key) {
            self.key_used(id);
        }
        Some((t.role, t.claims.sub))
    }

    /// `tok` checked as a token for [`crate::tokens::SITE_API`]
    /// ([`crate::tokens::verify_site_token`]).
    pub(crate) fn site_api_token(&self, tok: &str) -> Option<crate::tokens::SiteToken> {
        crate::tokens::verify_site_token(
            &self.0.authority,
            &self.0.users,
            tok,
            crate::tokens::SITE_API,
        )
        .ok()
    }

    /// A named key used here: told on (its `last_used`), at most once a minute a key.
    fn key_used(&self, id: &str) {
        if !self.0.keys_noted.due(id) {
            return;
        }
        let hook = self.0.key_used.lock_ok().clone();
        if let Some(f) = hook {
            f(id);
        }
    }

    /// The user's sessions elsewhere (the LAN API's) told to end.
    pub(crate) fn user_changed(&self, user: &str) {
        let hook = self.0.user_changed.lock_ok().clone();
        if let Some(f) = hook {
            f(user);
        }
    }

    /// Records one audit entry in the site's one audit (§SM.3.3): the `audit` table,
    /// kept append-only (two years), each entry also published on `idn/site/events`. The
    /// one line shape, the LAN API's too (`web::audit`): `{at, user, peer, client,
    /// machine, action, ok, error, detail}`; inside a request of the link's API, its
    /// address and client ([`crate::link::http::request_from`]).
    pub fn audit(&self, user: &str, machine: &str, kind: &str, detail: serde_json::Value) {
        self.audit_result(user, machine, kind, detail, None);
    }

    /// [`audit`](Self::audit) of a change that failed (`error`) or was done (`None`).
    pub fn audit_result(
        &self,
        user: &str,
        machine: &str,
        kind: &str,
        detail: serde_json::Value,
        error: Option<&str>,
    ) {
        let (peer, client) = crate::link::http::request_from();
        self.0.users.audit_store().write_line(serde_json::json!({
            "at": idn_common::epoch::secs(),
            "user": user,
            "peer": peer,
            "client": client,
            "machine": machine,
            "action": kind,
            "ok": error.is_none(),
            "error": error,
            "detail": idn_web::audit::detail_of(&detail),
        }));
    }

    /// A request refused for the caller's role (§SM.3.2): `refused`, not done.
    pub(crate) fn audit_refused(&self, user: &str, detail: serde_json::Value) {
        self.audit_result(
            user,
            "",
            "refused",
            detail,
            Some("the caller's role can't do that"),
        );
    }

    /// The site's users' audit ([`crate::users::Users`], the API's and Voice's, the
    /// link's own above) into the store from now on: its lines committed by the audit's
    /// own thread ([`AuditWriter`]), never on the caller's (a runtime worker's) thread.
    /// Should that thread not start, each line is committed where it is written, as
    /// before.
    pub(super) fn audit_into_store(&self) {
        let (store, broker) = (self.0.store.clone(), self.0.broker.clone());
        if let Err(e) = self.0.audit_writer.start(move |lines| {
            let bytes: Vec<Vec<u8>> = lines
                .iter()
                .map(|rec| serde_json::to_vec(rec).unwrap_or_default())
                .collect();
            table_write_all(&store, &bytes)?;
            for rec in lines {
                publish_audit(&broker, rec);
            }
            Ok(())
        }) {
            self.log(&format!(
                "site manager: the audit's writer didn't start: {e} (each line committed \
                 where it is written)"
            ));
        }
        self.0
            .users
            .audit_store()
            .set_sink(Arc::new(StoreAudit(Arc::downgrade(&self.0))));
    }

    /// One line of the audit into the table (`time_ms` and `machine` added when the
    /// line has none), and out on `idn/site/events`: handed to the audit's writer
    /// ([`AuditWriter`]); committed here only when its thread never started. `false` when
    /// it wasn't taken (the writer closed or full, the commit here failed): the caller
    /// keeps it in the folder's file, or in memory while that takes nothing either.
    fn audit_put(&self, line: &serde_json::Value) -> bool {
        let (rec, bytes) = audit_record(line);
        let rec = match self.0.audit_writer.push(rec) {
            Ok(()) => return true,
            Err(NotTaken::NotStarted(rec)) => rec,
            Err(NotTaken::ClosedOrFull) => return false,
        };
        if let Err(e) = table_write(&self.0.store, &bytes) {
            self.log(&format!(
                "site manager: audit: {e} (the line goes to the folder's file, if that takes it)"
            ));
            return false;
        }
        publish_audit(&self.0.broker, &rec);
        true
    }

    /// Waits until the audit's lines written before this call are in the table (at most
    /// [`AUDIT_WAIT`]): a read of the audit right after a change finds the change's line.
    pub(super) fn audit_settled(&self) {
        self.0.audit_writer.settled(AUDIT_WAIT);
    }

    /// The audit's writer stopped (at the Site Manager's stop): the lines it holds
    /// committed first ([`AUDIT_CLOSE_WAIT`] at most); lines written after it go to the
    /// folder's file, so none is lost when the program ends. Whether it ended in that time.
    pub(super) fn audit_close(&self) -> bool {
        self.0.audit_writer.close(AUDIT_CLOSE_WAIT)
    }

    /// Audit entries after sequence `after`, newest first, at most `n`.
    pub fn audit_log(&self, after: u64, n: usize) -> io::Result<Vec<(u64, serde_json::Value)>> {
        self.audit_settled();
        table_read(&self.0.store, after, n).map(|(lines, _)| lines)
    }
}

/// An audit line out on `idn/site/events` (on the broker only, in the events' shape; the
/// journal keeps the site's events, the audit table the records).
fn publish_audit(broker: &Broker, rec: &serde_json::Value) {
    let _ = broker.publish(&Msg::new(
        crate::journal::EVENTS_TOPIC,
        serde_json::to_vec(&serde_json::json!({
            "event": "audit",
            "id": idn_open_protocol::random::token_hex(16),
            "time_ms": rec["time_ms"],
            "machine": rec["machine"],
            "audit": rec,
        }))
        .unwrap_or_default(),
        1,
        false,
    ));
}

/// The longest a reader of the audit waits for the lines before it to be committed.
const AUDIT_WAIT: Duration = Duration::from_secs(2);

/// The longest the stop waits for the audit's writer to commit what it holds (within the
/// stop's own few seconds).
const AUDIT_CLOSE_WAIT: Duration = Duration::from_secs(1);

/// The most audit lines committed in one transaction.
const AUDIT_BATCH: usize = 256;

/// The most audit lines waiting for the writer: past it, a line is kept in the folder's
/// file instead (a store far behind doesn't fill the memory).
const AUDIT_QUEUE_MAX: usize = 10_000;

/// The audit's writer: lines handed over by whoever audits (a
/// request's handler on a runtime worker, a machine's batch, the LAN API) and committed
/// in order by one thread of its own, up to [`AUDIT_BATCH`] in one commit, so no runtime
/// worker waits on the store's disk sync or on Postgres. A commit that fails, or a line
/// handed over once the writer is closed or full, goes to the folder's audit file, as a
/// line the store didn't take always did. When that can't be written either (both on a full
/// disk), its lines are held in memory ([`idn_web::audit::Held`]) and tried again before the
/// next ones, or by themselves after a while. Dropped (the Site
/// Manager gone), its thread commits what it holds and ends (waited for a moment).
pub(super) struct AuditWriter(Arc<AuditQueue>);

/// Why the audit's writer didn't take a line.
#[derive(Debug)]
enum NotTaken {
    /// Its thread never started (or is gone): the line, for the caller to commit itself.
    NotStarted(serde_json::Value),
    /// Closed (the Site Manager stopping), or [`AUDIT_QUEUE_MAX`] lines waiting: the line
    /// goes to the folder's file.
    ClosedOrFull,
}

/// The writer's queue, shared with its thread.
struct AuditQueue {
    state: Mutex<AuditState>,
    /// Told when a line is queued, a batch is done, or the writer closes.
    changed: std::sync::Condvar,
    /// The folder's audit file, for the lines the table didn't take.
    file: PathBuf,
    /// The Site Manager's name in its log lines ([`Config::log_name`]).
    log_name: Option<String>,
}

/// What the writer holds and how far it is.
#[derive(Default)]
struct AuditState {
    /// The lines waiting, oldest first.
    lines: std::collections::VecDeque<serde_json::Value>,
    /// Lines ever queued.
    queued: u64,
    /// Of those, the lines done (committed, kept in the file, or held for a later try).
    done: u64,
    /// Its thread runs (started, and not yet ended).
    running: bool,
    /// Takes no more lines; its thread ends once the queue is empty.
    closed: bool,
}

impl AuditWriter {
    /// A writer whose failed lines go to `file`, said in the log after `log_name`; it
    /// takes lines once [`start`](Self::start)ed. Dropped (the Site Manager gone), it is
    /// closed.
    pub(super) fn new(file: PathBuf, log_name: Option<String>) -> AuditWriter {
        AuditWriter(Arc::new(AuditQueue {
            state: Mutex::new(AuditState::default()),
            changed: std::sync::Condvar::new(),
            file,
            log_name,
        }))
    }

    /// Starts its thread: `commit` puts lines into the table, in one transaction.
    fn start(
        &self,
        commit: impl FnMut(&[serde_json::Value]) -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        self.0.state.lock_ok().running = true;
        let q = self.0.clone();
        let started = std::thread::Builder::new()
            .name("idn-sm-audit".into())
            .spawn(move || q.run(commit));
        if started.is_err() {
            self.0.state.lock_ok().running = false;
        }
        started.map(drop)
    }

    /// Hands `rec` to the thread; [`NotTaken`] when it doesn't take it: the caller
    /// writes it itself.
    fn push(&self, rec: serde_json::Value) -> Result<(), NotTaken> {
        let mut s = self.0.state.lock_ok();
        if s.closed || s.lines.len() >= AUDIT_QUEUE_MAX {
            return Err(NotTaken::ClosedOrFull);
        }
        if !s.running {
            return Err(NotTaken::NotStarted(rec));
        }
        s.lines.push_back(rec);
        s.queued += 1;
        drop(s);
        self.0.changed.notify_all();
        Ok(())
    }

    /// Waits until the lines queued before this call are done, `most` at most.
    fn settled(&self, most: Duration) {
        let until = std::time::Instant::now() + most;
        let mut s = self.0.state.lock_ok();
        let target = s.queued;
        while s.done < target && s.running {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            s = match self.0.changed.wait_timeout(s, left) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
        }
    }

    /// Takes no more lines, and waits (`most` at most) until its thread has committed
    /// those it holds and ended; whether it has.
    fn close(&self, most: Duration) -> bool {
        self.0.state.lock_ok().closed = true;
        self.0.changed.notify_all();
        let until = std::time::Instant::now() + most;
        let mut s = self.0.state.lock_ok();
        while s.running {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            s = match self.0.changed.wait_timeout(s, left) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
        }
        true
    }
}

impl Drop for AuditWriter {
    /// Closed ([`AUDIT_CLOSE_WAIT`] at most): its thread commits what it holds and ends,
    /// letting go of the store, so a Site Manager gone has let go of its database.
    fn drop(&mut self) {
        self.close(AUDIT_CLOSE_WAIT);
    }
}

impl AuditQueue {
    /// The writer's thread: batches of lines, in order, each committed by `commit`; a
    /// batch it couldn't commit (or a panic in it) kept in the folder's file, else held and
    /// tried again. Ends once closed and empty, what is held tried a last time.
    fn run(&self, mut commit: impl FnMut(&[serde_json::Value]) -> io::Result<()>) {
        let mut held = idn_web::audit::Held::default();
        loop {
            let batch: Vec<serde_json::Value> = {
                let mut s = self.state.lock_ok();
                while s.lines.is_empty() && !s.closed && !held.due() {
                    s = match held.wait() {
                        None => match self.changed.wait(s) {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        },
                        Some(left) => match self.changed.wait_timeout(s, left) {
                            Ok((g, _)) => g,
                            Err(p) => p.into_inner().0,
                        },
                    };
                }
                if s.lines.is_empty() && s.closed {
                    drop(s);
                    if !held.is_empty() {
                        self.keep(&mut held, &[], &mut commit);
                    }
                    if !held.is_empty() {
                        log_as(
                            self.log_name.as_deref(),
                            &format!(
                                "site manager: audit: the {} lines held in memory are lost",
                                held.len()
                            ),
                        );
                    }
                    // What the commit holds (the store, the broker) let go before the
                    // writer is seen to have ended: a start right after finds the
                    // database free.
                    drop(commit);
                    self.state.lock_ok().running = false;
                    self.changed.notify_all();
                    return;
                }
                let n = s.lines.len().min(AUDIT_BATCH);
                s.lines.drain(..n).collect()
            };
            self.keep(&mut held, &batch, &mut commit);
            self.state.lock_ok().done += batch.len() as u64;
            self.changed.notify_all();
        }
    }

    /// The lines `held`, then `batch`, into the table by `commit`, else into the folder's
    /// audit file (one at a time with the audit's own appends and trims); held when neither
    /// takes them. (The log said that they were in the file, and they were lost.)
    fn keep(
        &self,
        held: &mut idn_web::audit::Held,
        batch: &[serde_json::Value],
        commit: &mut impl FnMut(&[serde_json::Value]) -> io::Result<()>,
    ) {
        let log = |said: &str| {
            log_as(
                self.log_name.as_deref(),
                &format!("site manager: audit: {said}"),
            )
        };
        let said = held.write(batch, AUDIT_BATCH, |lines| {
            let committed =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| commit(lines)))
                    .unwrap_or_else(|_| Err(io::Error::other("the audit's commit panicked")));
            let Err(e) = committed else {
                return Ok(());
            };
            idn_web::audit::append(&self.file, lines)
                .map_err(|f| io::Error::other(format!("{e}; {}: {f}", self.file.display())))?;
            log(&format!("{e} (the line kept in the folder's file)"));
            Ok(())
        });
        if let Some(said) = said {
            log(&said);
        }
    }
}

/// An audit line as the table keeps it (`time_ms` and `machine` added when it has none),
/// and its bytes: the one preparation, with the link running or not.
fn audit_record(line: &serde_json::Value) -> (serde_json::Value, Vec<u8>) {
    let mut rec = line.clone();
    if let Some(o) = rec.as_object_mut() {
        o.entry("time_ms").or_insert_with(|| wire::now_ms().into());
        o.entry("machine").or_insert_with(|| "".into());
    }
    let bytes = serde_json::to_vec(&rec).unwrap_or_default();
    (rec, bytes)
}

/// One audit line into the store's `audit` table; entries older than two years dropped.
fn table_write(store: &Store, bytes: &[u8]) -> io::Result<()> {
    table_write_all(store, &[bytes.to_vec()])
}

/// Audit lines into the store's `audit` table in one commit, in order, numbered one after
/// another; entries older than two years dropped. A store in a file is tried twice: after a
/// disk error it takes nothing until it is opened again, at the use after the one that finds
/// that out. (The first lines after a full disk had room again went to the folder's file.)
fn table_write_all(store: &Store, lines: &[Vec<u8>]) -> io::Result<()> {
    table_write_once(store, lines).or_else(|e| {
        if store.is_postgres() {
            return Err(e);
        }
        table_write_once(store, lines).map_err(|_| e)
    })
}

/// [`table_write_all`], tried once.
fn table_write_once(store: &Store, lines: &[Vec<u8>]) -> io::Result<()> {
    const TWO_YEARS_MS: i64 = 2 * 365 * 24 * 3600 * 1000;
    if lines.is_empty() {
        return Ok(());
    }
    store.write(|w| {
        let mut seq = w.get(COUNTS, "audit")?.unwrap_or(0);
        for bytes in lines {
            seq += 1;
            w.insert(AUDIT, &seq, bytes.as_slice())?;
        }
        w.insert(COUNTS, "audit", &seq)?;
        // Drop entries older than two years: from the oldest, up to the first that
        // isn't (or can't be read).
        let cutoff = wire::now_ms() - TWO_YEARS_MS;
        let mut old: Vec<u64> = Vec::new();
        w.scan(AUDIT, .., false, |k, v| {
            let expired = serde_json::from_slice::<serde_json::Value>(&v)
                .ok()
                .and_then(|j| j.get("time_ms").and_then(|t| t.as_i64()))
                .is_some_and(|t| t < cutoff);
            if expired {
                old.push(k);
            }
            Ok(expired)
        })?;
        for k in old {
            w.remove(AUDIT, &k)?;
        }
        Ok(())
    })
}

/// Audit lines read: each with its sequence, newest first; and how many lines after the
/// `after` asked for are older than those and weren't given (more than `n` were there).
type AuditPage = (Vec<(u64, serde_json::Value)>, u64);

/// Audit entries after sequence `after`, newest first, at most `n`; and how many entries
/// after `after` were left out, older than those given (a
/// poller more than `n` behind is told, not left to skip lines without knowing).
fn table_read(store: &Store, after: u64, n: usize) -> io::Result<AuditPage> {
    // From the newest back, stopping at `n`: the table holds two years.
    let mut out = Vec::new();
    if n == 0 {
        return Ok((out, 0));
    }
    let from = after.saturating_add(1);
    let skipped = store.read(|r| {
        // The oldest line looked at.
        let mut oldest = None;
        r.scan(AUDIT, from.., true, |k, v| {
            oldest = Some(k);
            if let Ok(j) = serde_json::from_slice(&v) {
                out.push((k, j));
            }
            Ok(out.len() < n)
        })?;
        let Some(oldest) = oldest else {
            return Ok(0);
        };
        // The lines kept are numbered without a gap from the oldest kept (only the
        // oldest are ever dropped): those from `from` (or the oldest kept) up to the
        // oldest looked at weren't given.
        let first = r.first(AUDIT)?.map_or(oldest, |(k, _)| k);
        Ok(oldest.saturating_sub(first.max(from)))
    })?;
    Ok((out, skipped))
}

/// The users' audit in the store's `audit` table with no link component running
/// (`--no-link`): the same table, read the same way, as when it runs.
pub(crate) struct TableAudit(pub(crate) Store);

impl idn_web::audit::Sink for TableAudit {
    fn write(&self, line: &serde_json::Value) -> bool {
        let (_, bytes) = audit_record(line);
        table_write(&self.0, &bytes)
            .inspect_err(|e| {
                idn_open_protocol::log::log(&format!(
                    "site manager: audit: {e} (the line goes to the folder's file, if that takes \
                     it)"
                ))
            })
            .is_ok()
    }

    fn newest(&self, n: usize) -> Option<Vec<serde_json::Value>> {
        table_read(&self.0, 0, n)
            .ok()
            .map(|(lines, _)| numbered(lines))
    }

    fn newest_after(&self, after: u64, n: usize) -> Option<Vec<serde_json::Value>> {
        table_read(&self.0, after, n).ok().map(numbered_after)
    }
}

/// Audit lines read from the table, each with its `seq` (what `?after=` takes).
fn numbered(lines: Vec<(u64, serde_json::Value)>) -> Vec<serde_json::Value> {
    lines
        .into_iter()
        .map(|(seq, mut rec)| {
            if let Some(o) = rec.as_object_mut() {
                o.insert("seq".into(), seq.into());
            }
            rec
        })
        .collect()
}

/// [`numbered`] for a read after a line (`?after=`): when lines after it were left out
/// (more than `n` were there), the oldest line given carries how many as `skipped`, so a
/// poller that fell behind knows.
fn numbered_after((lines, skipped): AuditPage) -> Vec<serde_json::Value> {
    let mut out = numbered(lines);
    if skipped > 0
        && let Some(o) = out.last_mut().and_then(|l| l.as_object_mut())
    {
        o.insert("skipped".into(), skipped.into());
    }
    out
}

/// The users' audit's sink (`web::audit::Sink`): its lines into the store's `audit` table
/// and read back from there, each with its `seq`. Holds the Site Manager weakly: once it
/// is gone, the lines go to `audit.jsonl` again.
struct StoreAudit(std::sync::Weak<Shared>);

impl idn_web::audit::Sink for StoreAudit {
    fn write(&self, line: &serde_json::Value) -> bool {
        let Some(s) = self.0.upgrade() else {
            return false;
        };
        SiteManager(s).audit_put(line)
    }

    fn newest(&self, n: usize) -> Option<Vec<serde_json::Value>> {
        let sm = SiteManager(self.0.upgrade()?);
        sm.audit_log(0, n).ok().map(numbered)
    }

    fn newest_after(&self, after: u64, n: usize) -> Option<Vec<serde_json::Value>> {
        let sm = SiteManager(self.0.upgrade()?);
        sm.audit_settled();
        table_read(&sm.0.store, after, n).ok().map(numbered_after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read after a line gives the newest `n` after it and says how many older ones it
    /// left out; one that gives them all says none.
    #[test]
    fn a_reader_behind_is_told_what_it_skipped() {
        let dir = idn_common::testing::TempDir::new("idn-sm-audit-read");
        let db = Store::open_redb(&dir.join("site.redb")).unwrap();
        for i in 0..10 {
            let (_, bytes) = audit_record(&serde_json::json!({"action": "x", "i": i}));
            table_write(&db, &bytes).unwrap();
        }
        let seqs = |p: &AuditPage| p.0.iter().map(|(s, _)| *s).collect::<Vec<u64>>();
        // 8 lines after 2, 3 given (10, 9, 8): 5 left out (3 to 7).
        let p = table_read(&db, 2, 3).unwrap();
        assert_eq!(seqs(&p), vec![10u64, 9, 8]);
        assert_eq!(p.1, 5);
        let lines = numbered_after(p);
        assert_eq!(lines[2]["seq"], 8);
        assert_eq!(lines[2]["skipped"], 5);
        assert!(lines[0].get("skipped").is_none());
        // All of them given: none left out, no `skipped`.
        let p = table_read(&db, 6, 10).unwrap();
        assert_eq!(seqs(&p), vec![10u64, 9, 8, 7]);
        assert_eq!(p.1, 0);
        assert!(numbered_after(p).iter().all(|l| l.get("skipped").is_none()));
        // Exactly `n` after it: none left out.
        let p = table_read(&db, 7, 3).unwrap();
        assert_eq!((seqs(&p), p.1), (vec![10u64, 9, 8], 0u64));
        // Nothing after it.
        assert_eq!(table_read(&db, 10, 3).unwrap().1, 0);
        // An `after` older than the oldest line kept counts from the oldest kept.
        db.write(|w| w.remove(AUDIT, &1u64).map(drop)).unwrap();
        db.write(|w| w.remove(AUDIT, &2u64).map(drop)).unwrap();
        assert_eq!(table_read(&db, 0, 3).unwrap().1, 5);
    }

    /// The audit's writer commits the lines handed to it in order, on its own thread, many
    /// in one commit; a reader after them finds them all; a commit that fails keeps its
    /// lines in the folder's file; the close commits what is left and takes no more
    #[test]
    fn the_audit_writer_keeps_the_order_and_loses_nothing() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        let dir = idn_common::testing::TempDir::new("idn-sm-audit-writer");
        let db = Store::open_redb(&dir.join("site.redb")).unwrap();
        let file = dir.join(crate::users::AUDIT_FILE);
        let w = AuditWriter::new(file.clone(), None);
        // Not started: not taken (the caller writes it itself).
        assert!(w.push(serde_json::json!({"i": 0})).is_err());
        let fail = Arc::new(AtomicBool::new(false));
        let commits = Arc::new(AtomicUsize::new(0));
        // The largest commit seen: the bound below alone held for a writer that ignored
        // the batch's size.
        let largest = Arc::new(AtomicUsize::new(0));
        let (db2, fail2, commits2) = (db.clone(), fail.clone(), commits.clone());
        let largest2 = largest.clone();
        w.start(move |lines| {
            if fail2.load(Relaxed) {
                return Err(io::Error::other("the disk is full"));
            }
            commits2.fetch_add(1, Relaxed);
            largest2.fetch_max(lines.len(), Relaxed);
            let bytes: Vec<Vec<u8>> = lines
                .iter()
                .map(|l| serde_json::to_vec(l).unwrap_or_default())
                .collect();
            table_write_all(&db2, &bytes)
        })
        .unwrap();
        for i in 1..=600 {
            w.push(serde_json::json!({"i": i})).unwrap();
        }
        w.settled(Duration::from_secs(20));
        let (lines, _) = table_read(&db, 0, 1000).unwrap();
        let got: Vec<i64> = lines
            .iter()
            .rev()
            .filter_map(|(_, l)| l["i"].as_i64())
            .collect();
        assert_eq!(got, (1..=600).collect::<Vec<i64>>(), "every line, in order");
        assert!(
            largest.load(Relaxed) <= AUDIT_BATCH,
            "at most a batch a commit"
        );
        assert!(commits.load(Relaxed) >= 600usize.div_ceil(AUDIT_BATCH));
        // A commit that fails: its line in the folder's file.
        fail.store(true, Relaxed);
        w.push(serde_json::json!({"i": 601})).unwrap();
        w.settled(Duration::from_secs(20));
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(text.contains("\"i\":601"), "{text}");
        // Closed: what it holds committed first, then nothing more taken.
        fail.store(false, Relaxed);
        w.push(serde_json::json!({"i": 602})).unwrap();
        assert!(w.close(Duration::from_secs(20)));
        assert!(w.push(serde_json::json!({"i": 603})).is_err());
        let (newest, _) = table_read(&db, 0, 1).unwrap();
        assert_eq!(newest[0].1["i"], 602);
    }

    /// A close says when its thread hadn't ended in time (its commit still going on), and
    /// that it has once it did.
    #[test]
    fn a_close_says_whether_the_writer_ended() {
        let dir = idn_common::testing::TempDir::new("idn-sm-audit-close");
        let w = AuditWriter::new(dir.join(crate::users::AUDIT_FILE), None);
        let (go, gone) = std::sync::mpsc::channel::<()>();
        w.start(move |_| {
            let _ = gone.recv();
            Ok(())
        })
        .unwrap();
        w.push(serde_json::json!({"i": 1})).unwrap();
        assert!(!w.close(Duration::from_millis(50)));
        drop(go);
        assert!(w.close(Duration::from_secs(20)));
    }

    /// Lines neither the table nor the folder's file takes (both on a full disk) are held,
    /// and are in the table, in their order, once it takes lines again: with the next line,
    /// or at the close.
    #[test]
    fn lines_written_nowhere_are_in_the_table_once_it_takes_them() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let dir = idn_common::testing::TempDir::new("idn-sm-audit-held");
        let db = Store::open_redb(&dir.join("site.redb")).unwrap();
        let file = dir.join(crate::users::AUDIT_FILE);
        // (A folder in the file's place: no append works.)
        std::fs::create_dir(&file).unwrap();
        let w = AuditWriter::new(file, None);
        let full = Arc::new(AtomicBool::new(true));
        let (db2, full2) = (db.clone(), full.clone());
        w.start(move |lines| {
            if full2.load(Relaxed) {
                return Err(io::Error::other("the disk is full"));
            }
            let bytes: Vec<Vec<u8>> = lines
                .iter()
                .map(|l| serde_json::to_vec(l).unwrap_or_default())
                .collect();
            table_write_all(&db2, &bytes)
        })
        .unwrap();
        let push = |action: &str| {
            w.push(serde_json::json!({ "action": action })).unwrap();
            w.settled(Duration::from_secs(20));
        };
        let actions = || -> Vec<String> {
            let (lines, _) = table_read(&db, 0, 10).unwrap();
            lines
                .iter()
                .rev()
                .filter_map(|(_, l)| l["action"].as_str().map(str::to_owned))
                .collect()
        };
        push("voice.handset.revoke_failed");
        push("second");
        assert!(actions().is_empty());
        full.store(false, Relaxed);
        push("third");
        let mut want = vec!["voice.handset.revoke_failed", "second", "third"];
        assert_eq!(actions(), want);
        // Held at the close: tried a last time.
        full.store(true, Relaxed);
        push("fourth");
        assert_eq!(actions(), want);
        full.store(false, Relaxed);
        assert!(w.close(Duration::from_secs(20)));
        want.push("fourth");
        assert_eq!(actions(), want);
    }
}
