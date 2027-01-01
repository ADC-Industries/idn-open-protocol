//! `idn data`: IDN Data as a program (spec/extensions/idn-data.md, roadmap R.22): data
//! feeds as text-only sources and video downloads, with an HTTP/JSON API on this machine
//! (no UI of its own: the UI is the client's). The IDN Node runs it as a service
//! (`data.on`); `idn data` is the same.
//!
//!   idn data [--port N] [--lan-port N] [--no-lan] [--local-feeds] [--state-dir DIR] [--media DIR]
//!            [--yt-dlp PROGRAM] [--no-node]

use crate::downloads::Downloads;
use crate::ytdlp::YtDlp;
use crate::{Feed, Feeds, feeds::Format};
use idn_common::code::{Code, Refusal};
use idn_open_protocol::api::{Publisher, PublisherConfig};
use idn_open_protocol::xml::Element;
use idn_web::{self as web, HandOff, Handler, Request, Response, Sessions};
use serde_json::{Value, json};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const USAGE: &str = "\
usage: idn data [--port N] [--lan-port N] [--no-lan] [--local-feeds] [--state-dir DIR] [--media DIR]
                [--yt-dlp PROGRAM] [--no-node]

  IDN Data: each data feed (a Google Sheet, a CSV, TSV, JSON or XML file or address, an
  RSS feed) is read every so often and sent as the text-only source \"HOST (Data: NAME)\",
  which the switcher's titles take by name. Videos are downloaded by yt-dlp (fetched from
  its GitHub releases, checked against their checksums, and checked weekly; --yt-dlp:
  the system's instead) into --media (default: media in the state directory) as MP4.
  The feeds are kept in feeds.json in the state directory. With the machine's IDN Node
  (unless --no-node): its site identity; until that Node answers it waits, with no feed sent
  and no API. Its API is on http://127.0.0.1:PORT/api/v1/
  (default port 29212; no UI of its own: the UI is the client's); a client logs in with the IDN Node's one-time token
  (GET /?t=TOKEN, the Node's data_panel request), which gives a session cookie, or with
  a token from the Site Manager (Authorization: Bearer idn1…). On a machine in a site,
  the API is also on the network over HTTPS (--lan-port, default 29221) for the Site
  Manager's tokens only; --no-lan keeps it closed. Every change is written in
  audit.jsonl in the state directory (GET /api/v1/audit). A feed's address (and its
  redirects) is never read from this machine itself, nor from a link-local address
  (169.254.x.x), unless --local-feeds.";

pub fn main() {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    // Its log file and crash reports (§N.16).
    idn_open_protocol::diag::init("idn-data");
    let (mut port, mut use_node, mut dir) = (idn_common::ports::DATA, true, None::<PathBuf>);
    let (mut lan_port, mut no_lan) = (idn_common::ports::DATA_LAN, false);
    let (mut media, mut ytdlp) = (None::<PathBuf>, None::<PathBuf>);
    // (Bad or missing values print the usage and stop; `--version` answers.)
    let mut it = idn_open_protocol::cli::Args::new(USAGE);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => port = it.value(&a),
            "--lan-port" => lan_port = it.value(&a),
            "--no-lan" => no_lan = true,
            "--state-dir" => dir = Some(it.value::<String>(&a).into()),
            "--media" => media = Some(it.value::<String>(&a).into()),
            "--yt-dlp" => ytdlp = Some(it.value::<String>(&a).into()),
            "--no-node" => use_node = false,
            "--local-feeds" => crate::LOCAL_FEEDS.store(true, std::sync::atomic::Ordering::Relaxed),
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--version" => {
                println!(
                    "idn-data {} - {}",
                    env!("CARGO_PKG_VERSION"),
                    idn_open_protocol::build_line()
                );
                return;
            }
            other => {
                idn_common::err_line!("idn-data: unknown argument {other:?}\n{USAGE}");
                idn_common::log::exit(2)
            }
        }
    }
    // (Waited for: started before the Node, the feeds were sent unencrypted for as long as it
    // ran.)
    let node = use_node
        .then(|| idn_open_protocol::cli::node_to_send("idn-data"))
        .flatten();
    if use_node && node.is_none() {
        idn_common::err_line!(
            "idn-data: without the IDN Node: feeds without the site's identity, unencrypted"
        );
    }
    let publisher = Publisher::new(PublisherConfig {
        secure: node.as_ref().map(|n| n.secure_config()),
        ..Default::default()
    })
    .unwrap_or_else(|e| {
        idn_common::err_line!("idn-data: {e}");
        idn_common::log::exit(1)
    });
    // Where the feeds are kept.
    let dir = dir.unwrap_or_else(|| idn_common::paths::program_dir("data"));
    // One count of changes for the feeds and the downloads: a long poll waits on both.
    let changes = Arc::new(idn_common::sync::Version::at(1));
    let feeds = Arc::new(
        Feeds::start_with(publisher, Some(dir.clone()), changes.clone()).unwrap_or_else(|e| {
            idn_common::err_line!("idn-data: {e}");
            idn_common::log::exit(1)
        }),
    );
    if let Some(y) = &ytdlp
        && !crate::ytdlp::answers(y)
    {
        idn_common::err_line!(
            "idn-data: --yt-dlp {}: it doesn't answer --version",
            y.display()
        );
        idn_common::log::exit(1)
    }
    let tool = Arc::new(YtDlp::new(dir.join("tools"), ytdlp));
    let node = node.map(Arc::new);
    // The Node's media folder (§D.7) when there is a Node and it can be written here,
    // else this program's own.
    let media = media
        .or_else(|| node_media_dir(node.as_deref()))
        .unwrap_or_else(|| dir.join("media"));
    let downloads = Arc::new(Downloads::with_version(
        tool.clone(),
        media.clone(),
        changes,
    ));
    // The media folder kept as a library (§D.8): what is found of each item, programs'
    // download requests; its items changed through the Node, which keeps its index (and
    // serves it to the site when its library is on).
    let keeper = node.clone().map(node_keeper);
    let library = crate::library::Library::new(media, downloads.clone(), keeper);
    library.start();
    // yt-dlp's release checked weekly (sites change, and it follows within days). A
    // failed update (a release not signed by yt-dlp's key, a bad file) keeps the one here
    // and alerts the site once; "ok" when an update works again.
    {
        let node = node.clone();
        std::thread::spawn(move || {
            // (Once per kind of failure, not per message: a changing byte count or
            // checksum alerted again every hour.)
            let mut alerted: Option<&'static str> = None;
            loop {
                tool.update_if_due();
                let st = tool.state();
                let (error, kind) = (st.error, st.error_kind);
                if let Some(n) = &node {
                    match (&error, &alerted) {
                        (Some(e), a) if *a != kind => {
                            let _ = n.alert(
                                "warning",
                                &format!("yt-dlp wasn't updated (the one here is kept): {e}"),
                            );
                        }
                        (None, Some(_)) => {
                            let _ = n.alert("ok", "yt-dlp updated again");
                        }
                        _ => {}
                    }
                }
                alerted = kind;
                std::thread::sleep(Duration::from_secs(3600));
            }
        });
    }
    // A client's API session starts with a one-time token: the IDN Node's (its key in our
    // environment, or, started by hand with a Node, asked for), so a token from the Node's
    // data_panel request logs a client in; else one of this program's own.
    let handoff = idn_common::switches::value("IDN_DATA_PANEL_KEY")
        .and_then(|k| HandOff::from_hex(&k))
        .or_else(|| {
            let n = node.as_ref()?;
            let r = n
                .request(Element::new("data_panel").with_attr("key", "1"))
                .ok()?;
            HandOff::from_hex(r.attr("key")?)
        })
        .unwrap_or_else(HandOff::random);
    // Site-signed tokens for IDN Data on this machine (idn-site-manager.md §SM.3.5), with a Node.
    let tokens = node.as_ref().map(|n| {
        let e = n.enrollment().clone();
        idn_web::TokenCheck::builder("data")
            .membership(move || Some(e.clone()))
            .build()
    });
    let app = Arc::new(App {
        feeds,
        downloads,
        node,
        library,
        dir: dir.clone(),
        handoff,
        sessions: Sessions::new(idn_web::login_life()),
        audit: idn_web::audit::Audit::for_engine(Some(&dir)),
        lan: tokens.clone().map(|t| {
            web::PasswordGate::tokens_only(t, web::guard::DATA.session(), web::guard::DATA.header)
        }),
        tokens: tokens.clone(),
    });
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| {
        idn_common::err_line!("idn-data: port {port}: {e}");
        idn_common::log::exit(1)
    });
    let handler: Handler = {
        let app = app.clone();
        Arc::new(move |r: Request| handle(&app, r))
    };
    // Uploads to the library come in pieces of up to 4 MB.
    let stop = Arc::new(AtomicBool::new(false));
    web::Server {
        large: UPLOAD_BODIES,
        ..Default::default()
    }
    .start(listener, handler, stop.clone())
    .map(drop)
    .unwrap_or_else(|e| {
        idn_common::err_line!("idn-data: {e}");
        idn_common::log::exit(1)
    });
    // On the network once the machine is in a site: tokens only.
    if let (Some(t), false) = (tokens, no_lan) {
        let handler: Handler = {
            let app = app.clone();
            Arc::new(move |r: Request| {
                web::lan::front(
                    app.lan.as_ref(),
                    r,
                    &|m| idn_common::err_line!("idn-data: {m}"),
                    |r, who| serve(&app, r, Some(who)),
                )
            })
        };
        // The upload's pieces from the network too, with a valid site token (idn-data.md
        // §D.8; they were held to 64 KiB there).
        let large = web::lan::Large {
            paths: UPLOAD_BODIES,
            tokens: t.clone(),
        };
        web::lan::start_when_large(
            &dir,
            "IDN Data",
            lan_port,
            stop,
            handler,
            Some(large),
            move || t.available(),
            |m| idn_common::out_line!("idn-data: {m}"),
        );
    }
    idn_common::out_line!(
        "idn-data: API http://127.0.0.1:{port}/api/v1/ (log in with the IDN Node's one-time token)"
    );
    idn_open_protocol::shutdown::install();
    loop {
        std::thread::park();
    }
}

/// The library upload's pieces (up to 4 MiB, and room for the rest of the request): on
/// this machine's port, and on the network's from a valid site token.
const UPLOAD_BODIES: &[(&str, usize)] = &[("/api/v1/upload", 5 << 20)];

struct App {
    feeds: Arc<Feeds>,
    downloads: Arc<Downloads>,
    /// The machine's Node: the site's machines, and files sent to them (§D.7).
    node: Option<Arc<idn_open_protocol::node::Node>>,
    /// The media folder as a library (§D.8).
    library: Arc<crate::library::Library>,
    /// The state directory (feeds' local files may be here, or in the media folder).
    dir: PathBuf,
    /// The panel's one-time tokens and its sessions.
    handoff: HandOff,
    sessions: Sessions,
    /// Every change, who made it and from where (§D.9).
    audit: Arc<idn_web::audit::Audit>,
    /// Site-signed tokens (idn-site-manager.md §SM.3.5), with a Node: on this machine's API and
    /// on the network's (`lan`).
    tokens: Option<Arc<idn_web::TokenCheck>>,
    lan: Option<web::PasswordGate>,
}

/// A feed's source: an http(s) address, or a file in the media folder or the state
/// directory. Any other path was read as the service's account and its rows shown or
/// published. The source to use: the address as given, or the file's resolved path (a
/// relative one taken against the media folder, not the working directory; folders
/// refused: files only).
fn source_allowed(app: &App, from: &str) -> Result<String, String> {
    source_in(app.library.dir(), &app.dir, from)
}

fn source_in(
    media: &std::path::Path,
    state: &std::path::Path,
    from: &str,
) -> Result<String, String> {
    let from = from.trim();
    if from.starts_with("http://") || from.starts_with("https://") {
        return Ok(from.to_owned());
    }
    let roots = [media.to_path_buf(), state.to_path_buf()];
    match idn_common::fsutil::file_inside(&roots, std::path::Path::new(from), Some(media))
        .filter(|p| readable_in_state(p, media, state))
    {
        Some(p) => p
            .into_os_string()
            .into_string()
            .map_err(|_| "from: a file name that isn't UTF-8".to_owned()),
        None => Err(format!(
            "from: an http(s) address, or a file in the media folder ({}), or a data file \
             ({}) in {}",
            media.display(),
            STATE_TABLES.join(", "),
            state.display()
        )),
    }
}

/// The kinds of file a feed may read in the state directory (outside the media folder).
const STATE_TABLES: [&str; 6] = ["csv", "tsv", "txt", "json", "xml", "rss"];

/// Whether `p` (resolved, inside the media folder or the state directory) may be a feed's
/// source: anything in the media folder; in the state directory only a data file, never
/// the service's own (its panel's private key, its audit, its feed list;
/// those could be read back through a preview).
fn readable_in_state(
    p: &std::path::Path,
    media: &std::path::Path,
    state: &std::path::Path,
) -> bool {
    let real = |d: &std::path::Path| d.canonicalize().unwrap_or_else(|_| d.to_path_buf());
    if p.starts_with(real(media)) || !p.starts_with(real(state)) {
        return true;
    }
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == crate::FEEDS_FILE || name == crate::ROWS_FILE {
        return false;
    }
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| STATE_TABLES.iter().any(|t| t.eq_ignore_ascii_case(e)))
}

/// A feed's JSON with its source as checked ([`source_allowed`]); anything not an object
/// as it is (refused by `Feed::from_json`).
fn with_from(v: &Value, from: String) -> Value {
    let mut f = v.clone();
    if let Some(o) = f.as_object_mut() {
        o.insert("from".into(), Value::String(from));
    }
    f
}

/// The Node as the library index's keeper: its `library` request (idn-node.md §N.26).
fn node_keeper(node: Arc<idn_open_protocol::node::Node>) -> crate::library::Keeper {
    Arc::new(move |v: &Value| {
        let r = node
            .request(Element::new("library").with_attr("json", &v.to_string()))
            .map_err(|e| e.to_string())?;
        if r.name == "error" {
            return Err(r.attr("text").unwrap_or("refused").to_owned());
        }
        serde_json::from_str(r.attr("json").unwrap_or("null")).map_err(|e| e.to_string())
    })
}

/// The Node's media folder, if this program can write in it.
fn node_media_dir(node: Option<&idn_open_protocol::node::Node>) -> Option<PathBuf> {
    let reply = node?.request(Element::new("media")).ok()?;
    let dir = PathBuf::from(reply.attr("dir").filter(|d| !d.is_empty())?);
    std::fs::create_dir_all(&dir).ok()?;
    let probe = dir.join(".idn-data-probe");
    std::fs::write(&probe, b"").ok()?;
    let _ = std::fs::remove_file(probe);
    Some(dir)
}

/// What is wrong now, for the state's `problems`: each FFmpeg program missing that a
/// download needs (yt-dlp can't join a video and its sound without it).
fn ffmpeg_problems(missing: &[idn_common::ffmpeg::Missing]) -> Vec<Value> {
    missing
        .iter()
        .map(|m| {
            web::problems::problem(
                m.code(),
                "warning",
                &m.to_string(),
                json!({"program": m.program.name()}),
            )
        })
        .collect()
}

/// What is wrong now, for the state's `problems`: no media worker (`why`), so the library's
/// new items get no lengths, thumbnails or preview copies until there is one.
fn worker_problem(why: &str) -> Value {
    let code = idn_common::code::Code::NoMediaWorker.as_str();
    web::problems::problem(code, "warning", why, json!({}))
}

/// The Node's media state: the site's machines and the files to and from them.
fn node_media(node: Option<&idn_open_protocol::node::Node>) -> Value {
    let Some(r) = node.and_then(|n| n.request(Element::new("media")).ok()) else {
        return Value::Null;
    };
    if r.name != "media" {
        return Value::Null;
    }
    json!({
        "dir": r.attr("dir"),
        "library": r.attr("library") == Some("true"),
        "machines": r.children_named("machine")
            .map(|m| json!({"fp": m.attr("fp"), "name": m.attr("name")}))
            .collect::<Vec<_>>(),
        "transfers": r.children_named("transfer")
            .map(|x| json!({"way": x.attr("way"), "peer": x.attr("peer"), "file": x.attr("file"),
                            "size": x.attr("size").and_then(|v| v.parse::<u64>().ok()),
                            "done": x.attr("done").and_then(|v| v.parse::<u64>().ok()),
                            "state": x.attr("state")}))
            .collect::<Vec<_>>(),
    })
}

impl App {
    /// The feeds' and downloads' one count of changes (they share it).
    fn version(&self) -> u64 {
        self.downloads.version()
    }

    /// Waits up to `timeout` for anything to change after `after` (woken by either; it
    /// looked every 250 ms for the feeds' changes before; refactor 2026-12-02).
    fn wait_change(&self, after: u64, timeout: Duration) {
        self.downloads.wait_change(after, timeout);
    }
}

/// Query parameter `k`, percent-decoded (folder and file names, item ids); `+` a space.
/// A bad escape or bytes that aren't UTF-8: the parameter as it came (
/// the shared decoder).
fn param(r: &Request, k: &str) -> String {
    let raw = r.param(k).unwrap_or("");
    idn_common::text::percent_decode(raw, true).unwrap_or_else(|| raw.to_owned())
}

fn handle(app: &App, r: Request) -> Response {
    // A one-time token from the IDN Node (its data_panel request) gives a session: the
    // API's login (no UI of its own; the UI is the client's).
    if r.method == "GET"
        && r.path == "/"
        && let Some(t) = r.param("t")
    {
        if app.handoff.take(t) {
            let sid = app.sessions.create();
            return Response::json(r#"{"ok":true}"#).with(
                "Set-Cookie",
                &app.sessions.cookie(web::guard::DATA.session(), &sid, false),
            );
        }
        return Response::json_err("403 Forbidden", "that token isn't valid (any more)");
    }
    // The Node's session (this machine's client), else a site token.
    let who = if app.sessions.valid(r.cookie(web::guard::DATA.session())) {
        Some(web::Who::local(&r))
    } else {
        match app.tokens.as_ref().and_then(|t| t.who(&r)) {
            Some(Ok(w)) => Some(w),
            Some(Err(e)) => return web::auth::refused(&e),
            None => None,
        }
    };
    serve(app, r, who)
}

/// A request from `who` (none: not logged in): a read-only caller's changes refused
/// (403), every change written in the audit as theirs (§D.9).
fn serve(app: &App, r: Request, who: Option<web::Who>) -> Response {
    let ok = who.as_ref().is_some_and(web::Who::ready);
    if r.method == "POST"
        && r.path.starts_with("/api/v1/")
        && let Some(w) = &who
        && let Some(no) = w.refusal()
    {
        let detail = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        let action = r.path.trim_start_matches("/api/v1/");
        app.audit.record(w, action, &detail, w.may_change().err());
        return no;
    }
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/") => Response::json(
            serde_json::json!({"service": "IDN Data", "api": "/api/v1/", "logged_in": ok})
                .to_string(),
        ),
        (_, p) if p.starts_with("/api/") && !ok => {
            Response::json_err("401 Unauthorized", "not logged in")
        }
        ("GET", "/api/v1/state") => {
            if let Some(after) = r.param("after").and_then(|v| v.parse::<u64>().ok()) {
                // Files moving between machines change without telling: 5 s at most.
                let wait = if app.node.is_some() { 5 } else { 20 };
                app.wait_change(after, Duration::from_secs(wait));
            }
            // (An address may hold a key: whole only for who may change the feeds.)
            let mut s = match &who {
                Some(w) if w.may_change().is_ok() => app.feeds.state(),
                _ => app.feeds.state_to_read(),
            };
            if let (Some(o), Value::Object(d)) = (s.as_object_mut(), app.downloads.state()) {
                o.extend(d);
            }
            s["site"] = node_media(app.node.as_deref());
            // (Without yt-dlp nothing is downloaded: nothing is missing for it.)
            let missing = if s["yt_dlp"]["path"].is_string() {
                crate::downloads::ffmpeg_missing()
            } else {
                Vec::new()
            };
            let mut problems = ffmpeg_problems(&missing);
            problems.extend(app.library.no_worker().as_deref().map(worker_problem));
            s["problems"] = json!(problems);
            // The library's catalog is its own request (it can be large): its version.
            s["library_version"] = json!(app.library.version());
            s["version"] = json!(app.version());
            s["build"] = json!(idn_open_protocol::build_line());
            Response::json(s.to_string()).with("Cache-Control", "no-store")
        }
        // The library (§D.8): its catalog, thumbnails and preview copies.
        ("GET", "/api/v1/library") => match app.library.catalog() {
            Ok(c) => Response::json(c.to_string()).with("Cache-Control", "no-store"),
            Err(e) => Response::json_err("503 Service Unavailable", &e),
        },
        // The audit (§D.9): newest first.
        ("GET", "/api/v1/audit") => web::audit::answer(&app.audit, &r),
        ("GET", "/api/v1/thumb") => match app.library.thumb(&param(&r, "id")) {
            Ok(b) => Response::ok("image/jpeg", b),
            // (With its code, when it was looked at without a media worker.)
            Err(e) => Response::json_err("404 Not Found", &e),
        },
        // An item's preview copy (MP4), with byte ranges: a player opens it and seeks.
        ("GET" | "HEAD", "/api/v1/proxy") => match app.library.proxy(&param(&r, "id")) {
            Some(p) => idn_library::proxy::file_answer(
                &r.method,
                r.header("range"),
                &p,
                "video/mp4",
                idn_library::proxy::CHUNK,
            )
            .with("Cache-Control", "no-cache"),
            None => Response::json_err("404 Not Found", "no preview copy"),
        },
        // A piece of an upload: the body is the file's bytes.
        ("POST", "/api/v1/upload") => {
            if !r.may_change(web::guard::DATA.header) {
                return Response::json_err("403 Forbidden", "missing X-IDN-Data: 1");
            }
            // (One that isn't a number was read as 0: the pieces already in were removed.)
            let offset = match r.param("offset").unwrap_or("0").parse::<u64>() {
                Ok(o) => o,
                Err(_) => {
                    return Response::json_err(
                        "400 Bad Request",
                        "offset: a whole number of bytes",
                    );
                }
            };
            let done = app.library.upload(
                &param(&r, "folder"),
                &param(&r, "name"),
                offset,
                &r.body,
                r.param("last") == Some("1"),
            );
            // (An upload's pieces are one line: the same file, its offset moving.)
            if let Some(w) = &who {
                app.audit.record(
                    w,
                    "upload",
                    &json!({"folder": param(&r, "folder"), "name": param(&r, "name"),
                            "offset": offset, "last": r.param("last") == Some("1")}),
                    done.as_ref().err().map(String::as_str),
                );
            }
            match done {
                Ok(id) => Response::json(json!({"ok": true, "id": id}).to_string()),
                Err(e) => Response::json_err("400 Bad Request", &e),
            }
        }
        ("POST", p) => {
            if !r.may_change(web::guard::DATA.header) {
                return Response::json_err("403 Forbidden", "missing X-IDN-Data: 1");
            }
            let Some(cmd) = p.strip_prefix("/api/v1/") else {
                return Response::json_err("404 Not Found", "no such page");
            };
            let v: Value = if r.body.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&r.body) {
                    Ok(v) => v,
                    Err(e) => return Response::json_err("400 Bad Request", &format!("JSON: {e}")),
                }
            };
            let by = who.as_ref().map_or("local", |w| w.name.as_str());
            let done = command(app, cmd, &v, by);
            if let Some(w) = &who {
                app.audit
                    .record(w, cmd, &v, done.as_ref().err().map(|e| e.text.as_str()));
            }
            match done {
                Ok(out) => Response::json(out.to_string()),
                Err(e) if e.code == Code::Busy => {
                    Response::json_coded("503 Service Unavailable", &e)
                }
                Err(e) => Response::json_coded("400 Bad Request", &e),
            }
        }
        _ => Response::json_err("404 Not Found", "no such page"),
    }
}

/// An API command (`POST /api/v1/<cmd>`, idn-data.md §D.3, §D.6, §D.8) from `by`.
fn command(app: &App, cmd: &str, v: &Value, by: &str) -> Result<Value, Refusal> {
    let feeds = &app.feeds;
    let name = || v["name"].as_str().ok_or("name: the feed's");
    match cmd {
        "feed_add" => {
            let f = with_from(v, source_allowed(app, v["from"].as_str().unwrap_or(""))?);
            feeds.add(Feed::from_json(&f)?)?;
        }
        // {"name": its name now, "feed": {name, from, format, every}}.
        "feed_set" => {
            let from = source_allowed(app, v["feed"]["from"].as_str().unwrap_or(""))?;
            let f = with_from(&v["feed"], from);
            feeds.set(name()?, Feed::from_json(&f)?)?;
        }
        "feed_remove" => feeds.remove(name()?)?,
        _ => return Ok(other_command(app, cmd, v, by)?),
    }
    Ok(json!({"ok": true}))
}

/// [`command`]'s that don't change the feeds.
fn other_command(app: &App, cmd: &str, v: &Value, by: &str) -> Result<Value, String> {
    let (feeds, dl) = (&app.feeds, &app.downloads);
    let name = || {
        v["name"]
            .as_str()
            .map(str::to_owned)
            .ok_or("name: the feed's".to_owned())
    };
    let id = || v["id"].as_u64().ok_or("id: the download's".to_owned());
    let url = || v["url"].as_str().unwrap_or("").trim().to_owned();
    let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
    match cmd {
        "feed_read" => feeds.read_now(&name()?).map(|()| json!({"ok": true})),
        // Reads an address once without adding it: {"from", "format"}.
        "preview" => {
            let from = v["from"].as_str().unwrap_or("").trim();
            if from.is_empty() {
                return Err("from: a file or an address".into());
            }
            let from = source_allowed(app, from)?;
            let format = Format::from_name(v["format"].as_str().unwrap_or("auto"))
                .ok_or("format: auto, csv, tsv, json or xml")?;
            let m = crate::preview(&from, format)?;
            Ok(json!({"ok": true, "columns": m.columns, "total": m.total,
                      "sample": m.rows.iter().take(10).collect::<Vec<_>>()}))
        }
        // Downloads (§D.6): what a link offers, then the chosen one.
        "formats" => dl.formats(&url()),
        "download" => dl
            .start_in(
                &url(),
                v["choice"].as_str().unwrap_or("1080p"),
                v["title"].as_str().unwrap_or(""),
                v["folder"].as_str().unwrap_or(""),
            )
            .map(|id| json!({"ok": true, "id": id})),
        // The library (§D.8).
        "lib_item" => {
            let tags: Vec<String> = v["tags"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            app.library
                .set_item(&s("id"), &s("title"), &tags)
                .map(|item| json!({"ok": true, "item": item}))
        }
        // Into the library's trash; an item in use only with `confirm` (its file's name
        // or id typed back).
        "lib_delete" => app
            .library
            .delete(
                &s("id"),
                &format!("{by} (IDN Data)"),
                v["confirm"].as_str(),
                v["reason"].as_str(),
            )
            .map(|r| json!({"ok": true, "overridden": r["overridden"]})),
        // The trash, newest first, and an item put back from it: {"id", "how"} (`how`: a copy
        // merged into another comes back as "new" or by "unmerge").
        "lib_trash" => app.library.trash().map(|mut t| {
            t["ok"] = json!(true);
            t
        }),
        "lib_restore" => app
            .library
            .restore(&s("id"), v["how"].as_str())
            .map(|r| json!({"ok": true, "id": r["id"], "path": r["path"]})),
        "lib_move" => app
            .library
            .move_item(&s("id"), &s("folder"), v["confirm"].as_str())
            .map(|r| json!({"ok": true, "id": r["id"], "path": r["path"]})),
        "lib_folder" => app
            .library
            .new_folder(&s("path"))
            .map(|()| json!({"ok": true})),
        "lib_folder_remove" => app
            .library
            .remove_folder(&s("path"))
            .map(|()| json!({"ok": true})),
        // The preview copies' settings, those given: {"on"?, "height"?, "kbps"?}.
        "lib_previews" => app
            .library
            .previews(v)
            .map(|p| json!({"ok": true, "previews": p})),
        "download_cancel" => dl.cancel(id()?).map(|()| json!({"ok": true})),
        "download_forget" => dl.forget(id()?).map(|()| json!({"ok": true})),
        "yt_dlp_update" => dl.tool().update().map(|()| json!({"ok": true})),
        // A file of the media folder to a machine of the site (§D.7): {"file", "to"}.
        "send" => {
            let node = app.node.as_ref().ok_or("no IDN Node on this machine")?;
            let file = v["file"].as_str().unwrap_or("");
            let to = v["to"].as_str().unwrap_or("");
            let path = dl.media().join(file);
            let r = node
                .request(
                    Element::new("media_send")
                        .with_attr("path", &path.to_string_lossy())
                        .with_attr("to", to),
                )
                .map_err(|e| e.to_string())?;
            if r.name == "error" {
                return Err(r.attr("text").unwrap_or("refused").to_owned());
            }
            Ok(json!({"ok": true, "to": r.attr("to")}))
        }
        _ => Err(format!("no command {cmd:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    use idn_web::{SiteKeys, TokenCheck};

    /// Each missing FFmpeg program is one of the state's problems, named.
    #[test]
    fn a_missing_ffmpeg_is_a_problem() {
        use idn_common::ffmpeg::{NOT_FOUND, Program};
        assert!(ffmpeg_problems(&[]).is_empty());
        for missing in [
            &[Program::Ffprobe][..],
            &[Program::Ffmpeg, Program::Ffprobe][..],
        ] {
            let there: Vec<_> = missing.iter().map(|p| p.missing()).collect();
            let p = ffmpeg_problems(&there);
            assert_eq!(p.len(), missing.len());
            for (said, program) in p.iter().zip(missing) {
                assert_eq!(said["problem"], NOT_FOUND);
                assert_eq!(said["program"], program.name());
                assert!(said["text"].as_str().unwrap().starts_with(program.name()));
            }
        }
    }

    /// So is a missing media worker, by its code.
    #[test]
    fn a_missing_media_worker_is_a_problem() {
        let p = worker_problem("no media worker: this program was given none");
        assert_eq!(p["problem"], "no_media_worker");
        assert_eq!(p["text"], "no media worker: this program was given none");
    }

    fn request(method: &str, path: &str, auth: Option<&str>, body: Value) -> Request {
        let mut headers: std::collections::HashMap<String, String> =
            [("x-idn-data".to_owned(), "1".to_owned())].into();
        if let Some(t) = auth {
            headers.insert("authorization".into(), format!("Bearer {t}"));
        }
        Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            headers,
            body: body.to_string().into_bytes(),
            peer: "10.0.0.8".parse().unwrap(),
            tls: true,
        }
    }

    /// A feed's file: inside the media folder or the state directory, files only, a
    /// relative one from the media folder; addresses as given.
    #[test]
    fn feed_sources_stay_in_the_folders() {
        let dir = idn_common::testing::TempDir::new("data-sources");
        let (media, state) = (dir.join("media"), dir.join("state"));
        std::fs::create_dir_all(media.join("sub")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(media.join("sub/a.csv"), "x\n1\n").unwrap();
        std::fs::write(state.join("b.csv"), "x\n1\n").unwrap();
        let ok = |f: &str| source_in(&media, &state, f);
        let real = |p: PathBuf| p.canonicalize().unwrap().to_str().unwrap().to_owned();
        assert_eq!(ok(" https://a.org/x.csv ").unwrap(), "https://a.org/x.csv");
        assert_eq!(ok("sub/a.csv").unwrap(), real(media.join("sub/a.csv")));
        assert_eq!(
            ok(state.join("b.csv").to_str().unwrap()).unwrap(),
            real(state.join("b.csv"))
        );
        for bad in [
            "",
            "sub",
            "../state/../../x.csv",
            "/etc/hostname",
            media.to_str().unwrap(),
            state.to_str().unwrap(),
            "file:///etc/hostname",
        ] {
            assert!(ok(bad).is_err(), "{bad}");
        }
        // The service's own files in the state directory aren't data (
        // its panel's private key and its audit could be previewed).
        for own in [
            "panel-p256.key",
            "audit.jsonl",
            crate::FEEDS_FILE,
            crate::ROWS_FILE,
        ] {
            std::fs::write(state.join(own), "x\n1\n").unwrap();
            assert!(ok(state.join(own).to_str().unwrap()).is_err(), "{own}");
        }
        // The same names in the media folder are the library's: taken.
        std::fs::write(media.join("audit.jsonl"), "x\n1\n").unwrap();
        assert!(ok("audit.jsonl").is_ok());
    }

    /// Site tokens (idn-site-manager.md §SM.3.5): a read-only one reads and is refused changes, a
    /// control one changes, another engine's is refused; the audit says who (§D.9).
    #[test]
    fn idn_data_takes_site_tokens_and_keeps_an_audit() {
        let dir = idn_common::testing::TempDir::new("data-tokens");
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
            ..Default::default()
        })
        .unwrap();
        let changes = Arc::new(idn_common::sync::Version::at(1));
        let feeds = Arc::new(
            Feeds::start_with(publisher, Some(dir.join("state")), changes.clone()).unwrap(),
        );
        let tool = Arc::new(YtDlp::new(dir.join("tools"), None));
        let downloads = Arc::new(Downloads::with_version(tool, dir.join("media"), changes));
        std::fs::create_dir_all(dir.join("media")).unwrap();
        let library = crate::library::Library::new(dir.join("media"), downloads.clone(), None);
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let (public, s2) = (key.public, site.clone());
        let check = TokenCheck::builder("data")
            .keys(move || {
                Some(SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "m1".into(),
                    options: Default::default(),
                })
            })
            .build();
        let app = App {
            feeds,
            downloads,
            node: None,
            library,
            dir: dir.join("state"),
            handoff: HandOff::random(),
            sessions: Sessions::new(idn_web::login_life()),
            audit: idn_web::audit::Audit::for_engine(Some(&dir.join("state"))),
            lan: Some(web::PasswordGate::tokens_only(
                check.clone(),
                "idn_data",
                "X-IDN-Data",
            )),
            tokens: Some(check),
        };
        let make = |sub: &str, engine: &str, scope: Scope| {
            let c = Claims::new(
                &site,
                sub,
                sub,
                engine,
                "*",
                scope,
                idn_common::epoch::secs(),
                600,
            )
            .unwrap();
            token::sign(&c, &key).unwrap()
        };
        let read = make("alice", "data", Scope::Read);
        let control = make("bob", "data", Scope::Control);
        let folder = json!({"path": "Sermons"});
        let r = handle(
            &app,
            request("GET", "/api/v1/library", Some(&read), Value::Null),
        );
        assert_eq!(r.status, "200 OK");
        let r = handle(
            &app,
            request("POST", "/api/v1/lib_folder", Some(&read), folder.clone()),
        );
        assert!(r.status.starts_with("403"), "{}", r.status);
        assert!(!dir.join("media/Sermons").exists());
        let r = handle(
            &app,
            request("POST", "/api/v1/lib_folder", Some(&control), folder),
        );
        assert_eq!(r.status, "200 OK", "{}", String::from_utf8_lossy(&r.body));
        assert!(dir.join("media/Sermons").is_dir());
        // A change without the header that no other site's page can send, or from another
        // site's page although with it: refused, whoever asks.
        for path in ["/api/v1/lib_folder", "/api/v1/upload"] {
            let mut bare = request("POST", path, Some(&control), json!({"path": "Other"}));
            bare.headers.remove("x-idn-data");
            let mut page = request("POST", path, Some(&control), json!({"path": "Other"}));
            page.headers.insert("host".into(), "data.example".into());
            let origin = "https://elsewhere.example";
            page.headers.insert("origin".into(), origin.into());
            for q in [bare, page] {
                let r = handle(&app, q);
                assert!(r.status.starts_with("403"), "{path}: {}", r.status);
            }
        }
        assert!(!dir.join("media/Other").exists());
        // A feed's address may hold a key: whole for who may change it, by its host alone for
        // a reader. (Its host is a name that never resolves: nothing is fetched.)
        let from = "https://feed-login:feed-pw@sheets.invalid/d/SHEET-ID/x.csv?key=SECRET";
        app.feeds
            .add(Feed::from_json(&json!({"name": "Scores", "from": from})).unwrap())
            .unwrap();
        let state = |token: &str| {
            let r = handle(
                &app,
                request("GET", "/api/v1/state", Some(token), Value::Null),
            );
            assert_eq!(r.status, "200 OK");
            String::from_utf8(r.body).unwrap()
        };
        let whole: Value = serde_json::from_str(&state(&control)).unwrap();
        assert_eq!(whole["feeds"][0]["from"], from);
        let shown = state(&read);
        for secret in ["feed-login", "feed-pw", "SHEET-ID", "SECRET"] {
            assert!(!shown.contains(secret), "{secret}: {shown}");
        }
        let shown: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(shown["feeds"][0]["name"], "Scores");
        assert_eq!(shown["feeds"][0]["from"], "https://sheets.invalid/…");
        app.feeds.remove("Scores").unwrap();
        // An upload's place that isn't a number isn't taken for its start.
        let mut q = request("POST", "/api/v1/upload", Some(&control), Value::Null);
        q.query = "folder=&name=a.mp4&offset=12x".into();
        let r = handle(&app, q);
        assert!(r.status.starts_with("400"), "{}", r.status);
        assert!(String::from_utf8_lossy(&r.body).contains("offset"));
        // A one-time token of the Node's gives a session, once.
        let mut login = request("GET", "/", None, Value::Null);
        login.query = format!("t={}", app.handoff.issue());
        let r = handle(&app, login.clone());
        assert_eq!(r.status, "200 OK");
        let cookie = |(k, v): &(String, String)| {
            (k == "Set-Cookie").then(|| v.split(';').next().unwrap_or("").to_owned())
        };
        let session = r.headers.iter().find_map(cookie).unwrap();
        let mut q = request("GET", "/api/v1/state", None, Value::Null);
        q.headers.insert("cookie".into(), session);
        assert_eq!(handle(&app, q).status, "200 OK");
        let r = handle(&app, login);
        assert!(r.status.starts_with("403"), "{}", r.status);
        assert!(r.headers.iter().find_map(cookie).is_none());
        let other = make("bob", "desk", Scope::Control);
        let r = handle(
            &app,
            request("GET", "/api/v1/state", Some(&other), Value::Null),
        );
        assert!(r.status.starts_with("401"), "{}", r.status);
        // An item's preview copy, with byte ranges (a reader may play it); none: 404.
        let id = "0123456789abcdef";
        let proxy = |range: Option<&str>| {
            let mut q = request("GET", "/api/v1/proxy", Some(&read), Value::Null);
            q.query = format!("id={id}");
            if let Some(r) = range {
                q.headers.insert("range".into(), r.into());
            }
            handle(&app, q)
        };
        assert!(proxy(None).status.starts_with("404"));
        // Nor a thumbnail; looked at without a media worker, the answer has that code.
        let thumb = || {
            let mut q = request("GET", "/api/v1/thumb", Some(&read), Value::Null);
            q.query = format!("id={id}");
            let r = handle(&app, q);
            assert!(r.status.starts_with("404"), "{}", r.status);
            serde_json::from_slice::<Value>(&r.body).unwrap()["code"].clone()
        };
        assert_eq!(thumb(), "not_found");
        let meta = dir.join("media").join(idn_library::META_DIR);
        std::fs::create_dir_all(&meta).unwrap();
        let items = json!({"items": {id: {"unprobed": "no media worker: none given"}}});
        std::fs::write(meta.join(idn_library::META_FILE), items.to_string()).unwrap();
        assert_eq!(thumb(), "no_media_worker");
        let at = idn_library::proxy_file(&dir.join("media"), id);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, b"0123456789").unwrap();
        let r = proxy(Some("bytes=2-5"));
        assert_eq!((r.status, r.ctype), ("206 Partial Content", "video/mp4"));
        assert_eq!(r.body, b"2345");
        assert!(proxy(Some("bytes=20-")).status.starts_with("416"));
        // Without a token or the Node's session: not logged in (401, as everywhere).
        let r = handle(&app, request("GET", "/api/v1/state", None, Value::Null));
        assert!(r.status.starts_with("401"), "{}", r.status);
        let log = app.audit.newest(10);
        assert!(
            log.iter()
                .any(|l| l["user"] == "alice" && l["ok"] == false && l["peer"] == "10.0.0.8")
        );
        assert!(
            log.iter()
                .any(|l| l["user"] == "bob" && l["action"] == "lib_folder" && l["ok"] == true)
        );
    }
}
