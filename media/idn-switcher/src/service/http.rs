//! The switcher's HTTP API (`/api/v1/…`): a request answered from the service. The
//! `idn-switcher` program serves it on 127.0.0.1 (and, with a password, on the network);
//! an embedder may serve it from its own server.

use super::*;
use idn_common::code::Code;
use idn_web::engine::Refusal;
use idn_web::{Request, Response, Who, audit};

/// What the switcher's own texts say: nothing such, or not as things are now.
fn said(e: &str) -> Option<Code> {
    const NOTHING_SUCH: &[&str] = &[
        "no desk ",
        "no destination ",
        "no global layer ",
        "no input ",
        "no mix ",
        "no output ",
        "no setup ",
        "no show ",
        "no starter ",
        "no stream ",
        "no such ",
        "no title template ",
        "the scene has no layer ",
    ];
    const NOT_NOW: &[&str] = &[
        "no cue before this one",
        "not while it streams or records",
        "nothing to redo",
        "nothing to undo",
        "the inputs' settings are being changed",
        "the show changed meanwhile",
        "the show is at its end",
    ];
    let starts = |l: &[&str]| l.iter().any(|t| e.starts_with(t));
    if starts(NOT_NOW) {
        Some(Code::Conflict)
    // (`input: no such input`: the field's name before it.)
    } else if starts(NOTHING_SUCH) || e.contains(": no such ") && !e.contains("no such field") {
        Some(Code::NotFound)
    } else {
        None
    }
}

/// `e`, why a command was refused, with its status and code: nothing such 404 `not_found`;
/// right, but not as things are now 409 `conflict`; else 400, `bad_request` or the code its
/// text has.
fn refusal_of(e: String) -> Refusal {
    match said(&e) {
        Some(Code::NotFound) => Refusal::coded("404 Not Found", Code::NotFound.why(e)),
        Some(c) => Refusal::coded("409 Conflict", c.why(e)),
        None => e.into(),
    }
}

impl Service {
    /// As [`refusal_of`]; a saved file that can't be read now 503 `busy`.
    fn refusal(&self, e: String) -> Refusal {
        if self.store.says_unread(&e) {
            return Refusal::coded("503 Service Unavailable", Code::Busy.why(e));
        }
        refusal_of(e)
    }

    /// Answers one API request (`GET /api/v1/state`, `POST /api/v1/<command>`,
    /// `GET /api/v1/events`, …) from this machine ([`local_caller`](Self::local_caller)):
    /// everything allowed, audited as `local`; a site token it carries counts as its
    /// holder's, with its scope.
    pub fn handle(self: &Arc<Self>, r: Request) -> Response {
        match self.local_caller(&r) {
            Ok(who) => self.handle_as(r, who),
            Err(no) => no,
        }
    }

    /// Who a request on this machine is: a site token it carries (`Authorization: Bearer`,
    /// a push channel's `?token=`) checked and its holder, with its scope (a read-only
    /// token stays read-only on this machine too); a token that doesn't hold refused
    /// (401); none: `local`, everything (idn-site-manager.md §SM.3.5, as the display service).
    /// (a carried token was ignored and the request ran as
    /// `local`.)
    pub fn local_caller(&self, r: &Request) -> Result<Who, Response> {
        match self.token_check().and_then(|t| t.who(r)) {
            Some(Ok(w)) => Ok(w),
            Some(Err(e)) => Err(idn_web::auth::refused(&e)),
            None => Ok(Who::local(r)),
        }
    }

    /// [`handle`](Self::handle) for `who` (a network front's caller: a token's holder or
    /// a password's session, idn-site-manager.md §SM.3.5): the shared engine front
    /// (`web::engine`) with the switcher's own pages; a read-only caller's changes refused
    /// (403), every change written in the audit as theirs.
    pub fn handle_as(self: &Arc<Self>, r: Request, who: Who) -> Response {
        idn_web::engine::handle_as(self, r, who)
    }

    /// A command run for `who`, written in the audit as theirs (HTTP, the push channel;
    /// §S.35). Not checked against their scope: their front did that. But `address_whole`,
    /// which answers a secret, is: a host's own front may not know it is an
    /// administrator's.
    pub fn command_as(&self, who: &Who, cmd: &str, v: &Value) -> Result<Value, String> {
        if cmd == crate::show::ADDRESS_WHOLE
            && let Err(why) = may_run(who, cmd)
        {
            self.audit.record(who, cmd, v, Some(&why));
            return Err(why);
        }
        let done = self.command(cmd, v);
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        done
    }

    /// A typed command run for `who` (a host's own user), audited as theirs.
    pub fn run_as(&self, who: &Who, c: Command) -> Result<Value, String> {
        self.command_as(who, c.name(), &c.body())
    }

    /// One client's push channel on this machine (`web::engine::events_as`): the state
    /// as it changes, typed failure events (§S.37), `meters` ten times a second once
    /// subscribed, the audit, commands answered in order.
    pub fn events(self: &Arc<Self>, ws: idn_web::WebSocket) {
        idn_web::engine::events_as(self, ws, Who::host(""));
    }

    /// The version a client holds: the engine's (the timers' seconds count), the show's and
    /// undo's, the streams'.
    pub(super) fn quick_version(&self) -> u64 {
        self.sw.version()
            + self.show_version.load(std::sync::atomic::Ordering::Relaxed)
            + *self.streams.version.lock_ok()
    }

    /// A count that moves when the streams' or the media players' state does, looked at
    /// most every [`OutsideLook::EVERY`] for all the long-poll clients together.
    fn outside_version(&self) -> u64 {
        self.outside.version(Instant::now(), || {
            (self.streams.state(), self.media.state())
        })
    }
}

/// The streams' and media players' state (`streams.state()`, `media.state()`) as last
/// looked at, and a count of the changes seen. Neither says when it changes (a
/// destination's rate, a playing file's position move in `idn-ffmpeg`'s threads), so it
/// is looked at; but once for every client waiting on the long poll, not once a second
/// for each.
#[derive(Default)]
pub(super) struct OutsideLook {
    last: Mutex<Option<Look>>,
}

/// One look: when, what was seen, the count then.
struct Look {
    at: Instant,
    seen: (Value, Value),
    version: u64,
}

impl OutsideLook {
    /// How old a look may be before a client looks again (half the long poll's second,
    /// so a change is seen within 1.5 s by every client, by at most two looks a second).
    pub(super) const EVERY: Duration = Duration::from_millis(500);

    /// The count of changes seen, `look` taken again first when the last look is older
    /// than [`EVERY`](Self::EVERY) at `now`. (Clients asking meanwhile wait for that look,
    /// then share it.)
    pub(super) fn version(&self, now: Instant, look: impl FnOnce() -> (Value, Value)) -> u64 {
        let mut last = self.last.lock_ok();
        if let Some(l) = last.as_mut() {
            if now.saturating_duration_since(l.at) >= Self::EVERY {
                let seen = look();
                if seen != l.seen {
                    l.seen = seen;
                    l.version += 1;
                }
                l.at = now;
            }
            return l.version;
        }
        *last = Some(Look {
            at: now,
            seen: look(),
            version: 0,
        });
        0
    }
}

impl idn_web::engine::Engine for Service {
    fn change_header(&self) -> &'static str {
        idn_web::guard::SWITCHER.header
    }

    fn audit(&self) -> &audit::Audit {
        &self.audit
    }

    fn http_sequencer(&self) -> &Mutex<idn_web::events::Sequencer> {
        &self.seq
    }

    fn version(&self) -> u64 {
        self.quick_version()
    }

    /// Long poll: answered when the state moves past `after`. Streams and media players
    /// change without the engine knowing (a playing file's position): looked at each
    /// second, through one look shared by every client ([`OutsideLook`]).
    fn wait_change(&self, after: u64, timeout: Duration) {
        // What `after` counts besides the engine's changes ([`Self::quick_version`]).
        let beside = || {
            self.show_version.load(std::sync::atomic::Ordering::Relaxed)
                + *self.streams.version.lock_ok()
        };
        let outside_v = self.outside_version();
        // (Not waited on once the service is being closed: whoever waits holds it.)
        for _ in 0..timeout.as_secs().max(1) {
            let others = beside();
            // (The engine's version moves on the timers' seconds too.)
            if self
                .sw
                .wait_change(after.saturating_sub(others), Duration::from_secs(1))
                + others
                > after
                || beside() != others
                || self.outside_version() != outside_v
                || self.is_closing()
            {
                break;
            }
        }
    }

    fn closing(&self) -> bool {
        self.is_closing()
    }

    fn state_for(&self, _who: &Who) -> Value {
        self.state()
    }

    /// A read-only caller refused, as everywhere; and the settings that say where the
    /// switcher connects or who may drive it from outside, and the command that answers an
    /// address with its secrets ([`ADMIN_COMMANDS`]), only from this machine, the hosting
    /// program or the switcher's own password, never with a site token (whose `control` is
    /// an operator's: in the Site Manager such settings are an admin's).
    fn permits(&self, who: &Who, cmd: &str, _body: &Value) -> Result<(), String> {
        may_run(who, cmd)
    }

    /// The commands and their bodies, as a JSON schema (`GET /api/v1/schema`).
    fn schema(&self) -> Value {
        typed::schema()
    }

    fn state_schema(&self) -> Option<Value> {
        Some(super::state_schema::state_schema())
    }

    fn run_for(&self, who: &Who, cmd: &str, body: &Value) -> Result<Value, Refusal> {
        self.command_as(who, cmd, body).map_err(|e| self.refusal(e))
    }

    /// Typed failure events (§S.37).
    fn pushed_events(&self, _who: &Who, seen: &mut u64) -> Vec<String> {
        self.events.pushed(seen)
    }

    fn event_seq(&self) -> u64 {
        self.events.seq()
    }

    /// `meters`: ten times a second, as `GET /api/v1/meters`.
    fn topic_every(&self, name: &str) -> Option<Duration> {
        (name == "meters").then_some(Duration::from_millis(100))
    }

    fn topic(&self, _name: &str, _who: &Who) -> Value {
        self.sw.meters()
    }

    /// The switcher's own pages: recent events, addresses, cards, pictures (scenes,
    /// inputs, the multiview), title templates, the filters' schema, fonts, screens,
    /// meters, the monitor's sound.
    fn route(this: &Arc<Self>, r: &Request, _who: &Who) -> Option<Response> {
        Some(match (r.method.as_str(), r.path.as_str()) {
            // Typed events (§S.37), the newest first (`?n=`, 100 by default, 500 at most).
            ("GET", "/api/v1/events/recent") => {
                let n = r
                    .param("n")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(100usize)
                    .min(500);
                Response::json(Value::Array(this.events.newest(n)).to_string())
            }
            // This machine's addresses, to send a stream from (§S.30).
            ("GET", "/api/v1/addresses") => {
                let a: Vec<Value> =
                    idn_open_protocol::discovery::ifaces::ipv4_multicast_interfaces()
                        .into_iter()
                        .filter(|i| !i.loopback)
                        .map(|i| json!({"name": i.name, "address": i.addr.to_string()}))
                        .collect();
                Response::json(json!({"addresses": a}).to_string())
            }
            // The recordings here, the library's first.
            ("GET", "/api/v1/recordings") => {
                Response::json(json!({"recordings": this.recordings()}).to_string())
            }
            // The sound cards with inputs, for the sound's source.
            ("GET", "/api/v1/cards") => {
                // And those that play, for the monitor (§S.24): both from one listing.
                #[cfg(feature = "card")]
                let (cards, outputs): (Vec<Value>, Vec<Value>) = {
                    let all = idn_audio::devices().unwrap_or_default();
                    let cards = all.iter().filter_map(|d| {
                        let i = d.input.as_ref()?;
                        Some(json!({"name": d.name, "id": d.id, "channels": i.channels, "default": d.default_input}))
                    });
                    let outputs = all.iter().filter_map(|d| {
                        let o = d.output.as_ref()?;
                        Some(json!({"name": d.name, "id": d.id, "channels": o.channels, "default": d.default_output}))
                    });
                    (cards.collect(), outputs.collect())
                };
                #[cfg(not(feature = "card"))]
                let (cards, outputs): (Vec<Value>, Vec<Value>) = (Vec::new(), Vec::new());
                Response::json(json!({"cards": cards, "outputs": outputs}).to_string())
            }
            // A scene's picture, drawn now (a client UI's scene cards): ?id=N&w=320.
            ("GET", "/api/v1/scene.jpg") => {
                let id = r
                    .param("id")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0);
                let w = r
                    .param("w")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(320);
                match this.sw.scene_jpeg(id, w) {
                    Ok(j) => Response::ok("image/jpeg", j).with("Cache-Control", "no-store"),
                    Err(e) => Response::json_err("404 Not Found", &e),
                }
            }
            // An input's picture for the title designer: ?id=N&w=640.
            ("GET", "/api/v1/input.jpg") => {
                let id = r
                    .param("id")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0);
                let w = r
                    .param("w")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(640);
                match this.sw.input_jpeg(id, w) {
                    Ok(j) => Response::ok("image/jpeg", j).with("Cache-Control", "no-store"),
                    Err(e) => Response::json_err("404 Not Found", &e),
                }
            }
            // Title templates, by name (§S.19): the styles built in (`"built_in": true`) and
            // the saved ones (a saved one of a built-in style's name in its place).
            ("GET", "/api/v1/title_templates") => {
                let mut all = rules::builtin_templates();
                all.extend(this.saved_templates());
                let mut all = Value::Object(all);
                hide_addresses(&mut all);
                Response::json(all.to_string()).with("Cache-Control", "no-store")
            }
            // The filters, their settings, ranges and defaults (§S.17).
            ("GET", "/api/v1/filters_schema") => {
                Response::json(crate::filter::schema_json().to_string())
            }
            // The font families titles can use.
            ("GET", "/api/v1/fonts") => {
                Response::json(json!({"fonts": this.sw.font_families()}).to_string())
            }
            ("GET", "/api/v1/multiview.jpg") => match this.sw.multiview_jpeg() {
                Some(j) => Response::ok("image/jpeg", j.as_slice().to_vec())
                    .with("Cache-Control", "no-store"),
                // The first one is drawn within a frame or two of being asked for.
                None => Response::json_err("503 Service Unavailable", "starting"),
            },
            // This machine's screens and the outputs they can show (idn-display §D.3).
            ("GET", "/api/v1/screens") => {
                let outputs: Vec<Value> = this
                    .sw
                    .outputs()
                    .into_iter()
                    .map(|(kind, name, _)| json!({"kind": kind, "name": name}))
                    .collect();
                match this.displays.list() {
                    Ok(mut l) => {
                        l["outputs"] = Value::Array(outputs);
                        Response::json(l.to_string())
                    }
                    Err(e) => Response::json(
                        json!({"screens": [], "error": e, "outputs": outputs}).to_string(),
                    ),
                }
            }
            // The sound's levels (§S.24).
            ("GET", "/api/v1/meters") => Response::json(this.sw.meters().to_string()),
            // The monitor's sound for Listen: from frame ?from=N, waiting up to 0.2 s; the
            // first frame's number (8 bytes, little-endian), then 16-bit stereo at the
            // switcher's rate (the X-IDN-Rate header: 44100, 48000 or 96000; §N.40).
            ("GET", "/api/v1/monitor/listen") => {
                let from = r.param("from").and_then(|v| v.parse().ok()).unwrap_or(0);
                let (first, pcm) = this.sw.monitor_listen(from, Duration::from_millis(200));
                let mut body = Vec::with_capacity(8 + pcm.len() * 2);
                body.extend_from_slice(&first.to_le_bytes());
                for v in pcm {
                    body.extend_from_slice(&v.to_le_bytes());
                }
                let mut resp = Response::ok("application/octet-stream", body);
                resp.headers
                    .push(("Cache-Control".into(), "no-store".into()));
                resp.headers
                    .push(("X-IDN-Rate".into(), this.sw.rate().to_string()));
                resp
            }
            _ => return None,
        })
    }
}

pub(super) use crate::show::ADMIN_COMMANDS;

/// Whether `who` may run `cmd`: a read-only caller none, an administrator's command only as
/// [`admin_permits`] says.
fn may_run(who: &Who, cmd: &str) -> Result<(), String> {
    who.may_change().map_err(str::to_owned)?;
    admin_permits(who, cmd)
}

/// Whether `who` may run `cmd` of [`ADMIN_COMMANDS`]: this machine (`local`), the hosting
/// program and a login with the switcher's own password may; a site token (any scope) may
/// not.
pub(super) fn admin_permits(who: &Who, cmd: &str) -> Result<(), String> {
    use idn_web::Via;
    if !ADMIN_COMMANDS.contains(&cmd) || matches!(who.via, Via::Local | Via::LanPassword) {
        return Ok(());
    }
    Err(format!(
        "{cmd}: a setting for this machine or the switcher's password (an administrator's), not a site token"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client tells what isn't there, and what can't be now, from a request that is wrong.
    #[test]
    fn a_refusal_has_its_status_and_code() {
        for (text, status, code) in [
            ("no input \"Cam\"", "404 Not Found", Code::NotFound),
            ("input: no such input", "404 Not Found", Code::NotFound),
            ("no stream 9", "404 Not Found", Code::NotFound),
            ("nothing to undo", "409 Conflict", Code::Conflict),
            (
                "the inputs' settings are being changed (filters): save the setup again",
                "409 Conflict",
                Code::Conflict,
            ),
            (
                "not while it streams or records: stop them first",
                "409 Conflict",
                Code::Conflict,
            ),
            ("no command \"x\"", "400 Bad Request", Code::BadRequest),
            (
                "cut: no such field \"id\"",
                "400 Bad Request",
                Code::BadRequest,
            ),
            ("channels: 1 to 8", "400 Bad Request", Code::BadRequest),
        ] {
            let r = refusal_of(text.to_owned());
            assert_eq!((r.status, r.code, r.why.as_str()), (status, code, text));
        }
    }
}
