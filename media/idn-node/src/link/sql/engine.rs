//! Running the queries: the outbox, the workers, and the engine that schedules and answers.

use super::*;
use crate::refused::{Code, Refusal};

// ---------------------------------------------------------------------------------------
// Running the queries.

/// Where the module's messages and values go (the Node; a list in tests).
pub trait Out: Send + Sync {
    fn send(&self, kind: &str, payload: Vec<u8>) -> io::Result<String>;
    fn send_values(&self, values: &[Value]) -> io::Result<String>;
}

impl Out for LinkClient {
    fn send(&self, kind: &str, payload: Vec<u8>) -> io::Result<String> {
        LinkClient::send(self, kind, payload)
    }
    fn send_values(&self, values: &[Value]) -> io::Result<String> {
        LinkClient::send_values(self, values)
    }
}

/// Runs a job for a connection (a worker process; a stand-in in tests).
pub trait Run: Send + Sync {
    fn run(&self, connection: &str, lane: Lane, job: &Job) -> Result<Table, Fail>;
}

/// Scheduled queries and requests use separate workers, so a request is never queued
/// behind a long scheduled read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lane {
    Scheduled,
    Request,
}

type Shared = Arc<Mutex<worker::Worker>>;

/// The workers, one per connection and lane, started on first use.
pub struct Workers {
    launches: HashMap<String, Result<worker::Launch, String>>,
    running: Mutex<HashMap<(String, Lane), Shared>>,
}

impl Workers {
    pub fn new(cfg: &SqlConfig, secrets: &BTreeMap<String, String>, program: &Helper) -> Workers {
        Workers {
            launches: cfg
                .connection
                .iter()
                .map(|c| (c.name.clone(), launch_for(c, secrets, program)))
                .collect(),
            running: Mutex::new(HashMap::new()),
        }
    }
}

impl Run for Workers {
    fn run(&self, connection: &str, lane: Lane, job: &Job) -> Result<Table, Fail> {
        let launch = match self.launches.get(connection) {
            Some(Ok(l)) => l.clone(),
            Some(Err(e)) => return Err(Fail::Error(e.clone())),
            None => return Err(Fail::Error(format!("no connection \"{connection}\""))),
        };
        let w = self
            .running
            .lock_ok()
            .entry((connection.to_owned(), lane))
            .or_insert_with(|| Arc::new(Mutex::new(worker::Worker::new(launch))))
            .clone();
        let mut w = w.lock_ok();
        w.call(job, Duration::from_secs(job.timeout_s + 10))
    }
}

/// A query's state, for the local API and the Site Manager (`sql/<query>/state`,
/// `sql/<query>/error` and `sql/<query>/run` values).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct QueryState {
    /// `ok`, `unavailable`, `timeout`, `error`, `waiting` (no one logged in), `refused`
    /// (not read-only or badly set), or `starting`.
    pub state: String,
    pub error: Option<String>,
    pub last_run_ms: i64,
    pub last_ok_ms: i64,
    pub rows: usize,
}

/// How a scheduled query's run ended ([`Engine::run_once`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ran {
    /// Done (or failed, and said): again at its next turn.
    Done,
    /// A cursor read a full page: again at once.
    More,
    /// Not run: another run of the same cursor is still going.
    Busy,
}

/// A cursor whose other run is still going (the engine's before a reload or a restart)
/// is tried again after this long, or at its next turn when that comes first: one read
/// every hour skipped a whole hour.
const BUSY_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};

/// The SQL module: its queries' threads, and requests.
pub struct Engine {
    cfg: SqlConfig,
    secrets: Arc<BTreeMap<String, String>>,
    run: Arc<dyn Run>,
    out: Arc<dyn Out>,
    dir: PathBuf,
    states: Mutex<BTreeMap<String, QueryState>>,
    /// When each query's figures last went to the Site Manager.
    reported: Mutex<BTreeMap<String, std::time::Instant>>,
    /// Problems with the settings: those queries don't run.
    bad: BTreeMap<String, String>,
}

impl Engine {
    /// `dir`: where the cursors are kept (`<state>/sql`).
    pub fn new(
        cfg: SqlConfig,
        secrets: Arc<BTreeMap<String, String>>,
        run: Arc<dyn Run>,
        out: Arc<dyn Out>,
        dir: PathBuf,
    ) -> Arc<Engine> {
        let bad: BTreeMap<String, String> = check(&cfg).into_iter().collect();
        for (q, w) in advice(&cfg) {
            idn_open_protocol::log::log(&format!("sql {q}: {w}"));
        }
        let mut states = BTreeMap::new();
        for q in &cfg.query {
            let st = match bad.get(&q.name) {
                Some(why) => QueryState {
                    state: "refused".into(),
                    error: Some(why.clone()),
                    ..Default::default()
                },
                None => QueryState {
                    state: "starting".into(),
                    ..Default::default()
                },
            };
            states.insert(q.name.clone(), st);
        }
        Arc::new(Engine {
            cfg,
            secrets,
            run,
            out,
            dir,
            states: Mutex::new(states),
            reported: Mutex::new(BTreeMap::new()),
            bad,
        })
    }

    /// The problems found in the settings (query or connection → why).
    pub fn problems(&self) -> Vec<(String, String)> {
        self.bad
            .iter()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect()
    }

    /// Every query's state.
    pub fn states(&self) -> BTreeMap<String, QueryState> {
        self.states.lock_ok().clone()
    }

    /// Starts a thread per scheduled query.
    pub fn start(self: &Arc<Self>, stop: Arc<AtomicBool>) {
        for q in self.cfg.query.clone() {
            if q.kind == Kind::Request || self.bad.contains_key(&q.name) {
                continue;
            }
            let me = self.clone();
            let stop = stop.clone();
            let _ = std::thread::Builder::new()
                .name(format!("idn-sql-{}", q.name))
                .spawn(move || me.schedule(q, stop));
        }
        // The refused ones are reported once.
        for (name, st) in self.states() {
            if st.state == "refused" {
                idn_open_protocol::log::log(&format!(
                    "sql {name}: not run: {}",
                    st.error.as_deref().unwrap_or("")
                ));
                self.report(&name, st);
            }
        }
    }

    fn every(&self, q: &Query) -> Duration {
        let s = self
            .cfg
            .every
            .get(&q.name)
            .copied()
            .or(q.every_s)
            .unwrap_or(60);
        Duration::from_secs(s.clamp(1, 7 * 86_400))
    }

    fn schedule(&self, q: Query, stop: Arc<AtomicBool>) {
        let mut latest: HashMap<String, Json> = HashMap::new();
        loop {
            // A cursor with a full page runs again at once (a backlog), a few times.
            let mut ran = Ran::Done;
            for _ in 0..20 {
                ran = self.run_once(&q, &mut latest);
                if ran != Ran::More || stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
            }
            let every = self.every(&q);
            let wait = match ran {
                Ran::Busy => every.min(BUSY_RETRY),
                Ran::Done | Ran::More => every,
            };
            if crate::link::modules::wait_or_stop(&stop, wait) {
                return;
            }
        }
    }

    fn connection(&self, name: &str) -> Option<&Connection> {
        self.cfg.connection.iter().find(|c| c.name == name)
    }

    /// The job for a query: its connection string, parameters and the per-query settings.
    fn job(&self, q: &Query, params: Vec<Json>) -> Result<Job, Fail> {
        self.job_on(
            &q.connection,
            &q.sql,
            q.read_uncommitted,
            q.timeout_s(),
            params,
        )
    }

    /// The job for `sql` on a connection: its connection string and what it sets first.
    fn job_on(
        &self,
        connection: &str,
        sql: &str,
        read_uncommitted: bool,
        timeout_s: u64,
        params: Vec<Json>,
    ) -> Result<Job, Fail> {
        let c = self
            .connection(connection)
            .ok_or_else(|| Fail::Refused(format!("no connection \"{connection}\"")))?;
        let conn = connection_string(c, &self.secrets).map_err(Fail::Refused)?;
        let init = c.init.clone();
        let mut each = Vec::new();
        if is_mssql(c) {
            each.push(format!(
                "SET LOCK_TIMEOUT {}",
                c.lock_timeout_ms.unwrap_or(2000).min(600_000)
            ));
            each.push(
                if read_uncommitted {
                    "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED"
                } else {
                    "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"
                }
                .to_owned(),
            );
        }
        Ok(Job {
            id: 0,
            conn,
            sql: sql.to_owned(),
            params,
            timeout_s,
            init,
            each,
            max_rows: MAX_ROWS,
            cut: false,
        })
    }

    /// Runs a scheduled query once and sends what it found.
    pub(super) fn run_once(&self, q: &Query, latest: &mut HashMap<String, Json>) -> Ran {
        let zone = &self.cfg.zone;
        let cursor_file = self.dir.join(cursor_file(&q.name));
        // One run of a cursor at a time: after a reload the old engine's run may still be
        // going (it stops between runs), and both read the same cursor and sent the same
        // rows. This one tries again soon ([`BUSY_RETRY`]).
        let _running = if q.kind == Kind::Cursor {
            match CursorRun::take(&cursor_file) {
                Some(g) => Some(g),
                None => return Ran::Busy,
            }
        } else {
            None
        };
        let cur = if q.kind == Kind::Cursor {
            match load_cursor(&cursor_file, q) {
                Ok(c) => c,
                Err(why) => {
                    self.failed(q, Fail::Error(why));
                    return Ran::Done;
                }
            }
        } else {
            Vec::new()
        };
        let params: Vec<Json> = q
            .params
            .iter()
            .map(|p| {
                let i = q.cursor.iter().position(|c| c == p).unwrap_or(0);
                cur.get(i).cloned().unwrap_or(Json::Null)
            })
            .collect();
        // When the read starts (the machine's clock): what a snapshot is as of.
        let observed = idn_link::wire::now_ms();
        let r = self
            .job(q, params)
            .and_then(|j| self.run.run(&q.connection, Lane::Scheduled, &j));
        let table = match r {
            Ok(t) => t,
            Err(f) => {
                self.failed(q, f);
                return Ran::Done;
            }
        };
        let rows = table.rows.len();
        // (Cut by the query's page or by the most rows taken at all.)
        let full = q.page_rows.is_some_and(|p| rows >= p) || rows >= MAX_ROWS;
        let mut warnings = table.warnings.clone();
        let mut page = objects(&table);
        // A cursor page cut by the query's own limit may end in the middle of a group: the
        // group holding the last row waits for the next run, with every row from its
        // first on, so the cursor stops before all of its rows. (The last group to first
        // appear was held instead: with groups interleaved the one cut was sent, and the
        // cursor passed the held one's rows for good.)
        if q.kind == Kind::Cursor && full && !q.group_by.is_empty() {
            let cut = page.last().map(|r| key_of(r, &q.group_by));
            match page
                .iter()
                .position(|r| Some(key_of(r, &q.group_by)) == cut)
            {
                Some(first) if first > 0 => page.truncate(first),
                _ => warnings.push(format!(
                    "one group runs through a page of {rows} rows; sent as it is"
                )),
            }
        }
        let items = group(page, &q.group_by, &q.lines);
        let mut sent_ok = true;
        match q.kind {
            Kind::Snapshot => {
                let set = format!("{:016x}", rand_u64());
                let parts = chunks(items, q.max_items(), q.max_bytes());
                let n = parts.len().max(1);
                if parts.is_empty() {
                    sent_ok &= self.emit(
                        q,
                        envelope(
                            q,
                            zone,
                            observed,
                            "snapshot",
                            vec![],
                            1,
                            1,
                            Some(&set),
                            &warnings,
                        ),
                    );
                }
                for (i, p) in parts.into_iter().enumerate() {
                    sent_ok &= self.emit(
                        q,
                        envelope(
                            q,
                            zone,
                            observed,
                            "snapshot",
                            p,
                            i + 1,
                            n,
                            Some(&set),
                            &warnings,
                        ),
                    );
                }
            }
            Kind::Latest => {
                let changed: Vec<Json> = items
                    .into_iter()
                    .filter(|it| {
                        let k = it
                            .as_object()
                            .map(|o| key_of(o, &q.key))
                            .unwrap_or_default();
                        if latest.get(&k) == Some(it) {
                            false
                        } else {
                            latest.insert(k, it.clone());
                            true
                        }
                    })
                    .collect();
                let parts = chunks(changed, q.max_items(), q.max_bytes());
                let n = parts.len();
                for (i, p) in parts.into_iter().enumerate() {
                    if !self.emit(
                        q,
                        envelope(q, zone, observed, "latest", p, i + 1, n, None, &warnings),
                    ) {
                        sent_ok = false;
                        // Not stored: resend everything next time.
                        latest.clear();
                        break;
                    }
                }
            }
            Kind::Cursor => {
                // (A group the page cut was held back above.)
                // After each chunk, a cursor no row still to come is at or before; after
                // the last, the furthest of all the rows sent ([`chunk_cursors`]).
                let parts = chunks(items, q.max_items(), q.max_bytes());
                let saves = chunk_cursors(&parts, q);
                let n = parts.len();
                for (i, (p, next)) in parts.into_iter().zip(saves).enumerate() {
                    if !self.emit(
                        q,
                        envelope(q, zone, observed, "delta", p, i + 1, n, None, &warnings),
                    ) {
                        sent_ok = false;
                        break;
                    }
                    // Advanced only once the chunk is stored in the outbox.
                    if let Some(next) = next
                        && let Err(e) = save_cursor(&cursor_file, q, &next)
                    {
                        idn_open_protocol::log::log(&format!("sql {}: the cursor: {e}", q.name));
                        sent_ok = false;
                        break;
                    }
                }
            }
            Kind::Request => {}
        }
        if sent_ok {
            let now = idn_link::wire::now_ms();
            self.set_state(
                q,
                QueryState {
                    state: "ok".into(),
                    error: warnings.first().cloned(),
                    last_run_ms: now,
                    last_ok_ms: now,
                    rows,
                },
            );
        } else {
            self.failed(q, Fail::Error("the outbox didn't take the result".into()));
        }
        if sent_ok && full && q.kind == Kind::Cursor {
            Ran::More
        } else {
            Ran::Done
        }
    }

    fn emit(&self, q: &Query, m: Json) -> bool {
        match self
            .out
            .send(&q.message, serde_json::to_vec(&m).unwrap_or_default())
        {
            Ok(_) => true,
            Err(e) => {
                idn_open_protocol::log::log(&format!("sql {}: not stored: {e}", q.name));
                false
            }
        }
    }

    fn failed(&self, q: &Query, f: Fail) {
        let mut st = self
            .states
            .lock_ok()
            .get(&q.name)
            .cloned()
            .unwrap_or_default();
        st.state = f.state().into();
        st.error = Some(f.to_string());
        st.last_run_ms = idn_link::wire::now_ms();
        self.set_state(q, st);
    }

    fn set_state(&self, q: &Query, st: QueryState) {
        let changed = {
            let mut s = self.states.lock_ok();
            let old = s.insert(q.name.clone(), st.clone());
            old.is_none_or(|o| o.state != st.state || o.error != st.error)
        };
        if changed {
            if st.state != "ok" {
                idn_open_protocol::log::log(&format!(
                    "sql {}: {}: {}",
                    q.name,
                    st.state,
                    st.error.as_deref().unwrap_or("")
                ));
            }
            self.report(&q.name, st);
        } else if self.figures_due(&q.name) {
            // The same state: its figures alone, no oftener than the settings say (a
            // query may run every second).
            let _ = self.out.send_values(&[Self::figures(&q.name, &st)]);
        }
    }

    /// Whether `name`'s figures may go now ([`SqlConfig::status_every`] since the last
    /// time), which is then now.
    fn figures_due(&self, name: &str) -> bool {
        let now = std::time::Instant::now();
        let mut r = self.reported.lock_ok();
        match r.get(name) {
            Some(at) if now.duration_since(*at) < self.cfg.status_every() => false,
            _ => {
                r.insert(name.to_owned(), now);
                true
            }
        }
    }

    /// `sql/<name>/run`: when the query last ran and last worked, and its rows then.
    fn figures(name: &str, st: &QueryState) -> Value {
        Value {
            name: format!("sql/{name}/run"),
            value: serde_json::json!({
                "last_run_ms": st.last_run_ms,
                "last_ok_ms": st.last_ok_ms,
                "rows": st.rows,
            }),
            time_ms: 0,
            quality: "good".into(),
        }
    }

    fn report(&self, name: &str, st: QueryState) {
        self.reported
            .lock_ok()
            .insert(name.to_owned(), std::time::Instant::now());
        let v = [
            Self::figures(name, &st),
            Value {
                name: format!("sql/{name}/state"),
                value: Json::String(st.state.clone()),
                time_ms: 0,
                quality: "good".into(),
            },
            Value {
                name: format!("sql/{name}/error"),
                value: st.error.map_or(Json::Null, Json::String),
                time_ms: 0,
                quality: "good".into(),
            },
        ];
        let _ = self.out.send_values(&v);
    }

    /// A request (`sql.query`: `{"query": name, "params": {…}}`): the answer's payload, or
    /// why not. An answer over the size limit goes as messages of the query's type (mode
    /// `answer`, with the request's id) and the answer says how many.
    pub fn request(&self, request_id: &str, body: &Json) -> Result<Json, Refusal> {
        let name = body
            .get("query")
            .and_then(|q| q.as_str())
            .ok_or("`query` names the query")?;
        let q = self
            .cfg
            .query
            .iter()
            .find(|q| q.name == name)
            .ok_or_else(|| Code::NotFound.why(format!("no query \"{name}\"")))?;
        if q.kind != Kind::Request {
            return Err(
                Code::BadRequest.why(format!("\"{name}\" runs on its schedule, not on request"))
            );
        }
        if let Some(why) = self.bad.get(name) {
            return Err(Code::Internal.why(why.clone()));
        }
        let given = body.get("params").cloned().unwrap_or(Json::Null);
        let mut params = Vec::new();
        for p in &q.params {
            let v = given
                .get(p)
                .cloned()
                .ok_or_else(|| format!("missing parameter \"{p}\""))?;
            if v.is_array() || v.is_object() {
                return Err(format!("parameter \"{p}\" must be a single value").into());
            }
            params.push(v);
        }
        let observed = idn_link::wire::now_ms();
        let r = self
            .job(q, params)
            .and_then(|j| self.run.run(&q.connection, Lane::Request, &j));
        let t = match r {
            Ok(t) => t,
            Err(f) => {
                self.failed(q, f.clone());
                return Err(f.code().why(format!("{}: {f}", f.state())));
            }
        };
        let rows = t.rows.len();
        let now = idn_link::wire::now_ms();
        self.set_state(
            q,
            QueryState {
                state: "ok".into(),
                error: None,
                last_run_ms: now,
                last_ok_ms: now,
                rows,
            },
        );
        let items = group(objects(&t), &q.group_by, &q.lines);
        let mut whole = envelope(
            q,
            &self.cfg.zone,
            observed,
            "answer",
            items,
            1,
            1,
            None,
            &t.warnings,
        );
        whole["request"] = Json::String(request_id.to_owned());
        if serde_json::to_vec(&whole).map_or(0, |v| v.len()) <= q.max_bytes() {
            return Ok(whole);
        }
        let items = match whole["items"].take() {
            Json::Array(a) => a,
            _ => Vec::new(),
        };
        let parts = chunks(items, q.max_items(), q.max_bytes());
        let n = parts.len();
        for (i, p) in parts.into_iter().enumerate() {
            let mut m = envelope(
                q,
                &self.cfg.zone,
                observed,
                "answer",
                p,
                i + 1,
                n,
                None,
                &t.warnings,
            );
            m["request"] = Json::String(request_id.to_owned());
            if !self.emit(q, m) {
                return Err(Code::Internal.why("the outbox didn't take the answer"));
            }
        }
        let mut head = envelope(
            q,
            &self.cfg.zone,
            observed,
            "answer",
            vec![],
            0,
            n,
            None,
            &t.warnings,
        );
        head["request"] = Json::String(request_id.to_owned());
        head["sent_as_messages"] = Json::from(n);
        Ok(head)
    }

    /// A read run once for its answer only (`sql.run`): nothing is sent as messages, no
    /// cursor moves, no query's state changes. Either the caller's own SQL
    /// (`{"connection", "sql", "params"?: […]}`), only on a connection whose settings
    /// allow it (`allow_run`), or a dry run of a query of the settings
    /// (`{"query", "params"?: {…}}`: a cursor query reads from where its cursor stands).
    /// `max_rows` (100; 1,000 at most) and `timeout_s` (30; 120 at most) bound it; rows
    /// past the limits are left out and the answer says `cut`. Guarded as every query is:
    /// one SELECT or WITH, rolled back, the connection's lock timeout, its own identity.
    /// At most the connection's `run_per_minute` a minute.
    pub fn run_now(&self, body: &Json) -> Result<Json, Refusal> {
        let max_rows = body
            .get("max_rows")
            .and_then(Json::as_u64)
            .unwrap_or(RUN_ROWS)
            .clamp(1, RUN_ROWS_MOST) as usize;
        let timeout_s = body
            .get("timeout_s")
            .and_then(Json::as_u64)
            .unwrap_or(30)
            .clamp(1, RUN_TIMEOUT_MOST);
        let scalar = |name: &str, v: &Json| {
            if v.is_array() || v.is_object() {
                Err(Refusal::from(format!(
                    "parameter {name} must be a single value"
                )))
            } else {
                Ok(v.clone())
            }
        };
        let mut said = serde_json::Map::new();
        let (connection, mut job) = if let Some(name) = body.get("query").and_then(Json::as_str) {
            if body.get("sql").is_some() {
                return Err("either `query` or `sql`, not both".into());
            }
            let q = self
                .cfg
                .query
                .iter()
                .find(|q| q.name == name)
                .ok_or_else(|| Code::NotFound.why(format!("no query \"{name}\"")))?;
            if let Some(why) = self.bad.get(name) {
                return Err(Code::Internal.why(why.clone()));
            }
            let params = if q.kind == Kind::Cursor {
                // Where its cursor stands; read, never written.
                let cur = load_cursor(&self.dir.join(cursor_file(&q.name)), q)
                    .map_err(|e| Code::Internal.why(e))?;
                said.insert("cursor".into(), Json::Array(cur.clone()));
                q.params
                    .iter()
                    .map(|p| {
                        let i = q.cursor.iter().position(|c| c == p).unwrap_or(0);
                        cur.get(i).cloned().unwrap_or(Json::Null)
                    })
                    .collect()
            } else {
                let given = body.get("params").cloned().unwrap_or(Json::Null);
                let mut params = Vec::new();
                for p in &q.params {
                    let v = given
                        .get(p)
                        .ok_or_else(|| format!("missing parameter \"{p}\""))?;
                    params.push(scalar(&format!("\"{p}\""), v)?);
                }
                params
            };
            said.insert("query".into(), Json::String(q.name.clone()));
            let job = self
                .job(q, params)
                .map_err(|f| f.code().why(f.to_string()))?;
            (q.connection.clone(), job)
        } else {
            let name = body
                .get("connection")
                .and_then(Json::as_str)
                .ok_or("`connection` names the connection (or `query` a query to try)")?;
            let c = self
                .connection(name)
                .ok_or_else(|| Code::NotFound.why(format!("no connection \"{name}\"")))?;
            if !c.allow_run {
                return Err(Code::NotAllowed.why(format!(
                    "connection \"{name}\" doesn't allow it (allow_run, in the machine's own file)"
                )));
            }
            let sql = body
                .get("sql")
                .and_then(Json::as_str)
                .ok_or("`sql` is the statement")?;
            if sql.len() > RUN_SQL_MOST {
                return Err(
                    Code::TooLarge.why(format!("the SQL is over {} KiB", RUN_SQL_MOST / 1024))
                );
            }
            read_only(sql, dialect_of(c))?;
            let mut params = Vec::new();
            for (i, v) in body
                .get("params")
                .and_then(Json::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                params.push(scalar(&(i + 1).to_string(), v)?);
            }
            let marks = placeholders(sql, dialect_of(c));
            if marks != params.len() {
                return Err(format!(
                    "the SQL has {marks} `?` but {} parameter(s) are given",
                    params.len()
                )
                .into());
            }
            let job = self
                .job_on(name, sql, false, timeout_s, params)
                .map_err(|f| f.code().why(f.to_string()))?;
            (name.to_owned(), job)
        };
        let per_minute = self
            .connection(&connection)
            .and_then(|c| c.run_per_minute)
            .unwrap_or(RUN_PER_MINUTE)
            .clamp(1, 60) as usize;
        if !run_turn(
            &self.dir,
            &connection,
            per_minute,
            std::time::Instant::now(),
        ) {
            return Err(Code::Busy.why(format!(
                "at most {per_minute} a minute on connection \"{connection}\" (run_per_minute)"
            )));
        }
        job.max_rows = max_rows;
        job.cut = true;
        job.timeout_s = timeout_s;
        let t0 = std::time::Instant::now();
        let mut t = self
            .run
            .run(&connection, Lane::Request, &job)
            .map_err(|f| f.code().why(format!("{}: {f}", f.state())))?;
        let ms = t0.elapsed().as_millis() as u64;
        // Within the answer's size: rows from the end left out.
        let mut cut = t.cut;
        let mut bytes: usize = 0;
        let mut keep = 0;
        for r in &t.rows {
            bytes += serde_json::to_vec(r).map_or(0, |v| v.len() + 1);
            if bytes > RUN_BYTES_MOST {
                cut = true;
                break;
            }
            keep += 1;
        }
        t.rows.truncate(keep);
        let columns: Vec<Json> = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| serde_json::json!({ "name": c, "type": t.types.get(i) }))
            .collect();
        said.insert("connection".into(), Json::String(connection));
        said.insert("columns".into(), Json::Array(columns));
        said.insert("row_count".into(), Json::from(t.rows.len()));
        said.insert(
            "rows".into(),
            Json::Array(t.rows.into_iter().map(Json::Array).collect()),
        );
        said.insert("cut".into(), Json::Bool(cut));
        said.insert("ms".into(), Json::from(ms));
        said.insert(
            "warnings".into(),
            Json::Array(t.warnings.into_iter().map(Json::String).collect()),
        );
        Ok(Json::Object(said))
    }
}

/// `sql.run`: rows answered when none are asked for, and the most.
const RUN_ROWS: u64 = 100;
const RUN_ROWS_MOST: u64 = 1000;
/// The longest it may take, seconds.
const RUN_TIMEOUT_MOST: u64 = 120;
/// The longest statement it takes, and the most its rows may weigh in the answer.
const RUN_SQL_MOST: usize = 64 * 1024;
const RUN_BYTES_MOST: usize = MIB;
/// How many a minute on a connection that doesn't say (`run_per_minute`).
const RUN_PER_MINUTE: u32 = 6;

/// Whether one more `sql.run` may start on `connection` at `now`: fewer than `per_minute`
/// started in the minute before. Counted per state folder and connection for the whole
/// process, so reloading the settings doesn't start the count again.
pub(super) fn run_turn(
    dir: &Path,
    connection: &str,
    per_minute: usize,
    now: std::time::Instant,
) -> bool {
    type Turns = BTreeMap<(PathBuf, String), std::collections::VecDeque<std::time::Instant>>;
    static TURNS: Mutex<Turns> = Mutex::new(BTreeMap::new());
    let mut all = TURNS.lock_ok();
    let turns = all
        .entry((dir.to_owned(), connection.to_owned()))
        .or_default();
    while turns
        .front()
        .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
    {
        turns.pop_front();
    }
    if turns.len() >= per_minute {
        return false;
    }
    turns.push_back(now);
    true
}
