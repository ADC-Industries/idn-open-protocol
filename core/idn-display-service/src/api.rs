//! The display service's API (§D.8.3): `GET /api/v1/state` (long poll with `?after=`),
//! `POST /api/v1/<command>`, `GET /api/v1/thumbnail?screen=N`, `GET /api/v1/schema`,
//! `GET /api/v1/audit`, and the push channel `GET /api/v1/events`. Open on this machine;
//! on the network (HTTPS) for site tokens of the engine `display` only. A read-only token
//! reads and is refused changes (403); every change is written in the audit with who made
//! it.

use super::{ScreenRef, Service, typed};
use idn_common::code::{Code, Refusal};
use idn_web::{self as web, Request, Response, Who, audit};
use serde_json::{Value, json};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The header a change must carry (no cross-site form can send it).
pub const HEADER: &str = idn_web::guard::DISPLAY.header;

/// Serves the API on 127.0.0.1:`port` (none: not on this machine), and on the network on
/// `lan` once the machine is in a site (tokens can then be checked). The flag returned
/// stops both when set (a program that ends with its process may ignore it).
pub fn serve(
    svc: &Arc<Service>,
    port: Option<u16>,
    lan: Option<u16>,
) -> std::io::Result<Arc<AtomicBool>> {
    let me = Arc::downgrade(svc);
    let in_site = move || {
        let Some(svc) = me.upgrade() else {
            return false;
        };
        let there = svc.lan_available();
        if there {
            // (The state's `lan.available`.)
            svc.changed();
        }
        there
    };
    serve_with(svc, port, lan, in_site, false)
}

/// As [`serve`], the network port running while `lan_when` says so, stopped when it no
/// longer does (a device whose tokens can be checked from its link alone listens only on
/// its site's network, not on one it was taken to).
pub fn serve_when(
    svc: &Arc<Service>,
    port: Option<u16>,
    lan: Option<u16>,
    lan_when: impl Fn() -> bool + Send + 'static,
) -> std::io::Result<Arc<AtomicBool>> {
    serve_with(svc, port, lan, lan_when, true)
}

/// The two: the network port started once (`follow` false) or following `lan_when`.
fn serve_with(
    svc: &Arc<Service>,
    port: Option<u16>,
    lan: Option<u16>,
    lan_when: impl Fn() -> bool + Send + 'static,
    follow: bool,
) -> std::io::Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    // The open API on this machine; none where other programs mustn't have it (Android:
    // every app on the device could reach a loopback port).
    if let Some(port) = port {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let handler: web::Handler = {
            let svc = svc.clone();
            Arc::new(move |r: Request| svc.handle(r))
        };
        web::serve(listener, None, handler, stop.clone())?;
    }
    if let (Some(lan_port), Some(_)) = (lan, svc.tokens.as_ref()) {
        let handler: web::Handler = {
            let svc = svc.clone();
            Arc::new(move |r: Request| svc.handle_lan(r))
        };
        let say = |m: &str| println!("idn-display: {m}");
        if follow {
            web::lan::start_while(
                svc.dir(),
                "IDN Display",
                lan_port,
                stop.clone(),
                handler,
                lan_when,
                say,
            );
        } else {
            web::lan::start_when(
                svc.dir(),
                "IDN Display",
                lan_port,
                stop.clone(),
                handler,
                lan_when,
                say,
            );
        }
    }
    Ok(stop)
}

impl Service {
    /// Whether the network can use the API now: the machine is in a site, so tokens can be
    /// checked.
    pub(super) fn lan_available(&self) -> bool {
        self.tokens.as_ref().is_some_and(|t| t.available())
    }

    /// A request on this machine: everything allowed, audited as `local`; a
    /// token, if it carries one, counts as its holder's.
    pub fn handle(self: &Arc<Self>, r: Request) -> Response {
        let who = match self.tokens.as_ref().and_then(|t| t.who(&r)) {
            Some(Ok(w)) => w,
            Some(Err(e)) => return web::auth::refused(&e),
            None => Who::local(&r),
        };
        self.handle_as(r, who)
    }

    /// A request from the network: site tokens only.
    pub fn handle_lan(self: &Arc<Self>, r: Request) -> Response {
        // Turned off (`lan`): nothing on the network until it is on again here.
        if self.lan_off() {
            return Response::json_err(
                "503 Service Unavailable",
                "the display service's network API is turned off on this machine (or its settings can't be read now)",
            );
        }
        let me = self.clone();
        web::lan::front(
            self.lan.as_ref(),
            r,
            &|m| eprintln!("idn-display: {m}"),
            move |r, who| me.handle_as(r, who),
        )
    }

    /// A command run for `who`, written in the audit as theirs.
    pub fn command_as(&self, who: &Who, cmd: &str, v: &Value) -> Result<Value, Refusal> {
        let done = self.command_by(cmd, v, &who.name);
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(|e| e.text.as_str()));
        done
    }

    /// A request from `who`: the shared engine front (`web::engine`) with this service's
    /// own pages (its root, the figures, a screen's thumbnail).
    pub fn handle_as(self: &Arc<Self>, r: Request, who: Who) -> Response {
        web::engine::handle_as(self, r, who)
    }
}

impl web::engine::Engine for Service {
    fn change_header(&self) -> &'static str {
        HEADER
    }

    fn audit(&self) -> &audit::Audit {
        &self.audit
    }

    fn http_sequencer(&self) -> &std::sync::Mutex<web::events::Sequencer> {
        &self.seq
    }

    fn version(&self) -> u64 {
        Service::version(self)
    }

    fn wait_change(&self, after: u64, timeout: Duration) {
        Service::wait_change(self, after, timeout);
    }

    fn state_for(&self, _who: &Who) -> Value {
        self.state()
    }

    fn schema(&self) -> Value {
        typed::schema()
    }

    fn state_schema(&self) -> Option<Value> {
        Some(super::state::state_schema())
    }

    fn run_for(&self, who: &Who, cmd: &str, body: &Value) -> Result<Value, web::engine::Refusal> {
        let status = |e: &Refusal| match e.code {
            Code::Busy => "503 Service Unavailable",
            _ => "400 Bad Request",
        };
        self.command_as(who, cmd, body)
            .map_err(|e| web::engine::Refusal::coded(status(&e), e))
    }

    /// The typed events (§D.8.5): `lost`, `other_site`, `reconnecting`, `fallback`,
    /// `recovered`, `playing`, `format`, `routed`, `screens`, `stopped`, `restarted`.
    fn pushed_events(&self, _who: &Who, seen: &mut u64) -> Vec<String> {
        let (evs, now) = self.events_since(*seen);
        *seen = now;
        evs.into_iter().map(|e| e.to_string()).collect()
    }

    fn event_seq(&self) -> u64 {
        Service::event_seq(self)
    }

    /// `stats`: each running screen's figures, once a second.
    fn topic_every(&self, name: &str) -> Option<Duration> {
        (name == "stats").then_some(Duration::from_secs(1))
    }

    fn topic(&self, _name: &str, _who: &Who) -> Value {
        self.stats()
    }

    fn route(this: &Arc<Self>, r: &Request, _who: &Who) -> Option<Response> {
        Some(match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/") => {
                Response::json(json!({"service": "IDN Display", "api": "/api/v1/"}).to_string())
            }
            ("GET", "/api/v1/stats") => Response::json(this.stats().to_string()),
            ("GET", "/api/v1/thumbnail") => {
                let screen = match r.param("screen").map(decode) {
                    Some(Some(s)) => ScreenRef::Name(s),
                    _ => {
                        return Some(Response::json_err("400 Bad Request", "?screen=N or NAME"));
                    }
                };
                let width = r
                    .param("width")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(480u32);
                match this.thumbnail(&screen, width) {
                    Ok(t) => {
                        let now = idn_common::epoch::now().as_millis() as u64;
                        Response::ok("image/jpeg", t.jpeg)
                            .with("Cache-Control", "no-store")
                            .with("X-IDN-Taken-Ms", &t.at_ms.to_string())
                            .with("X-IDN-Age-Ms", &now.saturating_sub(t.at_ms).to_string())
                    }
                    // Over the screen's thumbnail limit with none kept yet.
                    Err(e) if e == super::THUMBNAIL_BUSY => {
                        Response::json_err("503 Service Unavailable", &e).with("Retry-After", "1")
                    }
                    Err(e) => Response::json_err("404 Not Found", &e),
                }
            }
            _ => return None,
        })
    }
}

/// A query value percent-decoded (`%5C%5C.%5CDISPLAY1`, `+` a space); `None` for a bad
/// escape (the shared decoder; a bad escape was kept as
/// typed).
fn decode(v: &str) -> Option<String> {
    idn_common::text::percent_decode(v, true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn query_values_are_decoded() {
        assert_eq!(
            super::decode("%5C%5C.%5CDISPLAY1").as_deref(),
            Some(r"\\.\DISPLAY1")
        );
        assert_eq!(super::decode("DP-2").as_deref(), Some("DP-2"));
        assert_eq!(super::decode("a+b").as_deref(), Some("a b"));
        assert_eq!(super::decode("a+b%2"), None);
    }
}
