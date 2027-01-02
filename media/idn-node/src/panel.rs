//! The Node's HTTP API (spec/extensions/idn-node.md §N.6, §N.11.3; docs/MEDIA-API.md): on
//! the loopback over HTTP, a session from a one-time token the IPC hands out
//! (`panel_token`); and on the LAN over HTTPS with a site token, or the LAN password while
//! one is set. The Node has no pages: the application that carries it is its UI.

mod api;
mod changes;
mod commands;
mod front;
mod status_json;

use crate::refused::{self, Code};
use crate::server::{Change, NodeCore};
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery::{Browser, BrowserConfig};
use idn_open_protocol::input::FoundBy;
use idn_web::{self as web, Request, Response, Sessions};
use serde_json::{Value, json};
use std::io;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The loopback session of a token a program asked for while programs need approval
///: its "user".
const LIMITED: &str = "(opened by a program)";

pub struct Panel {
    port: u16,
    stop: Arc<AtomicBool>,
    /// Its server's and the LAN panel's threads: dropped, it waits for them (the ports
    /// free, the push channels ended).
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

struct State {
    core: Arc<NodeCore>,
    /// Loopback sessions (from one-time tokens).
    local: Sessions,
    /// What the LAN panel lets in: the LAN password as the settings have it now, its
    /// sessions, and site-signed tokens (engine `node`; idn-site-manager.md §SM.3.5).
    gate: web::PasswordGate,
    /// Set when the panel stops: what waits for a change of the status ends.
    stop: Arc<AtomicBool>,
    /// The source lists for the "Network" section, for the current server and interface:
    /// mDNS always, and the Discovery Server when one is set (a browser uses one or the
    /// other).
    browser: Mutex<Option<Browsers>>,
    /// The AES67 streams heard by the last search (§N.14.5).
    aes67_found: Arc<Mutex<Aes67Search>>,
    /// The check of those tokens.
    tokens: Arc<web::TokenCheck>,
    /// The panel's changes, who made them and from where (`audit.jsonl`; idn-site-manager.md §SM.3.6).
    audit: Arc<web::audit::Audit>,
    /// Per-control sequence numbers over HTTP (`X-IDN-Client`, `X-IDN-Control`,
    /// `X-IDN-Seq`): a change older than one applied to its control is skipped.
    seq: Mutex<web::events::Sequencer>,
    /// The status last made, when, and its version; made by one caller at a time.
    status_cache: web::status::StatusCache,
    /// The drivers and virtual screens as the status shows them (`vsound`, `vscreens`),
    /// and when read: read again after a change to them here, else every
    /// [`DEVICES_FRESH`] (on Windows each read enumerates the devices; on Linux it reads
    /// the boot settings and the connectors).
    devices: Mutex<Option<(Instant, Value, Value)>>,
}

/// How long the drivers' and virtual screens' state is shown before it is read again,
/// when nothing here changed them (an install from the command line, a reboot pending).
const DEVICES_FRESH: Duration = Duration::from_secs(30);

/// How long after a network browser failed to start it is tried again.
const BROWSER_RETRY: Duration = Duration::from_secs(10);

/// A search for announced AES67 streams ([`idn_open_protocol::aes67::search`], in this
/// process), 31 s.
#[derive(Default)]
struct Aes67Search {
    running: bool,
    /// When the last one ended (seconds since the epoch).
    at: Option<u64>,
    streams: Vec<Value>,
    error: Option<String>,
}

/// A stream the search heard, as the status's `aes67_found` lists it.
fn aes67_json(a: &idn_open_protocol::aes67::Announced) -> Value {
    let d = &a.sdp;
    json!({
        "name": d.name, "address": format!("{}:{}", d.group, d.port), "channels": d.channels,
        "encoding": d.encoding.name(), "rate": d.rate, "from": a.from.to_string(),
    })
}

/// The browsers for (server, interface), and when they were started.
type Browsers = (
    (Option<String>, Option<String>),
    Vec<Result<Arc<Browser>, String>>,
    Instant,
);

impl Panel {
    pub fn start(core: Arc<NodeCore>) -> io::Result<Panel> {
        let port = core.settings().panel_port;
        let l = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| io::Error::new(e.kind(), format!("panel port 127.0.0.1:{port}: {e}")))?;
        let port = l.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let tokens = {
            let core = core.clone();
            web::TokenCheck::builder(web::guard::NODE.token())
                .keys(move || web::SiteKeys::of(&*core.enrollment()?))
                .build()
        };
        let audit = web::audit::Audit::for_engine(Some(core.state_dir()));
        let gate = {
            let core = core.clone();
            web::PasswordGate::following(
                move || core.settings().lan_password,
                web::login_life(),
                web::guard::NODE.session(),
                web::guard::NODE.header,
            )
            .with_tokens(tokens.clone())
            .with_audit(audit.clone())
        };
        let st = Arc::new(State {
            core: core.clone(),
            local: Sessions::new(idn_web::login_life()),
            gate,
            stop: stop.clone(),
            browser: Mutex::new(None),
            aes67_found: Arc::default(),
            tokens,
            audit,
            seq: Mutex::default(),
            status_cache: web::status::StatusCache::new(front::RUNNING),
            devices: Mutex::new(None),
        });
        // The one status: the local API's `GET /status` answers what the panel gives
        // (§N.46).
        {
            let w = Arc::downgrade(&st);
            core.set_status_json(Arc::new(move || {
                w.upgrade().map_or(Value::Null, |s| s.status())
            }));
        }
        let s2 = st.clone();
        let served = web::Server::default().start(
            l,
            Arc::new(move |r| {
                // The push channel on this machine: the tab's session as a header, or (a
                // browser's WebSocket can't send one) as `?session=`; then the shared front
                // (panel/front.rs: `{"type": "state"}`, events, commands).
                if r.method == "GET" && r.path == "/api/v1/events" {
                    let sid = r
                        .header("x-idn-session")
                        .or(r.param("session"))
                        .unwrap_or("")
                        .to_owned();
                    return match s2.local.user(Some(&sid)) {
                        Some(user) if r.same_origin() => {
                            let who = local_who(&r, &user);
                            // Open only while its session is (ended, the channel went on
                            // with full control).
                            let w = Arc::downgrade(&s2);
                            let still: web::StillAllowed = Arc::new(move || {
                                w.upgrade()
                                    .is_some_and(|s| s.local.user(Some(&sid)).is_some())
                            });
                            web::engine::handle_as(&s2, r, who).while_allowed(still)
                        }
                        // (Logged in, but from another site's page: not allowed, not "log
                        // in again".)
                        Some(_) => refused::http(
                            "403 Forbidden",
                            Code::NotAllowed.why("another site's page"),
                        ),
                        None => refused::http(
                            "401 Unauthorized",
                            Code::NotSignedIn.why("not logged in"),
                        ),
                    };
                }
                s2.loopback(r)
            }),
            stop.clone(),
        )?;
        // Start searching now, so the list is there when the panel is first opened.
        let early = st.clone();
        std::thread::spawn(move || {
            let _ = early.sources();
        });
        // The LAN panel, while a password is set (§N.11.3).
        let (s3, stop3) = (st.clone(), stop.clone());
        let lan = std::thread::Builder::new()
            .name("idn-node-lan-panel".into())
            .spawn(move || lan_supervisor(s3, stop3));
        let lan = match lan {
            Ok(t) => t,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                let _ = served.join();
                return Err(e);
            }
        };
        Ok(Panel {
            port,
            stop,
            threads: vec![served, lan],
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Starts the LAN panel when a password is set or the machine is in a site (its tokens,
/// idn-site-manager.md §SM.3.5), and stops it when neither.
/// It also ends the loopback sessions when programs come to need approval, or a program
/// rule is added or turned to blocked (§N.8.1): a session opened while any program got
/// full rights doesn't keep them, and a program still allowed asks for a new token.
fn lan_supervisor(st: Arc<State>, stop: Arc<AtomicBool>) {
    let mut running: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)> = None;
    let mut programs: Option<(bool, Vec<crate::server::ProgramRule>)> = None;
    while !stop.load(Ordering::Relaxed) {
        let settings = st.core.settings();
        let now = (settings.approve_programs, settings.programs);
        if let Some(before) = &programs
            && programs_tightened(before, &now)
        {
            // The loopback sessions don't record who asked for them, so all end.
            st.local.end_all();
        }
        programs = Some(now);
        // On with a password, or in a site (tokens checked).
        let on = settings.lan_password.is_some() || st.tokens.available();
        match (on, &running) {
            (true, None) => match start_lan(&st) {
                Ok(s) => running = Some(s),
                Err(e) => {
                    st.core.log(&format!("LAN panel: {e}"));
                    // Tried again in 10 s, the stop looked at meanwhile.
                    for _ in 0..100 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            },
            (false, Some(_)) => {
                if let Some((s, t)) = running.take() {
                    s.store(true, Ordering::Relaxed);
                    let _ = t.join();
                }
                st.core.log("LAN panel off");
            }
            _ => {}
        }
        // A second, the stop looked at more often (the host's stop waits for this).
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some((s, t)) = running {
        s.store(true, Ordering::Relaxed);
        let _ = t.join();
    }
}

/// Whether who may use the Node narrowed between two looks at the settings
/// (`approve_programs`, the program rules): approval turned on, or a rule added or turned
/// to blocked.
fn programs_tightened(
    before: &(bool, Vec<crate::server::ProgramRule>),
    now: &(bool, Vec<crate::server::ProgramRule>),
) -> bool {
    if now.0 && !before.0 {
        return true;
    }
    now.1.iter().any(|r| {
        match before.1.iter().find(|b| b.path == r.path) {
            // New, or blocked now and allowed before.
            None => true,
            Some(b) => b.allow && !r.allow,
        }
    })
}

/// A loopback session's caller: `local`, or a session a program opened (`LIMITED`).
fn local_who(r: &Request, user: &str) -> web::Who {
    let mut who = web::Who::local(r);
    if user == LIMITED {
        who.user = LIMITED.to_owned();
        who.name = LIMITED.to_owned();
    }
    who
}

fn start_lan(st: &Arc<State>) -> io::Result<(Arc<AtomicBool>, std::thread::JoinHandle<()>)> {
    // The site's certificate for the machine while it is in one (extensions §E.10.11),
    // else the panel's own.
    let membership: web::lan::Membership = {
        let core = Arc::downgrade(&st.core);
        Arc::new(move || core.upgrade()?.enrollment())
    };
    let (tls, fp) = web::lan::server_config(st.core.state_dir(), "IDN Node", membership)?;
    let port = st.core.settings().lan_port;
    let l = TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| io::Error::new(e.kind(), format!("port {port}: {e}")))?;
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = st.clone();
    let served = web::Server {
        tls: Some(tls),
        ..Default::default()
    }
    .start(
        l,
        Arc::new(move |r| {
            // The password's session, or a site-signed token (in the header; on the push
            // channel also as `?token=` or its first message; idn-site-manager.md
            // §SM.3.5); then the shared front (panel/front.rs: a read-only token's changes
            // refused and audited there).
            let log = |line: &str| s2.core.log(&format!("LAN panel: {line}"));
            web::lan::front(Some(&s2.gate), r, &log, |r, who| {
                web::engine::handle_as(&s2, r, who)
            })
        }),
        stop.clone(),
    )?;
    st.core.log(&format!(
        "LAN panel on https://<this machine>:{port}/ (certificate SHA-256 {fp})"
    ));
    Ok((stop, served))
}

impl State {
    /// Requests on 127.0.0.1 (another host's name is refused by the server itself).
    fn loopback(self: &Arc<Self>, r: Request) -> Response {
        // A one-time token (`panel_token`) taken for a session: `{"session"}`, sent as
        // `X-IDN-Session` (or `?session=` on the push channel) from then on.
        if r.method == "GET" && r.path == "/api/v1/session" {
            let Some(full) = r.param("t").and_then(|t| self.core.take_token(t)) else {
                return refused::http(
                    "403 Forbidden",
                    Code::NotSignedIn.why("no such token, or used, or older than a minute"),
                );
            };
            let sid = if full {
                self.local.create()
            } else {
                self.local.create_for(LIMITED)
            };
            return Response::json(json!({ "session": sid }).to_string())
                .with("Cache-Control", "no-store");
        }
        // A session's request through the shared API front (panel/front.rs); one opened by
        // a program is written so in the audit (its user, `LIMITED`).
        match self.local.user(r.header("x-idn-session")) {
            Some(user) => {
                let who = local_who(&r, &user);
                web::engine::handle_as(self, r, who)
            }
            None => self.route(r, false, false),
        }
    }

    /// Starts a search for announced AES67 streams, unless one runs.
    fn find_aes67(&self) {
        let found = self.aes67_found.clone();
        {
            let mut f = found.lock_ok();
            if f.running {
                return;
            }
            f.running = true;
        }
        let interface = self.core.settings().interface;
        std::thread::spawn(move || {
            use idn_open_protocol::aes67;
            let heard = match interface
                .as_deref()
                .map(str::parse::<std::net::Ipv4Addr>)
                .transpose()
            {
                Err(e) => Err(format!("the interface {interface:?}: {e}")),
                // (Given up once the panel is gone: only this search holds the list then.)
                Ok(i) => aes67::search(i, aes67::SEARCH, &|| Arc::strong_count(&found) == 1)
                    .map_err(|e| format!("listening for AES67 streams: {e}")),
            };
            let mut f = found.lock_ok();
            f.running = false;
            f.at = Some(idn_common::epoch::secs());
            match heard {
                Ok(streams) => {
                    f.error = None;
                    f.streams = streams.iter().map(aes67_json).collect();
                }
                Err(e) => f.error = Some(e),
            }
        });
    }

    /// The sources on the network, from browsers kept for the current settings (a browser
    /// that failed to start is tried again every [`BROWSER_RETRY`]).
    fn sources(&self) -> Value {
        let s = self.core.settings();
        let key = (s.server.clone(), s.interface.clone());
        let mut b = self.browser.lock_ok();
        // Made again for new settings, and a while after one failed to start (the network
        // not up yet at boot, the Discovery Server away): its error stayed until the
        // settings changed or the Node restarted.
        if b.as_ref().is_none_or(|(k, v, at)| {
            *k != key || (v.iter().any(Result::is_err) && at.elapsed() >= BROWSER_RETRY)
        }) {
            let interface = s.interface.as_deref().and_then(|i| i.parse().ok());
            let mut v = vec![
                idn_open_protocol::discovery::shared(BrowserConfig {
                    interface,
                    ..Default::default()
                })
                .map_err(|e| format!("mDNS: {e}")),
            ];
            if let Some(sv) = s.server.clone() {
                v.push(
                    idn_open_protocol::discovery::shared(BrowserConfig {
                        interface,
                        discovery_server: Some(sv.clone()),
                        secure: None,
                        mdns_fallback: None,
                    })
                    .map_err(|e| format!("Discovery Server {sv}: {e}")),
                );
            }
            *b = Some((key, v, Instant::now()));
        }
        let (_, browsers, since) = b.as_ref().expect("set above");
        let mut all = std::collections::BTreeMap::new();
        let mut errors = Vec::new();
        // (The Discovery Server's first: a name both have is the site's.)
        let by = [FoundBy::LocalNetwork, FoundBy::Site];
        for (br, by) in browsers.iter().zip(by).rev() {
            match br {
                Ok(br) => {
                    for x in br.sources() {
                        all.entry(x.name.to_lowercase()).or_insert((x, by));
                    }
                }
                Err(e) => errors.push(e.clone()),
            }
        }
        if all.is_empty() && !errors.is_empty() {
            return json!({ "error": errors.join("; ") });
        }
        // mDNS answers and the server's list take a few seconds after a search starts.
        if all.is_empty() && since.elapsed() < Duration::from_secs(12) {
            return json!({ "searching": true });
        }
        Value::Array(
            all.into_values()
                .map(|(x, by)| {
                    json!({
                        "name": x.name,
                        "found_by": by.name(),
                        "address": x.addr.map(|a| a.to_string()),
                        "port": x.port,
                        "idn": !x.idn_ext.is_empty(),
                        "encrypted": x.idn_ext.iter().any(|e| e.starts_with("secure/")),
                        "ext": x.idn_ext,
                    })
                })
                .collect(),
        )
    }
}

/// Whether Behringer's X-USB driver is installed (Windows: an ASIO driver named X-USB);
/// `None` on systems that need none (Linux and macOS take the X32 as it is).
fn x32_driver() -> Option<bool> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        };
        let path: Vec<u16> = "SOFTWARE\\ASIO\0".encode_utf16().collect();
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name; the key is closed; the buffer's length is passed.
        unsafe {
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) != 0 {
                return Some(false);
            }
            let mut found = false;
            for i in 0.. {
                let mut name = [0u16; 256];
                let mut len = name.len() as u32;
                let r = RegEnumKeyExW(
                    key,
                    i,
                    name.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if r != 0 {
                    break;
                }
                let n = String::from_utf16_lossy(&name[..len as usize]);
                if idn_x32_name(&n) {
                    found = true;
                    break;
                }
            }
            RegCloseKey(key);
            Some(found)
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

impl State {
    /// `(vsound, vscreens)` for the status: read at most every [`DEVICES_FRESH`], or
    /// after [`State::devices_changed`].
    fn devices(&self) -> (Value, Value) {
        let mut g = self.devices.lock_ok();
        if let Some((at, vsound, vscreens)) = g.as_ref()
            && at.elapsed() < DEVICES_FRESH
        {
            return (vsound.clone(), vscreens.clone());
        }
        // IDN's virtual sound card (Windows 11, §N.37): whether this Windows takes it,
        // installed, its package here; null elsewhere.
        let vsound = if cfg!(windows) {
            let d = &crate::drivers::AUDIO;
            json!({
                "supported": crate::drivers::win::supported(d),
                "installed": crate::drivers::win::installed(d),
                "package": crate::drivers::package(d).is_some(),
            })
        } else {
            Value::Null
        };
        let vscreens = vscreens_state();
        *g = Some((Instant::now(), vsound.clone(), vscreens.clone()));
        (vsound, vscreens)
    }

    /// A driver or a virtual screen changed here: read them again for the next status.
    fn devices_changed(&self) {
        *self.devices.lock_ok() = None;
    }
}

/// Virtual screens for the panel.
fn vscreens_state() -> Value {
    #[cfg(windows)]
    {
        let mut v = crate::virtual_screen::windows::state().json();
        v["os"] = json!("windows");
        v
    }
    #[cfg(target_os = "linux")]
    {
        crate::virtual_screen::state_json(&crate::service::system_state_dir().join("vscreen"))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    Value::Null
}

/// The panel's change to virtual screens; what to tell the person.
fn vscreens_change(
    action: &str,
    mode: Option<&str>,
    connector: Option<&str>,
) -> std::io::Result<String> {
    #[cfg(windows)]
    {
        let _ = connector;
        match action {
            "add" => {
                let m = mode
                    .and_then(idn_common::edid::parse_mode)
                    .ok_or_else(|| std::io::Error::other(Code::BadRequest.why("a mode, WxH@HZ")))?;
                let (n, reboot) = crate::virtual_screen::windows::add(m)?;
                Ok(if reboot {
                    format!(
                        "{n} virtual screen(s): restart Windows to finish installing the driver"
                    )
                } else {
                    format!("{n} virtual screen(s): the new one is in Windows' Display settings")
                })
            }
            "remove" => {
                let n = crate::virtual_screen::windows::remove()?;
                Ok(format!("{n} virtual screen(s) left"))
            }
            _ => Err(std::io::Error::other(Code::BadRequest.why("add or remove"))),
        }
    }
    #[cfg(target_os = "linux")]
    {
        let dir = crate::service::system_state_dir().join("vscreen");
        crate::virtual_screen::request(&dir, action, mode, connector)?;
        Ok(
            "asked: the change is made in a moment; restart the computer for it to take effect"
                .into(),
        )
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (action, mode, connector);
        Err(std::io::Error::other(
            Code::Unsupported.why("virtual screens: Linux and Windows"),
        ))
    }
}

/// An X-USB device or driver by its name (as idn-audio finds the card).
#[cfg_attr(not(windows), allow(dead_code))]
fn idn_x32_name(n: &str) -> bool {
    let n = n.to_lowercase();
    n.contains("x-usb") || n.contains("x_usb") || n.contains("x32")
}

/// The `ms` of a latency request (idn-routing.md §A.12): a number of ms in range, or
/// null / absent / empty for the program's own.
pub fn latency_of(v: &Value) -> Result<Option<u32>, &'static str> {
    let ms = match &v["ms"] {
        Value::Null => return Ok(None),
        Value::String(s) if s.trim().is_empty() => return Ok(None),
        Value::String(s) => s.trim().parse::<u32>().ok(),
        x => x.as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    ms.filter(|ms| idn_open_protocol::node::routing::LATENCY_MS.contains(ms))
        .map(Some)
        .ok_or("latency: 1 to 500 ms, or none for the program's own")
}

#[cfg(test)]
mod tests {
    use super::programs_tightened;
    use crate::server::ProgramRule;

    fn rule(path: &str, allow: bool) -> ProgramRule {
        ProgramRule {
            path: path.into(),
            allow,
            app: "app".into(),
        }
    }

    /// A stream the AES67 search heard, as the panel lists it.
    #[test]
    fn a_heard_stream_as_the_panel_lists_it() {
        use idn_open_protocol::aes67::{Announced, Sdp};
        let text = "v=0\r\no=- 1 1 IN IP4 192.0.2.30\r\ns=Console Out 1-2\r\n\
                    c=IN IP4 239.69.1.30/32\r\nm=audio 5004 RTP/AVP 97\r\n\
                    a=rtpmap:97 L24/48000/2\r\n";
        let heard = Announced {
            sdp: Sdp::parse(text).unwrap(),
            text: text.into(),
            from: std::net::IpAddr::from([192, 0, 2, 30]),
            heard: std::time::Instant::now(),
            since: std::time::Instant::now(),
        };
        assert_eq!(
            super::aes67_json(&heard),
            serde_json::json!({
                "name": "Console Out 1-2", "address": "239.69.1.30:5004", "channels": 2,
                "encoding": "L24", "rate": 48000, "from": "192.0.2.30",
            })
        );
    }

    #[test]
    fn loopback_sessions_end_when_programs_narrow() {
        let none = (false, vec![]);
        // Approval turned on.
        assert!(programs_tightened(&none, &(true, vec![])));
        // Approval turned off, or left as it was: nothing narrows.
        assert!(!programs_tightened(&(true, vec![]), &none));
        assert!(!programs_tightened(&none, &none));
        // A rule added.
        assert!(programs_tightened(&none, &(false, vec![rule("/a", true)])));
        // A rule turned to blocked; turned to allowed, or removed, is no narrowing.
        let allowed = (true, vec![rule("/a", true)]);
        let blocked = (true, vec![rule("/a", false)]);
        assert!(programs_tightened(&allowed, &blocked));
        assert!(!programs_tightened(&blocked, &allowed));
        assert!(!programs_tightened(&blocked, &(true, vec![])));
    }
}
