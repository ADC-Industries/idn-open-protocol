//! The desk's API front: the shared engine front (`web::engine`, as the switcher's and
//! the display service's) with what is the desk's own: a bus's or an IEM mix's token
//! sees and changes its part only (§M.25, §M.26), a locked desk refuses changes (423,
//! §M.11), `plugins_scan` answers with the list, and the desk's own pages.

use super::*;
use idn_common::code::Code;
use idn_web::engine::{Engine, Refusal, StateText, Turn};
use idn_web::{Request, Response, Who};

impl Console {
    /// Whether `text`, a command's error, says that a saved file can't be read.
    fn says_unread(&self, text: &str) -> bool {
        let unread = self.shared.unread.lock_ok();
        unread.values().any(|why| text.contains(why.as_str()))
    }

    /// `e`, why a command or a read was refused, with its status and code: a saved file
    /// that can't be read 503 `busy`; nothing such 404 `not_found`; the same work under way
    /// 409 `busy`; right, but not as things are now 409 `conflict`; else 400.
    fn refusal(&self, cmd: &str, e: String) -> Refusal {
        // (An edit list's step on a stale `rev`, §M.37: the client reads the list again. A
        // change refused while an export runs, §M.33.)
        if cmd == "edit" && e.starts_with("stale (") || e.ends_with(render::BUSY) {
            return Refusal::new("409 Conflict", e);
        }
        if self.says_unread(&e) {
            return Refusal::coded("503 Service Unavailable", Code::Busy.why(e));
        }
        match said(&e) {
            Some(Code::NotFound) => Refusal::coded("404 Not Found", Code::NotFound.why(e)),
            Some(c) => Refusal::coded("409 Conflict", c.why(e)),
            None => e.into(),
        }
    }
}

/// What the desk's own texts say: nothing such, busy, or not as things are now.
fn said(e: &str) -> Option<Code> {
    const NOTHING_SUCH: &[&str] = &[
        "no such channel",
        "no such bus",
        "no such mute group",
        "no such DCA",
        "no such preset",
        "no such snapshot",
        "no such plugin",
        "no such export",
        "no recording \"",
        "no recording here",
        "no list of that name",
        "no peaks: ",
        "no marker ",
        "no track ",
        "no endpoint ",
        "no starter ",
        "no receiver ",
        "no transmitter on input ",
        "no IEM mix ",
        "no IEM session ",
    ];
    const NOT_NOW: &[&str] = &[
        render::EDIT_BUSY,
        render::RECORDING,
        render::NO_RECORDING,
        state::ANALYZERS_FULL,
        player::BUSY_PLAYER,
        edit::NONE_OPEN,
        "already recording",
        "already playing",
        "not recording",
        "not while it records",
        "no soundcheck loaded",
        "no recording is loaded",
        "no tracks loaded",
        "no export is under way",
        "nothing to undo",
        "nothing to redo",
        "noise learning: ",
    ];
    let starts = |l: &[&str]| l.iter().any(|t| e.starts_with(t));
    if e.starts_with("busy: ") {
        Some(Code::Busy)
    } else if starts(NOT_NOW) {
        Some(Code::Conflict)
    } else if starts(NOTHING_SUCH) || e.contains(" has no edit list ") {
        Some(Code::NotFound)
    } else {
        None
    }
}

/// When a client's or a control's command is done: a recording's start and its end wait for
/// its disk, so behind the commands sent after them; what is done with recordings keeps its
/// place after those two, and so does the track player, which a soundcheck excludes.
pub(crate) fn turn_of(cmd: &str) -> Turn {
    let with_recordings = markers::is_marker_command(cmd)
        || moves::is_moves_command(cmd)
        || edit::is_edit_command(cmd)
        || player::is_player_command(cmd)
        || cmd.starts_with("recording_")
        || cmd.starts_with("soundcheck")
        || matches!(
            cmd,
            "snapshot_from_recording" | "peaks_make" | "render" | "render_cancel"
        );
    match cmd {
        "record_start" | "record_stop" => Turn::Behind,
        _ if with_recordings => Turn::AfterThose,
        _ => Turn::Now,
    }
}

impl Engine for Console {
    fn change_header(&self) -> &'static str {
        idn_web::guard::DESK.header
    }

    fn audit(&self) -> &idn_web::audit::Audit {
        &self.audit
    }

    fn http_sequencer(&self) -> &Mutex<idn_web::events::Sequencer> {
        &self.http_seq
    }

    fn version(&self) -> u64 {
        Console::version(self)
    }

    fn wait_change(&self, after: u64, timeout: Duration) {
        Console::wait_change(self, after, timeout);
    }

    /// A bus token's: its bus alone (§M.25); an IEM mix's: its mix (§M.26).
    fn state_for(&self, who: &Who) -> Value {
        Console::state_for(self, who)
    }

    /// The whole desk's state made once for every client that asks within a tick with
    /// nothing changed since (each built all of it for itself); the desk's clock in it is
    /// always the one now, for what is placed by it.
    fn state_text(&self, who: &Who) -> StateText {
        const CLOCK: &str = "samples_run";
        if scoped::limited(who) {
            return StateText::of(self.state_for(who), &[]);
        }
        let asked = self.version();
        // (Held while it is made: who asks meanwhile waits for it, not making another.)
        let mut kept = self.shared.state_text.lock_ok();
        if let Some((version, at, st)) = &*kept
            && *version >= asked
            && at.elapsed() < idn_web::events::TICK
        {
            let now = self.shared.behind.samples_run();
            return st.clone().with(CLOCK, json!(now));
        }
        // (The version read before the state: it holds every change up to it.)
        let (version, at) = (self.version(), Instant::now());
        let st = StateText::of(self.state(), &[CLOCK]);
        *kept = Some((version, at, st.clone()));
        st
    }

    fn schema(&self) -> Value {
        typed::schema()
    }

    fn state_schema(&self) -> Option<Value> {
        Some(state::state_schema())
    }

    /// Read-only, or outside a bus's or an IEM mix's token.
    fn permits(&self, who: &Who, cmd: &str, body: &Value) -> Result<(), String> {
        Console::permits(self, who, cmd, body)
    }

    fn run_for(&self, who: &Who, cmd: &str, body: &Value) -> Result<Value, Refusal> {
        self.counted();
        // Locked (§M.11): nothing changes but the lock (and a musician's own IEM mix,
        // §M.26).
        if self.locked() && !works_locked(cmd) {
            self.audit
                .record(who, cmd, body, Some("the desk is locked"));
            return Err(Refusal::new("423 Locked", "the desk is locked"));
        }
        // Plugins looked for again: the list answered (§M.6).
        // (Written in the audit as every other command: it was answered before the
        // record.)
        if cmd == "plugins_scan" {
            let done = self.plugin_list(true);
            self.audit
                .record(who, cmd, body, done.as_ref().err().map(String::as_str));
            return done
                .map(|l| json!({ "plugins": l }))
                .map_err(|e| Refusal::new("503 Service Unavailable", e));
        }
        // (With the command's answer: `iem_mix_add`, `endpoint_add` and `render` the new
        // one's id, `latency_test` its measurement.)
        self.command_answer_as(who, cmd, body)
            .map_err(|e| self.refusal(cmd, e))
    }

    fn turn_of(&self, cmd: &str) -> Turn {
        turn_of(cmd)
    }

    fn settle(&self) {
        Console::settle(self);
    }

    /// The commands a client has sent by the time its channel looks are one change (§M.5): a
    /// hand on several faders sends more than the desk could take one by one.
    fn most_together(&self) -> usize {
        256
    }

    fn together(&self, run: &mut dyn FnMut()) -> Vec<(usize, Refusal)> {
        let ((), failed) = Console::together(self, run);
        (failed.into_iter())
            .map(|(n, e)| (n, self.refusal("", e)))
            .collect()
    }

    /// The typed failure events (§M.27): not to a bus's or an IEM mix's token (they are
    /// the whole desk's).
    fn pushed_events(&self, who: &Who, seen: &mut u64) -> Vec<String> {
        if scoped::limited(who) {
            *seen = self.shared.events.seq();
            return Vec::new();
        }
        self.shared.events.pushed(seen)
    }

    fn event_seq(&self) -> u64 {
        self.shared.events.seq()
    }

    /// `meters`: every 40 ms, so each of the channel's 50 ms ticks (a scoped token's: its
    /// part); `iem_meters` (idn-iem.md §I.7.1): the IEM flow's channels, `iem_meter_hz`
    /// times a second (0: looked at once a second, nothing sent). The channel keeps each
    /// topic's own schedule ([`idn_web::events::Cadence`]), so the period
    /// is 1000/hz ms exactly, not less its jitter: a phone sending commands meanwhile gets
    /// no more, a late tick no fewer. The rates are those that are whole ticks
    /// ([`crate::iem::METER_HZ_ALLOWED`]), so the messages come evenly.
    fn topic_every(&self, name: &str) -> Option<Duration> {
        match name {
            "meters" => Some(Duration::from_millis(40)),
            // The track player's place, ten times a second while it plays (§M.32).
            "player" => Some(Duration::from_millis(100)),
            "iem_meters" => {
                // (The desk's setting as mirrored: not the desk taken every tick per phone.)
                let hz = self.shared.iem_meter_hz.load(Ordering::Relaxed);
                Some(match hz {
                    0 => Duration::from_secs(1),
                    h => Duration::from_millis(1000 / u64::from(h)),
                })
            }
            _ => None,
        }
    }

    fn topic(&self, name: &str, who: &Who) -> Value {
        match name {
            "iem_meters" => self.iem_meters_for(who),
            "player" => self.player_topic_for(who),
            _ => self.meters_for(who),
        }
    }

    /// Not a bus's or an IEM mix's token: the audit is the whole desk's.
    fn audit_for(&self, who: &Who) -> Result<(), String> {
        if scoped::limited(who) {
            Err(scoped::outside_bus("the audit"))
        } else {
            Ok(())
        }
    }

    fn route(this: &Arc<Self>, r: &Request, who: &Who) -> Option<Response> {
        // A bus token (idn-site-manager.md §SM.3.5, §M.25) reads its bus's state, meters and controls (and
        // the schema); an IEM mix's token (§M.26) those and the IEM flow's description;
        // nothing else of the desk.
        if r.method == "GET"
            && scoped::limited(who)
            && !matches!(
                r.path.as_str(),
                "/api/v1/state"
                    | "/api/v1/events"
                    | "/api/v1/meters"
                    | "/api/v1/controls"
                    | "/api/v1/schema"
            )
            && !(r.path == "/api/v1/iem" && scoped::limited_to_mix(who))
        {
            let why = match &who.scope {
                idn_open_protocol::trust::token::Scope::Iem(m) => {
                    scoped::outside_mix(&m.join(","), &r.path)
                }
                _ => scoped::outside_bus(&r.path),
            };
            return Some(Response::json_err("403 Forbidden", &why));
        }
        Some(match (r.method.as_str(), r.path.as_str()) {
            // Typed failure events (§M.27), the newest first (`?n=`, 100 by default, 500
            // at most). Not a bus's or an IEM mix's token (the whole desk's).
            ("GET", "/api/v1/events/recent") => {
                let n = r
                    .param("n")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(100usize)
                    .min(500);
                Response::json(Value::Array(this.failure_events().newest(n)).to_string())
                    .with("Cache-Control", "no-store")
            }
            // The IEM flow as a phone needs it (§M.26, idn-iem.md §I.2); with `?client=`, the
            // keys of that phone's session too.
            ("GET", "/api/v1/iem") => {
                let d = match r.param("client") {
                    Some(c) => this.iem_join(who, c),
                    None => Ok(this.iem_description()),
                };
                match d {
                    Ok(d) => Response::json(d.to_string()).with("Cache-Control", "no-store"),
                    Err(e) => Response::json_err("403 Forbidden", &e),
                }
            }
            // The control limits: ranges, steps, defaults, units, choices (spec §M.5).
            ("GET", "/api/v1/controls") => Response::json(this.controls_for(who).to_string()),
            ("GET", "/api/v1/meters") => {
                Response::json(this.meters_for(who).to_string()).with("Cache-Control", "no-store")
            }
            // Plugins (§M.6): the list on this machine, a plugin's parameters. Looking again
            // is a change (POST plugins_scan): any page open on this machine could start
            // one with a GET.
            ("GET", "/api/v1/plugins") => match this.plugin_list(false) {
                Ok(l) => Response::json(json!({"plugins": l}).to_string()),
                Err(e) => Response::json_err("503 Service Unavailable", &e),
            },
            // Feedback detection (§M.31): each watched bus's rings and notches.
            ("GET", "/api/v1/feedback") => {
                Response::json(json!(this.feedback()).to_string()).with("Cache-Control", "no-store")
            }
            // The EQ analyzer: a channel's spectrum (§M.11).
            ("GET", "/api/v1/spectrum") => {
                match r.param("channel").and_then(|n| n.parse::<usize>().ok()) {
                    Some(n) => match this.spectrum(n) {
                        Ok(s) => Response::json(s.to_string()).with("Cache-Control", "no-store"),
                        Err(e) => refused(this.refusal("spectrum", e)),
                    },
                    None => Response::json_err("400 Bad Request", "channel: from 1"),
                }
            }
            // Each plugin's output level since last asked: the rack's meters.
            ("GET", "/api/v1/plugin_levels") => {
                let mut v = json!({});
                if let Some(n) = r.param("channel").and_then(|n| n.parse::<u64>().ok()) {
                    v["channel"] = json!(n);
                } else {
                    for k in ["bus", "group", "matrix", "fx"] {
                        if let Some(b) = r.param(k) {
                            v[k] = json!(b);
                        }
                    }
                }
                match this.plugin_levels(&v) {
                    Ok(l) => Response::json(l.to_string()).with("Cache-Control", "no-store"),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            // The Routing view's Network tab: the routing matrix through the IDN Node.
            // Its meters: this machine's transmitters' levels (idn-routing.md §A.15).
            ("GET", "/api/v1/routing/levels") => match this.routing_levels() {
                Ok(v) => {
                    Response::json(json!({ "tx": v }).to_string()).with("Cache-Control", "no-store")
                }
                Err(e) => Response::json_err("503 Service Unavailable", &e),
            },
            ("GET", "/api/v1/routing") => match this.routing() {
                Ok(v) => Response::json(v.to_string()).with("Cache-Control", "no-store"),
                Err(e) => Response::json_err("503 Service Unavailable", &e),
            },
            // The track player's tracks (§M.32).
            ("GET", "/api/v1/tracks") => {
                Response::json(json!({"tracks": this.tracks()}).to_string())
                    .with("Cache-Control", "no-store")
            }
            // The exports: the one under way, those waiting, the last one's end (§M.33).
            ("GET", "/api/v1/render") => {
                Response::json(this.render_state().to_string()).with("Cache-Control", "no-store")
            }
            // The recordings, newest first (§M.13), in both places (§M.34).
            ("GET", "/api/v1/recordings") => {
                Response::json(json!({"recordings": this.recordings()}).to_string())
                    .with("Cache-Control", "no-store")
            }
            // A recording's waveform data (§M.34): a track's peaks over a range.
            ("GET", "/api/v1/peaks") => match peaks_args(r) {
                Ok((rec, track, level, from, to, edit)) => {
                    match this.peaks(&rec, track, level, from, to, edit.as_deref()) {
                        Ok(v) => Response::json(v.to_string()).with("Cache-Control", "no-store"),
                        Err(e) => refused(this.refusal("peaks", e)),
                    }
                }
                Err(e) => Response::json_err("400 Bad Request", &e),
            },
            ("GET", "/api/v1/plugin_params") => {
                let mut v = json!({"index": r.param("index").and_then(|i| i.parse::<u64>().ok())});
                if let Some(n) = r.param("channel").and_then(|n| n.parse::<u64>().ok()) {
                    v["channel"] = json!(n);
                } else {
                    for k in ["bus", "group", "matrix", "fx"] {
                        if let Some(b) = r.param(k) {
                            v[k] = json!(b);
                        }
                    }
                }
                match this.plugin_params(&v) {
                    Ok(p) => Response::json(p.to_string()).with("Cache-Control", "no-store"),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            _ => return None,
        })
    }
}

/// A read refused.
fn refused(r: Refusal) -> Response {
    Response::json_refused(r.status, r.code, &r.why).with("Cache-Control", "no-store")
}

/// `GET /api/v1/peaks`'s query: `recording`, `track` (its channel number), and `level`,
/// `from`, `to` (samples) and `edit` (an edit list's name: on its timeline) when given.
type PeaksArgs = (
    String,
    usize,
    Option<u32>,
    Option<u64>,
    Option<u64>,
    Option<String>,
);

fn peaks_args(r: &Request) -> Result<PeaksArgs, String> {
    let num = |k: &str| {
        r.param(k)
            .map(|v| v.parse::<u64>().map_err(|_| format!("{k}: a whole number")))
            .transpose()
    };
    let recording = r
        .param("recording")
        .and_then(|v| idn_common::text::percent_decode(v, true))
        .filter(|v| !v.is_empty())
        .ok_or("recording: a recording's folder name")?;
    let track = num("track")?.ok_or("track: the track's channel number")?;
    let level = num("level")?.map(|l| u32::try_from(l).unwrap_or(u32::MAX));
    let edit = match r.param("edit") {
        None => None,
        Some(v) => Some(
            idn_common::text::percent_decode(v, true)
                .filter(|v| !v.is_empty())
                .ok_or("edit: an edit list's name")?,
        ),
    };
    Ok((
        recording,
        usize::try_from(track).unwrap_or(usize::MAX),
        level,
        num("from")?,
        num("to")?,
        edit,
    ))
}
