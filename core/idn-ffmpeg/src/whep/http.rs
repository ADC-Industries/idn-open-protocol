//! What the server answers: the state, a WHEP offer, a session's end and its playback
//! report, for the page's own origin and those that may ask from another.

use super::session::{may_report, start_session};
use super::*;
use idn_web::{Request, Response};
use serde_json::json;

/// A path segment as the page encoded it (`encodeURIComponent`): `%XX` escapes only, a
/// `+` stays a plus (a path, not a form; the page writes a space as `%20` and a plus as
/// `%2B`). `None` for a bad escape or bytes that aren't UTF-8 (
/// the shared decoder; a bad escape was kept as typed).
pub(super) fn percent_decode(s: &str) -> Option<String> {
    idn_common::text::percent_decode(s, false)
}

/// The paths a page on another origin (a host's watching and listening pages) uses: the
/// state, a WHEP offer, ending its session and its playback report.
pub(super) fn cross_origin_path(path: &str) -> bool {
    path == "/api/v1/state" || path == "/api/v1/report" || path.starts_with("/whep/")
}

/// CORS for a page on another origin that may use the server
/// ([`ViewerConfig::answers_origin`]): its `Origin` echoed, the preflight `OPTIONS`
/// answered. (Every origin was: any web site open in a browser on the network could list
/// the sources and send their pictures out.) With a password the login's cookie is the
/// gate: same-origin only (no CORS), the page served from this server's address.
pub(super) fn with_cors(resp: Response, origin: &str) -> Response {
    resp.with("Access-Control-Allow-Origin", origin)
        .with("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS")
        .with("Access-Control-Allow-Headers", "Content-Type")
        .with("Access-Control-Expose-Headers", "Location")
        .with("Access-Control-Max-Age", "600")
        .with("Vary", "Origin")
}

pub(super) fn handle(st: &Arc<State>, r: Request) -> Response {
    let origin = (st.gate.is_none() && cross_origin_path(&r.path))
        .then(|| r.header("origin").map(str::to_owned))
        .flatten()
        .filter(|o| st.cfg.answers_origin(o));
    if r.method == "OPTIONS" && origin.is_some() && idn_web::lan_host_ok(r.header("host")) {
        return with_cors(
            Response::new("204 No Content", "text/plain", ""),
            origin.as_deref().unwrap_or(""),
        );
    }
    let resp = handle_request(st, r);
    match origin {
        Some(o) => with_cors(resp, &o),
        None => resp,
    }
}

fn handle_request(st: &Arc<State>, r: Request) -> Response {
    let err = Response::json_err;
    // Open without a password: only to names of this machine (DNS rebinding).
    if st.gate.is_none() && !idn_web::lan_host_ok(r.header("host")) {
        return err(
            "421 Misdirected Request",
            "this page answers to this machine's address or name; add the name to IDN_VIEW_HOSTS, or set a password",
        );
    }
    if let Some(g) = &st.gate {
        if let Some(resp) = g.handle(&r, &log) {
            return resp;
        }
        let page = r.method == "GET" && matches!(r.path.as_str(), "/" | "/api/v1/state");
        if !page && !g.allowed(&r) {
            return err("401 Unauthorized", "log in first");
        }
    }
    if !st.cfg.listen.is_empty()
        && let Some(resp) = handle_listen(st, &r)
    {
        return resp;
    }
    match (r.method.as_str(), r.path.as_str()) {
        // No page of its own (the watching page is the host program's): what this is.
        ("GET", "/") => Response::json(
            json!({"service": "IDN view (WHEP)", "state": "/api/v1/state", "whep": "/whep/SOURCE"})
                .to_string(),
        ),
        ("GET", "/api/v1/state") if st.gate.as_ref().is_some_and(|g| !g.allowed(&r)) => {
            // Locked: nothing about the sources until the login.
            Response::json(json!({ "sources": [], "watching": {}, "locked": true }).to_string())
                .with("Cache-Control", "no-store")
        }
        ("GET", "/api/v1/state") => {
            let mut names: Vec<String> = st
                .browser
                .as_ref()
                .map(|b| b.sources().into_iter().map(|s| s.name).collect())
                .unwrap_or_default();
            names.retain(|n| !st.keeps_out(n));
            names.sort();
            let watching: HashMap<String, usize> = st
                .feeds
                .lock_ok()
                .iter()
                .filter(|(_, f)| !f.stop.load(Ordering::Relaxed))
                .map(|(n, f)| (n.clone(), f.viewers.lock_ok().len()))
                .collect();
            Response::json(
                json!({
                    "sources": names,
                    "watching": watching,
                    "locked": false,
                })
                .to_string(),
            )
            .with("Cache-Control", "no-store")
        }
        ("POST", p) if p.starts_with("/whep/") && !p.starts_with("/whep/session/") => {
            // (No control characters: a `%0A` in the name wrote lines of the caller's
            // choosing into the log.)
            let Some(source) = percent_decode(&p["/whep/".len()..]) else {
                return err("400 Bad Request", "the source's name is badly encoded");
            };
            let source: String = source.chars().filter(|c| !c.is_control()).collect();
            let Ok(sdp) = std::str::from_utf8(&r.body) else {
                return err("400 Bad Request", "the offer isn't text");
            };
            // Without a password only what the state lists: `HOST:PORT` reached what this
            // machine keeps to itself.
            if st.cfg.open_viewer() {
                let (name, _) = source_and_channel(&source);
                let known = st
                    .browser
                    .as_ref()
                    .is_some_and(|b| b.sources().iter().any(|s| s.name == name));
                if !known || st.keeps_out(name) {
                    return err("404 Not Found", "no such source");
                }
            }
            match start_session(st, &source, sdp, r.peer) {
                Ok((id, answer)) => Response::new("201 Created", "application/sdp", answer)
                    .with("Location", &format!("/whep/session/{id}")),
                Err(e) => err("400 Bad Request", &e.to_string()),
            }
        }
        // A viewer's playback, for the log: of a session that runs, from the address that
        // asked for it, so often. (Anyone could fill the log.)
        ("POST", "/api/v1/report") => {
            match may_report(&mut st.sessions.lock_ok(), r.peer, Instant::now()) {
                Some(true) => {}
                Some(false) => {
                    return err("429 Too Many Requests", "a report was taken just now");
                }
                None => return err("404 Not Found", "no session from this address"),
            }
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body) {
                let n = |k: &str| v[k].as_f64().unwrap_or(0.0);
                log(&format!(
                    "{}: {:.0} pictures/s ({}x{}), {} decoded, {} video packets lost, {} freezes; sound {} packets, {} lost",
                    r.peer,
                    n("fps"),
                    n("width"),
                    n("height"),
                    n("frames"),
                    n("video_lost"),
                    n("freezes"),
                    n("audio_packets"),
                    n("audio_lost")
                ));
            }
            Response::json("{}")
        }
        ("DELETE", p) if p.starts_with("/whep/session/") => {
            if let Some(s) = st.sessions.lock_ok().remove(&p["/whep/session/".len()..]) {
                s.stop.store(true, Ordering::Relaxed);
            }
            Response::new("200 OK", "application/json", "{}")
        }
        _ => err("404 Not Found", "no such page"),
    }
}

/// The listening page's own requests (§N.19); `None`: the viewer's (reports, ending a
/// session).
fn handle_listen(st: &Arc<State>, r: &Request) -> Option<Response> {
    let title = st.cfg.title.clone().unwrap_or_else(|| "Listen".into());
    Some(match (r.method.as_str(), r.path.as_str()) {
        // No page of its own (the listening page is the host program's): what this is.
        ("GET", "/") => Response::json(
            json!({"service": "IDN listening (WHEP)", "title": title, "state": "/api/v1/state", "whep": "/whep/CHANNEL"})
                .to_string(),
        ),
        ("GET", "/api/v1/state") => {
            let feeds = st.feeds.lock_ok();
            let channels: Vec<serde_json::Value> = st
                .cfg
                .listen
                .iter()
                .map(|c| {
                    let n = feeds
                        .get(&c.source)
                        .filter(|f| !f.stop.load(Ordering::Relaxed))
                        .map_or(0, |f| f.viewers.lock_ok().len());
                    // Listeners dropped (their connection lost) since the start (§N.41).
                    let dropped = st.drops.lock_ok().per_channel.get(&c.name).copied().unwrap_or(0);
                    json!({"name": c.name, "listening": n, "dropped": dropped})
                })
                .collect();
            let locked = st.gate.as_ref().is_some_and(|g| !g.allowed(r));
            Response::json(
                json!({"title": title, "channels": if locked { Vec::new() } else { channels }, "locked": locked, "url": page_url(r)}).to_string(),
            )
            .with("Cache-Control", "no-store")
        }
        // Only the channels: an audience's page doesn't open other sources.
        ("POST", p) if p.starts_with("/whep/") && !p.starts_with("/whep/session/") => {
            // A badly encoded name names no channel.
            let name = percent_decode(&p["/whep/".len()..]);
            let Some(c) = st
                .cfg
                .listen
                .iter()
                .find(|c| name.as_deref() == Some(c.name.as_str()))
            else {
                return Some(Response::json_err("404 Not Found", "no such channel"));
            };
            let Ok(sdp) = std::str::from_utf8(&r.body) else {
                return Some(Response::json_err("400 Bad Request", "the offer isn't text"));
            };
            match start_session(st, &c.source.clone(), sdp, r.peer) {
                Ok((id, answer)) => Response::new("201 Created", "application/sdp", answer)
                    .with("Location", &format!("/whep/session/{id}")),
                Err(e) => Response::json_err("503 Service Unavailable", &e.to_string()),
            }
        }
        _ => return None,
    })
}

/// The state's `url`: this server's address as the asker reached it — this machine's
/// network address when that was this machine itself (a QR code with 127.0.0.1 takes a
/// phone nowhere). Not a page here (the listening page is the host's): the base its link
/// and QR code are built from.
pub(super) fn page_url(r: &Request) -> String {
    let (name, port) = idn_web::split_host(r.header("host").unwrap_or(""));
    let name = if name.is_empty() || idn_web::is_loopback_name(name) {
        idn_common::net::outgoing_ip()
            .map_or_else(idn_open_protocol::discovery::hostname, |a| a.to_string())
    } else {
        name.to_owned()
    };
    // An IPv6 address goes in brackets in an address.
    let name = if name.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{name}]")
    } else {
        name
    };
    match port {
        Some(p) if p != 80 => format!("http://{name}:{p}/"),
        _ => format!("http://{name}/"),
    }
}
