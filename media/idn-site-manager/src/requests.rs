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
            // The status's JSON schema (refactor 4).
            ("GET", "/api/v1/status_schema") => {
                Response::json(crate::status::status_schema().to_string())
            }
            // Who is logged in in it, so the page offers what they may do (idn-site-manager.md §SM.3). (Also
            // the shared front's `GET /api/v1/state`, with `?after=VERSION`.)
            ("GET", "/api/v1/status") => Response::json(self.status_for(user, role).to_string())
                .with("Cache-Control", "no-store"),
            // Every machine, however it is connected (idn-site-manager.md §SM.7): the
            // status's `machines`, the same list as `GET /api/machines`.
            ("GET", "/api/v1/machines") => {
                Response::json(self.machines_json().to_string()).with("Cache-Control", "no-store")
            }
            // The matrix's meters (idn-routing.md §A.15): the levels of every machine
            // with transmitters, asked of each at once (0.4 s at most), `{"tx": {name:
            // [dB, …]}}` (a transmitter's name holds its machine's).
            ("GET", "/api/v1/levels") => Response::json(site_levels(&self.authority, &self.dir))
                .with("Cache-Control", "no-store"),
            // The routing matrix with the network's devices (crate::matrix), for any UI.
            ("GET", "/api/v1/matrix") => Response::json(
                crate::matrix::build(&self.authority.node_reports(), &self.ds_sources())
                    .to_string(),
            )
            .with("Cache-Control", "no-store"),
            // Each transmitter's receivers (idn-routing.md §A.16): who receives it, what,
            // and how; the matrix's `received_by`, by itself.
            ("GET", "/api/v1/audio_receivers") => Response::json(
                crate::matrix::receivers_of_outputs(&crate::matrix::build(
                    &self.authority.node_reports(),
                    &self.ds_sources(),
                ))
                .to_string(),
            )
            .with("Cache-Control", "no-store"),
            // Typed events (§N.41): the newest first (`?n=`, 100 by default, 500 at most), or
            // those after a number (`?after=&limit=`).
            ("GET", "/api/v1/events/recent") => self.get_recent_events(&r, role),
            // A machine's settings form (idn-site-manager.md §SM.5.1): the groups and keys, and a machine's values.
            ("GET", "/api/v1/settings_schema") => {
                Response::json(crate::settings::schema().to_string())
            }
            ("GET", "/api/v1/machine_settings") => self.get_machine_settings(&r),
            // The network's Dante-compatible devices as each machine's idn-aoip read them
            // (roadmap R.32 stage 1a, idn-aoip-controller.md K.1): read only.
            ("GET", "/api/v1/network-devices") => {
                Response::json(netaudio::devices_json(&self.authority.node_reports()).to_string())
                    .with("Cache-Control", "no-store")
            }
            // One device's settings as it says them now, its choices and the ops offered
            // for it (R.32 stage 2, idn-aoip-controller.md K.14): asked of a machine's Node.
            ("GET", "/api/v1/network-devices/settings") => self.get_network_device_settings(&r),
            // What waits for a person's answer (crate::waiting): machines asking to join,
            // programs asking for a key.
            ("GET", "/api/v1/waiting") if role < Some(users::Role::Admin) => {
                Response::json_err("403 Forbidden", "administrators only")
            }
            ("GET", "/api/v1/waiting") => {
                let link = self.link_side.lock_ok().clone();
                match crate::waiting::list(&self.authority, link.as_deref()) {
                    Ok(v) => Response::json(serde_json::Value::Array(v).to_string())
                        .with("Cache-Control", "no-store"),
                    Err(e) => Response::json_coded("500 Internal Server Error", &e),
                }
            }
            // The audit (idn-site-manager.md §SM.3.3): everyone logged in reads it
            // (`?after=&n=`, as `GET /api/audit`: crate::site_api::audit).
            ("GET", "/api/v1/audit") => self.get_audit(&r),
            ("GET", "/api/v1/users") if role < Some(users::Role::Admin) => {
                Response::json_err("403 Forbidden", "administrators only")
            }
            ("GET", "/api/v1/users") => match crate::site_api::users(&self.users) {
                Ok(v) => Response::json(serde_json::to_string(&v).unwrap_or_default()),
                Err(e) => e.lan(),
            },
            // Crash reports and logs (idn-node.md §N.16).
            ("GET", "/api/v1/reports") => Response::json(self.reports().to_string()),
            ("GET", "/api/v1/report") | ("GET", "/api/v1/logfile") => self.get_report_file(&r),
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
            // What a destination holds, as last listed (`POST` lists it; §SM.8.2), asked
            // again while the list is made: a read, so not in the audit each time.
            ("GET", "/api/v1/restore/sources") if role < Some(users::Role::Admin) => {
                Response::json_err("403 Forbidden", "administrators only")
            }
            ("GET", "/api/v1/restore/sources") => {
                Response::json(self.restore_sources_state().to_string())
            }
            // Settings to machines, and templates (idn-site-manager.md §SM.5.1).
            // Releases and updates (idn-site-manager.md §SM.9).
            ("POST", "/api/v1/release/piece") => {
                let offset = r.param("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                match self.updates.upload_piece(offset, &r.body) {
                    Ok(()) => ok(),
                    Err(e) => Response::json_coded("400 Bad Request", &e.into()),
                }
            }
            // Administrators', as the users are: who holds which program's key, for what.
            ("GET", "/api/v1/api_keys") if role < Some(users::Role::Admin) => {
                Response::json_err("403 Forbidden", "administrators only")
            }
            // (The link's own key first, when there is one: every key, in one list.)
            ("GET", "/api/v1/api_keys") => {
                let list: Vec<serde_json::Value> = self
                    .link_key_entry()
                    .into_iter()
                    .chain(self.api_keys())
                    .collect();
                Response::json(serde_json::Value::Array(list).to_string())
            }
            ("POST", "/api/v1/logout") => {
                self.sessions.end(r.cookie(idn_web::guard::SITE.session()));
                ok()
            }
            _ => Response::json_err("404 Not Found", "not found"),
        }
    }

    /// `GET /release/PRODUCT/VERSION/PLATFORM` (`rest`): a piece of an update's package.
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
            r.param("token").unwrap_or(""),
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
                "password_set": self.password().is_some(),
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
        let found = self.logins.check_as(r.peer, &name, || {
            web::PasswordChecks::shared()
                .run_blocking(|| self.users.verify(&name, &pw, self.password().as_deref()))
        });
        match found {
            Err(web::LoginRefused::TooMany) => {
                Response::json_err("429 Too Many Requests", "too many tries; wait a minute")
            }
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
    fn get_recent_events(&self, r: &Request, role: Option<users::Role>) -> Response {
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
    fn get_machine_settings(&self, r: &Request) -> Response {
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
    fn get_network_device_settings(&self, r: &Request) -> Response {
        let p = |k: &str| r.param(k).unwrap_or_default().to_owned();
        match netaudio::settings_read(&self.authority, &p("device"), &p("machine")) {
            Ok(v) => Response::json(v.to_string()).with("Cache-Control", "no-store"),
            Err(e) => Response::json_coded("400 Bad Request", &e),
        }
    }

    /// `GET /api/v1/audit`: the audit's lines.
    fn get_audit(&self, r: &Request) -> Response {
        let after = r.param("after").and_then(|v| v.parse().ok()).unwrap_or(0);
        let n = r.param("n").and_then(|v| v.parse().ok());
        let lines = crate::site_api::audit(&self.users, after, n);
        Response::json(serde_json::Value::Array(lines).to_string())
            .with("Cache-Control", "no-store")
    }

    /// `GET /api/v1/report` and `GET /api/v1/logfile`: a crash report or a log file, as
    /// text (`?download`: as a file).
    fn get_report_file(&self, r: &Request) -> Response {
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

/// The matrix's levels from every machine with transmitters (`{"tx": …}`), asked of each
/// at once (0.4 s at most). One answer serves every page for 200 ms (two pages open asked
/// every machine twice as often), and a machine that didn't answer in time is left out
/// for 5 s (its asks piled up, a thread each). `dir`: the Site Manager's folder, whose
/// answer this is (two Site Managers in one process never serve each other's).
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
    let ask = |a: &Authority, fp: &str| {
        let t0 = Instant::now();
        let r = a.node_levels(fp, Duration::from_millis(400));
        (r, t0.elapsed())
    };
    // The last machine asked on this thread, the others each on one of its own meanwhile
    // (one thread fewer every 200 ms; none for a site of one).
    let mine = fps.pop();
    let asks: Vec<_> = fps
        .into_iter()
        .map(|fp| {
            let a = a.clone();
            // (How long it took measured in its own thread: joined after a slow one, a
            // quick failure was taken for slow too.)
            let h = std::thread::spawn({
                let fp = fp.clone();
                move || ask(&a, fp.as_str())
            });
            (fp, h)
        })
        .collect();
    let here = mine.map(|fp| {
        let r = ask(a, fp.as_str());
        (fp, r)
    });
    let mut tx = serde_json::Map::new();
    let answers = asks
        .into_iter()
        .map(|(fp, h)| (fp, h.join()))
        .chain(here.map(|(fp, r)| (fp, Ok(r))));
    for (fp, answer) in answers {
        match answer {
            Ok((Ok(l), _)) => {
                if let serde_json::Value::Object(m) =
                    idn_open_protocol::node::meters::levels_json(&l)
                {
                    tx.extend(m);
                }
            }
            Ok((Err(_), took)) if took >= Duration::from_millis(400) => {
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
