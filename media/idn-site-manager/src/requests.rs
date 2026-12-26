//! The panel's requests: who sent them and what they may do (N4, idn-site-manager.md §SM.3), each answered,
//! and the changes it sends.

use super::*;

/// A backup's or a restore's body as its role check and audit line take it: its fields,
/// but a restore's base64 `data` passed over unread (up to ~700 MB: parsed whole, a second
/// copy of it was held beside the request's while the restore ran).
fn audited_body(b: &[u8]) -> serde_json::Value {
    #[derive(serde::Deserialize)]
    struct Light {
        #[serde(default, rename = "data")]
        _data: Option<serde::de::IgnoredAny>,
        #[serde(flatten)]
        rest: serde_json::Map<String, serde_json::Value>,
    }
    serde_json::from_slice::<Light>(b)
        .map(|l| serde_json::Value::Object(l.rest))
        .unwrap_or_default()
}

/// The JSON body `b` as a `T` (none sent: its default); an error says what is wrong with it,
/// as the shared front does for a command's.
pub(crate) fn json_body<'a, T: serde::Deserialize<'a> + Default>(b: &'a [u8]) -> Result<T, String> {
    if b.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(b).map_err(|e| format!("bad JSON: {e}"))
}

impl State {
    /// A request the shared front leaves to the Site Manager (`crate::front`), for `user`
    /// (a session's, or a host's typed call): a change's role checked
    /// ([`State::may_run`]), then [`respond`](Self::respond); a backup and a restore
    /// written to the audit as theirs (logging in writes its own line; logging out and a
    /// release's pieces aren't changes).
    pub(super) fn answer_as(&self, r: Request, user: Option<String>) -> Response {
        // The role now (a user removed or changed since logging in has it at once).
        let role = user.as_deref().and_then(|u| self.users.role(u));
        let user = user.filter(|_| role.is_some()).unwrap_or_default();
        let change = role.is_some()
            && r.method == "POST"
            && r.path.starts_with("/api/v1/")
            && r.path != "/api/v1/login";
        let audited = change && matches!(r.path.as_str(), "/api/v1/backup" | "/api/v1/restore");
        let cmd = action_of(&r.path).to_owned();
        // (Parsed only where audited: not every POST before the session is looked at.)
        let body: serde_json::Value = if audited {
            audited_body(&r.body)
        } else {
            serde_json::Value::Null
        };
        let peer = r.peer.to_string();
        let client: String = r
            .header("x-idn-client")
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        if change && let Err(why) = self.may_run(&user, &cmd, &body) {
            if audited {
                self.users.audit(&user, &peer, &cmd, &body, Some(&why));
            }
            return Response::json_err("403 Forbidden", &why);
        }
        let resp = self.respond(r, &user, role);
        if change {
            self.status_changed();
        }
        if audited {
            self.audit_answer(&user, (&peer, &client), &cmd, &body, &resp);
        }
        resp
    }

    /// Crash reports and logs (§N.16): `GET /api/v1/reports` and the push channel's
    /// `reports`. (The machines' alerts are events, `crate::journal`.)
    pub(super) fn reports(&self) -> serde_json::Value {
        let a = &self.authority;
        let unix = |t: std::time::SystemTime| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        };
        let crashes: Vec<serde_json::Value> = a
                .crash_reports()
                .into_iter()
                .map(|(fp, name, size, at)| serde_json::json!({"fingerprint": fp, "app": crash_app(&name), "name": name, "size": size, "at": unix(at)}))
                .collect();
        let logs: Vec<serde_json::Value> = a
                .log_snapshots()
                .into_iter()
                .map(|(fp, snap, files)| serde_json::json!({"fingerprint": fp, "snapshot": snap,
                    "files": files.into_iter().map(|(f, s)| serde_json::json!({"file": f, "size": s})).collect::<Vec<_>>()}))
                .collect();
        serde_json::json!({"crashes": crashes, "logs": logs})
    }

    pub(super) fn respond(&self, r: Request, user: &str, role: Option<users::Role>) -> Response {
        let logged_in = role.is_some();
        // A machine fetching its update's package (idn-site-manager.md §SM.9): the token is the key.
        if r.method == "GET"
            && let Some(rest) = r.path.strip_prefix("/release/")
        {
            return self.get_release_piece(&r, rest);
        }
        // The site's metrics for a collector (N5): with the token, not a login.
        if r.method == "GET" && r.path == "/metrics" {
            return self.get_metrics(&r);
        }
        match (r.method.as_str(), r.path.as_str()) {
            // The typed commands' JSON schema (POST /api/v1/<path> bodies).
            ("GET", "/api/v1/schema") => Response::json(crate::typed::schema().to_string()),
            // No UI of its own (the UI is the client's): what this is, for a person
            // or a program that opens the address.
            ("GET", "/") => self.get_about(logged_in),
            // The site CA certificate (PEM), what clients pin for the machines' network
            // ports (extensions §E.10.11). Public: compare its fingerprint with
            // `site.ca` in the status.
            ("GET", "/api/v1/site_ca") => Response::ok(
                "application/x-pem-file",
                self.authority.ca_pem().into_bytes(),
            ),
            ("POST", "/api/v1/login") => self.post_login(&r),
            // Where phones find Voice (§SM.12): its addresses as this request reached the
            // Site Manager, its latency mode and talkback channels. Any signed-in user, or
            // a valid token for Voice itself (`app:voice`: a phone refreshing it).
            ("GET", "/api/v1/voice")
                if logged_in
                    || web::bearer(&r).is_some_and(|t| {
                        crate::voice::voice_token_ok(&self.authority, &self.users, t)
                    }) =>
            {
                let found = self.voice.lock_ok().clone();
                Response::json(
                    crate::voice::info(found.as_ref(), r.header("host"), None).to_string(),
                )
                .with("Cache-Control", "no-store")
            }
            (_, p) if p.starts_with("/api/") && !logged_in => {
                Response::json_err("401 Unauthorized", "not logged in")
            }
            ("GET", p) if crate::ops::read_named(p).is_some() => self.read(p, &r, user, role),
            ("POST", _) if r.change_refused(idn_web::guard::SITE.header).is_some() => {
                Response::json_err(
                    "403 Forbidden",
                    &r.change_refused(idn_web::guard::SITE.header)
                        .unwrap_or_default(),
                )
            }
            // A backup of the site (idn-site-manager.md §SM.8): the file itself.
            ("POST", "/api/v1/backup") => self.post_backup(&r),
            // A restore (idn-site-manager.md §SM.8): into a Site Manager with no machines yet; it takes effect
            // at the next start.
            // The machine this Site Manager runs on doesn't count: it is given a
            // certificate from the restored keys at the start.
            ("POST", "/api/v1/restore") => self.post_restore(&r),
            // A release, in pieces (idn-site-manager.md §SM.9).
            ("POST", "/api/v1/release/piece") => {
                let offset = r.param("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                match self.updates.upload_piece(offset, &r.body) {
                    Ok(()) => ok(),
                    Err(e) => Response::json_coded("400 Bad Request", &e.into()),
                }
            }
            ("POST", "/api/v1/logout") => {
                self.sessions.end(r.cookie(idn_web::guard::SITE.session()));
                ok()
            }
            _ => Response::json_err("404 Not Found", "not found"),
        }
    }

    /// A read of the operation table (`crate::ops`) at `path`, for a signed-in user of
    /// `role`.
    fn read(&self, path: &str, r: &Request, user: &str, role: Option<users::Role>) -> Response {
        let Some(read) = crate::ops::read_named(path) else {
            return Response::json_err("404 Not Found", "not found");
        };
        if role < Some(read.needs) {
            return Response::json_err("403 Forbidden", "administrators only");
        }
        (read.run)(
            self,
            &crate::ops::Reader {
                request: r,
                user,
                role,
            },
        )
    }

    /// `GET /release/PRODUCT/VERSION/PLATFORM?offset&len` (`rest`): a piece of an update's
    /// package, for the update's token (`Authorization: Bearer`, never in the address).
    fn get_release_piece(&self, r: &Request, rest: &str) -> Response {
        // `/release/PRODUCT/VERSION/PLATFORM`.
        let mut parts = rest.splitn(3, '/');
        let (product, version, platform) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let num = |k: &str| r.param(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        match self.updates.piece(
            product,
            version,
            platform,
            num("offset"),
            num("len") as usize,
            web::bearer(r).unwrap_or(""),
        ) {
            Ok(b) => Response::ok("application/octet-stream", b),
            Err(status) => Response::json_err(status, "no"),
        }
    }

    /// `GET /metrics`: the site's metrics, for the metrics token only.
    fn get_metrics(&self, r: &Request) -> Response {
        let given = web::bearer(r).unwrap_or("");
        let want = std::fs::read_to_string(self.dir.join(METRICS_TOKEN)).unwrap_or_default();
        let got = idn_open_protocol::hash::sha256_hex(given.as_bytes());
        // Compared whole, not stopping at the first difference; none set opens nothing.
        let same =
            idn_open_protocol::trust::proto::same_secret(got.as_bytes(), want.trim().as_bytes());
        if given.is_empty() || !same {
            Response::json_err("401 Unauthorized", "a metrics token is needed")
        } else {
            Response::ok(
                "text/plain; version=0.0.4; charset=utf-8",
                self.watch.metrics(&self.authority),
            )
        }
    }

    /// `GET /`: what this is.
    fn get_about(&self, logged_in: bool) -> Response {
        Response::json(
            serde_json::json!({
                "service": "IDN Site Manager",
                "api": "/api/v1/",
                "events": "/api/v1/events",
                // (One that can't be read now is there all the same.)
                "password_set": !matches!(crate::read_site_password_hash(&self.dir), Ok(None)),
                "logged_in": logged_in,
            })
            .to_string(),
        )
    }

    /// `POST /api/v1/login`: a session for a right name and password.
    fn post_login(&self, r: &Request) -> Response {
        if let Some(why) = r.change_refused(idn_web::guard::SITE.header) {
            return Response::json_err("403 Forbidden", &why);
        }
        let pw = field(&r.body, "password").unwrap_or_default();
        let name = field(&r.body, "user").unwrap_or_default();
        let peer = r.peer.to_string();
        let who = serde_json::json!({ "user": name.trim() });
        // The check and the count in one step (overlapping tries all
        // slipped under the limit when counted after the slow password check).
        // Per address and per name (an address that logged in as the name lately:
        // its own limit only), as Voice's logins and the MQTT broker's count.
        // (Argon2: a few at once, so logins sent
        // together can't take the memory.)
        let found = self
            .logins
            .check_in_turn(r.peer, Some(&name), &self.checks, || {
                self.users
                    .check_login(&name, &pw, || crate::read_site_password_hash(&self.dir))
            });
        match found {
            Err(web::LoginRefused::TooMany) => {
                Response::json_err("429 Too Many Requests", "too many tries; wait a minute")
            }
            Err(web::LoginRefused::Busy) => Response::login_busy(),
            Ok((name, role)) => {
                let sid = self.sessions.create_for(&name);
                self.log(&format!(
                    "panel: {name} ({}) logged in from {peer}",
                    role.as_str()
                ));
                self.users.audit(&name, &peer, "login", &who, None);
                ok().with(
                    "Set-Cookie",
                    &self
                        .sessions
                        .cookie(idn_web::guard::SITE.session(), &sid, true),
                )
            }
            Err(web::LoginRefused::Wrong) => {
                self.log(&format!("panel: wrong password from {peer}"));
                self.users
                    .audit("", &peer, "login", &who, Some("wrong name or password"));
                Response::json_refused("403 Forbidden", Code::NotSignedIn, "wrong name or password")
            }
        }
    }

    /// `GET /api/v1/events/recent`: the `n` newest typed events, newest first; with
    /// `after`, those after that number instead, oldest first, `limit` at most.
    pub(super) fn get_recent_events(&self, r: &Request, role: Option<users::Role>) -> Response {
        let most = |k: &str| {
            r.param(k)
                .and_then(|v| v.parse().ok())
                .unwrap_or(100usize)
                .min(500)
        };
        let mut list = match r.param("after").map(str::parse::<u64>) {
            None => self.watch.events.newest(most("n")),
            Some(Ok(after)) => match self.watch.events.after(after, most("limit")) {
                Ok(list) => list,
                Err(e) => {
                    return Response::json_coded("500 Internal Server Error", &e.into());
                }
            },
            Some(Err(_)) => {
                return Response::json_err("400 Bad Request", "after: an event's number");
            }
        };
        // A request's payload only to an operator (§SM.3.2).
        if !role.is_some_and(|r| r >= users::Role::Operator) {
            list.iter_mut().for_each(crate::journal::without_payload);
        }
        Response::json(serde_json::Value::Array(list).to_string()).with("Cache-Control", "no-store")
    }

    /// `GET /api/v1/machine_settings`: a machine's values.
    pub(super) fn get_machine_settings(&self, r: &Request) -> Response {
        // Its report on the trust connection, else asked over the link.
        let fp = r.param("fingerprint").unwrap_or_default();
        match self
            .authority
            .node_report_now(fp, crate::settings::REPORT_OVER_LINK_WAIT)
        {
            Ok(n) => Response::json(
                serde_json::Value::Object(crate::settings::values_of(&n.report)).to_string(),
            )
            .with("Cache-Control", "no-store"),
            Err(e) if e.kind() == std::io::ErrorKind::NotConnected => {
                Response::json_coded("404 Not Found", &e.into())
            }
            Err(e) => Response::json_coded("502 Bad Gateway", &e.into()),
        }
    }

    /// `GET /api/v1/network-devices/settings`: one network device's settings.
    pub(super) fn get_network_device_settings(&self, r: &Request) -> Response {
        let p = |k: &str| r.param(k).unwrap_or_default().to_owned();
        match netaudio::settings_read(&self.authority, &p("device"), &p("machine")) {
            Ok(v) => Response::json(v.to_string()).with("Cache-Control", "no-store"),
            Err(e) => Response::json_coded("400 Bad Request", &e),
        }
    }

    /// `GET /api/v1/audit`: the audit's lines.
    pub(super) fn get_audit(&self, r: &Request) -> Response {
        let after = r.param("after").and_then(|v| v.parse().ok()).unwrap_or(0);
        let n = r.param("n").and_then(|v| v.parse().ok());
        let lines = crate::site_api::audit(&self.users, after, n);
        Response::json(serde_json::Value::Array(lines).to_string())
            .with("Cache-Control", "no-store")
    }

    /// `GET /api/v1/report` and `GET /api/v1/logfile`: a crash report or a log file, as
    /// text (`?download`: as a file).
    pub(super) fn get_report_file(&self, r: &Request) -> Response {
        let p = |k: &str| r.param(k).unwrap_or_default().to_owned();
        let (text, name) = if r.path == "/api/v1/report" {
            (
                self.authority.crash_report(&p("fingerprint"), &p("name")),
                p("name"),
            )
        } else {
            (
                self.authority
                    .log_file(&p("fingerprint"), &p("snapshot"), &p("file")),
                format!("{}-{}", p("snapshot"), p("file")),
            )
        };
        match text {
            Ok(t) => {
                let resp = Response::ok("text/plain; charset=utf-8", t);
                if r.param("download").is_some() {
                    resp.with(
                        "Content-Disposition",
                        &format!(
                            "attachment; filename=\"{}\"",
                            name.replace(['"', '\\'], "_")
                        ),
                    )
                } else {
                    resp
                }
            }
            Err(e) => Response::json_coded("404 Not Found", &e.into()),
        }
    }

    /// `POST /api/v1/backup`: a backup of the site, as a file.
    fn post_backup(&self, r: &Request) -> Response {
        if let Err(e) = json_body::<serde_json::Value>(&r.body) {
            return Response::json_err("400 Bad Request", &e);
        }
        let pass = field(&r.body, "passphrase").unwrap_or_default();
        match crate::backups::make(&self.dir, &backup_skip(), &pass) {
            Ok(b) => {
                self.log(&format!("panel: backup downloaded from {}", r.peer));
                let t = idn_open_protocol::localtime::now();
                let name = format!(
                    "site-backup-{}-{:04}{:02}{:02}.idnsite",
                    idn_open_protocol::discovery::hostname().to_lowercase(),
                    t.year,
                    t.month,
                    t.day
                );
                Response::ok("application/octet-stream", b).with(
                    "Content-Disposition",
                    &format!("attachment; filename=\"{name}\""),
                )
            }
            Err(e) => Response::json_coded("400 Bad Request", &e.into()),
        }
    }

    /// `POST /api/v1/restore`: a backup staged, put in place at the next start.
    fn post_restore(&self, r: &Request) -> Response {
        if let Err(e) = crate::backups::only_on_redb(&self.dir, "restore") {
            return Response::json_coded("400 Bad Request", &e.into());
        }
        if crate::backups::machines_joined(&self.authority, &self.dir) {
            return Response::json_err("409 Conflict", crate::backups::MACHINES_JOINED);
        }
        // The body read once, its base64 borrowed from it rather than copied (up to
        // ~700 MB): `field` would parse it whole for each field, then copy it.
        #[derive(serde::Deserialize, Default)]
        struct Restore<'a> {
            #[serde(default)]
            passphrase: serde_json::Value,
            #[serde(default, borrow)]
            data: std::borrow::Cow<'a, str>,
            /// The backup's API keys stay as they were (else they are switched
            /// off when the restore is put in place, §SM.8).
            #[serde(default)]
            keep_api_keys: bool,
            /// The backup's login tokens stay as they were (else every person's
            /// are switched off when the restore is put in place, §SM.8).
            #[serde(default)]
            keep_login_tokens: bool,
        }
        let body: Restore = match json_body(&r.body) {
            Ok(b) => b,
            Err(e) => return Response::json_err("400 Bad Request", &e),
        };
        let pass = match &body.passphrase {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        let r2 = idn_common::text::unbase64_r(body.data.trim())
            .map_err(|_| idn_common::err::invalid_input("the file didn't arrive whole"))
            .and_then(|b| {
                crate::backups::stage(
                    &self.dir,
                    &b,
                    &pass,
                    body.keep_api_keys,
                    body.keep_login_tokens,
                )
            });
        match r2 {
            Ok(m) => {
                self.log(&format!(
                    "panel: a backup of {} staged; restart the Site Manager to finish",
                    m.created
                ));
                Response::json(
                    serde_json::json!({"ok": true, "created": m.created, "files": m.files.len()})
                        .to_string(),
                )
            }
            Err(e) => Response::json_coded("400 Bad Request", &e.into()),
        }
    }
}

/// The program a crash report is of, from its name `crash-<app>-<date>-<time>-<pid>.txt`
/// (a program's name has hyphens itself); the name without `crash-` when it isn't so.
fn crash_app(name: &str) -> String {
    let rest = name.strip_prefix("crash-").unwrap_or(name);
    let digits = |s: &str, n: Option<usize>| {
        !s.is_empty() && n.is_none_or(|n| s.len() == n) && s.bytes().all(|b| b.is_ascii_digit())
    };
    if let Some(stem) = rest.strip_suffix(".txt") {
        let parts: Vec<&str> = stem.rsplitn(4, '-').collect();
        if let [pid, time, date, app] = parts[..]
            && digits(pid, None)
            && digits(time, Some(6))
            && digits(date, Some(8))
        {
            return app.to_owned();
        }
    }
    rest.to_owned()
}

/// How long the matrix's levels are waited for, all machines together.
const LEVELS_WAIT: Duration = Duration::from_millis(400);

/// Threads that ask machines for their levels, shared by the Site Managers in this process:
/// made as they are needed, at most [`Askers::MOST`], and ended [`Askers::IDLE`] after their
/// last work. (Each machine had a new thread for each reading, several a second while
/// someone looked.)
struct Askers {
    state: Mutex<Asking>,
    work: std::sync::Condvar,
}

/// What an [`Askers`] has to do, and its threads: all, and those waiting for work.
struct Asking {
    jobs: VecDeque<Box<dyn FnOnce() + Send>>,
    threads: usize,
    waiting: usize,
}

impl Askers {
    const MOST: usize = 32;
    const IDLE: Duration = Duration::from_secs(10);

    const fn new() -> Askers {
        Askers {
            state: Mutex::new(Asking {
                jobs: VecDeque::new(),
                threads: 0,
                waiting: 0,
            }),
            work: std::sync::Condvar::new(),
        }
    }

    /// `job` run by one of the threads, as soon as one is free.
    fn run(&'static self, job: Box<dyn FnOnce() + Send>) {
        let mut s = self.state.lock_ok();
        s.jobs.push_back(job);
        if s.waiting < s.jobs.len() && s.threads < Askers::MOST {
            // (One that can't start: the others do its work; with none, the job waits for
            // the next that can, its asker not beyond its own time.)
            let started = std::thread::Builder::new()
                .name("idn-site-levels".into())
                .spawn(move || self.serve());
            s.threads += usize::from(started.is_ok());
        }
        drop(s);
        self.work.notify_one();
    }

    /// A thread's life: jobs as they come, until none came for [`Askers::IDLE`].
    fn serve(&self) {
        use idn_common::sync::CondvarOk as _;
        let mut s = self.state.lock_ok();
        loop {
            if let Some(job) = s.jobs.pop_front() {
                drop(s);
                // (A job that panics doesn't take the thread out of the count.)
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                s = self.state.lock_ok();
                continue;
            }
            s.waiting += 1;
            let (g, late) = self.work.wait_timeout_ok(s, Askers::IDLE);
            s = g;
            s.waiting -= 1;
            if late && s.jobs.is_empty() {
                s.threads -= 1;
                return;
            }
        }
    }
}

/// The matrix's levels from every machine with transmitters (`{"tx": …}`), asked of each
/// at once ([`Askers`]; [`LEVELS_WAIT`] at most). One answer serves every page for 200 ms
/// (two pages open asked every machine twice as often), and a machine that didn't answer
/// in time is left out for 5 s. `dir`: the Site Manager's folder, whose answer this is (two
/// Site Managers in one process never serve each other's).
pub(super) fn site_levels(a: &Authority, dir: &std::path::Path) -> String {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;
    type Last = Arc<Mutex<Option<(Instant, String)>>>;
    static LAST: Mutex<Option<HashMap<std::path::PathBuf, Last>>> = Mutex::new(None);
    static SLOW: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
    let last = LAST
        .lock_ok()
        .get_or_insert_with(HashMap::new)
        .entry(dir.to_owned())
        .or_default()
        .clone();
    // (Held while asking: a second page's request waits and takes the same answer; another
    // Site Manager's doesn't wait for it.)
    let mut last = last.lock_ok();
    if let Some((at, body)) = last.as_ref()
        && at.elapsed() < Duration::from_millis(200)
    {
        return body.clone();
    }
    let skip: Vec<String> = {
        let mut slow = SLOW.lock_ok();
        let slow = slow.get_or_insert_with(HashMap::new);
        slow.retain(|_, t| t.elapsed() < Duration::from_secs(5));
        slow.keys().cloned().collect()
    };
    let mut fps: Vec<String> = a
        .node_reports()
        .into_iter()
        .filter(|r| {
            r.report.attr("levels") == Some("1")
                && r.report.children_named("audio_tx").next().is_some()
        })
        .map(|r| r.fingerprint)
        .filter(|fp| !skip.contains(fp))
        .collect();
    // Each asked within what is left of the wait (`None`: its turn came too late, nothing
    // said of the machine), and whether it was slow.
    let until = Instant::now() + LEVELS_WAIT;
    let ask = move |a: &Authority, fp: &str| {
        let t0 = Instant::now();
        let left = until.saturating_duration_since(t0);
        (!left.is_zero()).then(|| {
            let r = a.node_levels(fp, left);
            // (Slow: no answer in the whole wait, or nearly. Not one asked late in it: it may
            // only be a little slower.)
            (r, left >= LEVELS_WAIT / 2 && t0.elapsed() >= left)
        })
    };
    static ASKERS: Askers = Askers::new();
    // The last machine asked on this thread, the others by the askers meanwhile (none for a
    // site of one).
    let mine = fps.pop();
    let (told, answers) = std::sync::mpsc::channel();
    for fp in fps {
        let (a, told) = (a.clone(), told.clone());
        ASKERS.run(Box::new(move || {
            let r = ask(&a, &fp);
            let _ = told.send((fp, r));
        }));
    }
    if let Some(fp) = mine {
        let r = ask(a, &fp);
        let _ = told.send((fp, r));
    }
    drop(told);
    let mut tx = serde_json::Map::new();
    // (Every asker answers by the end of the wait, give or take; the moment more is for one
    // that is late to say so.)
    let end = until + Duration::from_millis(100);
    while let Ok((fp, answer)) = answers.recv_timeout(end.saturating_duration_since(Instant::now()))
    {
        match answer {
            Some((Ok(l), _)) => {
                if let serde_json::Value::Object(m) =
                    idn_open_protocol::node::meters::levels_json(&l)
                {
                    tx.extend(m);
                }
            }
            Some((Err(_), true)) => {
                SLOW.lock_ok()
                    .get_or_insert_with(HashMap::new)
                    .insert(fp, Instant::now());
            }
            _ => {}
        }
    }
    let body = serde_json::json!({ "tx": tx }).to_string();
    *last = Some((Instant::now(), body.clone()));
    body
}

/// A request's name in the audit: the command's, as the shared front writes it (`route`,
/// not `/api/v1/route`).
pub(super) fn action_of(path: &str) -> &str {
    path.strip_prefix("/api/v1/").unwrap_or(path)
}

#[cfg(test)]
mod tests {
    /// The askers run every job, several at once, on no more threads than they may have;
    /// one that panics costs none.
    #[test]
    fn the_askers_do_every_job_on_a_few_threads() {
        use super::Askers;
        use idn_common::sync::LockOk as _;
        use std::time::Duration;
        static POOL: Askers = Askers::new();
        let (told, heard) = std::sync::mpsc::channel();
        for i in 0..Askers::MOST * 4 {
            let told = told.clone();
            POOL.run(Box::new(move || {
                std::thread::sleep(Duration::from_millis(5));
                if i % 10 == 0 {
                    panic!("a job's own (this test's)");
                }
                told.send(i).unwrap();
            }));
            assert!(POOL.state.lock_ok().threads <= Askers::MOST);
        }
        drop(told);
        let mut got = Vec::new();
        while let Ok(i) = heard.recv_timeout(Duration::from_secs(30)) {
            got.push(i);
        }
        got.sort();
        let want: Vec<usize> = (0..Askers::MOST * 4).filter(|i| i % 10 != 0).collect();
        assert_eq!(got, want);
        // The same threads take the next job.
        let before = POOL.state.lock_ok().threads;
        assert!((1..=Askers::MOST).contains(&before));
        let (told, heard) = std::sync::mpsc::channel();
        POOL.run(Box::new(move || told.send(()).unwrap()));
        heard.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(POOL.state.lock_ok().threads <= Askers::MOST);
    }

    #[test]
    fn a_crash_reports_program() {
        for (name, app) in [
            ("crash-idn-node-20261117-140501-4242.txt", "idn-node"),
            (
                "crash-idn-site-manager-20261117-140501-1.txt",
                "idn-site-manager",
            ),
            ("crash-odd.txt", "odd.txt"),
            ("crash-x-2026-140501-1.txt", "x-2026-140501-1.txt"),
        ] {
            assert_eq!(super::crash_app(name), app, "{name}");
        }
    }

    /// A body that isn't JSON is refused as that, not taken for an empty one.
    #[test]
    fn a_body_that_isnt_json_is_refused() {
        use serde_json::Value;
        assert_eq!(super::json_body::<Value>(b""), Ok(Value::Null));
        assert_eq!(super::json_body::<Value>(b"{}"), Ok(serde_json::json!({})));
        for b in [&b"passphrase=x"[..], b"{\"passphrase\": \"x\""] {
            let e = super::json_body::<Value>(b).unwrap_err();
            assert!(e.starts_with("bad JSON: "), "{e}");
        }
    }

    /// A restore's audit takes its fields, not a copy of its backup's data.
    #[test]
    fn a_restores_data_is_not_parsed_for_its_audit() {
        let b = super::audited_body(
            br#"{"passphrase": "long enough", "data": "QUJDRA==", "keep_api_keys": true}"#,
        );
        assert!(b.get("data").is_none(), "{b}");
        assert_eq!(b["keep_api_keys"], true);
        assert_eq!(b["passphrase"], "long enough");
        assert!(super::audited_body(b"not json").is_null());
    }
}
