//! The Node's own GETs (`GET /api/v1/…`), for a session that is logged in (`ok`) or not,
//! on this machine or the network (`lan`).

use super::*;

impl State {
    /// The API's own GETs, for a logged-in (or token) session (`ok`) or not; the changes
    /// are commands (panel/commands.rs) through the shared API front.
    pub(super) fn route(&self, r: Request, ok: bool, lan: bool) -> Response {
        match (r.method.as_str(), r.path.as_str()) {
            (_, p) if p.starts_with("/api/") && !ok => {
                refused::http("401 Unauthorized", Code::NotSignedIn.why("not logged in"))
            }
            // The panel's audit (idn-site-manager.md §SM.3.6): newest first.
            ("GET", "/api/v1/audit") => web::audit::answer(&self.audit, &r),
            ("GET", "/api/v1/status") => {
                let mut v = self.status();
                v["lan"] = Value::Bool(lan);
                Response::json(v.to_string())
            }
            // What is wrong on the machine now, every program's in one list (§N.41.3).
            ("GET", "/api/v1/faults") => Response::json(
                serde_json::to_string(&self.core.faults()).unwrap_or_default(),
            ),
            // The transmitters' levels for the matrix's meters, while it watches
            // (idn-routing.md §A.15): `{"tx": {name: [dB, …]}}`.
            ("GET", "/api/v1/levels") => Response::json(
                serde_json::json!({
                    "tx": idn_open_protocol::node::meters::levels_json(&self.core.levels_element())
                })
                .to_string(),
            ),
            ("GET", "/api/v1/logs") => match r.param("app") {
                None => Response::json(
                    json!({"programs": self.core.program_logs().iter().map(|(a, p)| json!({"app": a, "file": p.display().to_string()})).collect::<Vec<_>>()})
                        .to_string(),
                ),
                Some(app) => {
                    let n = r.param("lines").and_then(|v| v.parse().ok()).unwrap_or(200);
                    match self.core.program_log_tail(app, n) {
                        Some(l) => Response::json(json!({"app": app, "lines": l}).to_string()),
                        None => refused::http("404 Not Found", Code::NotFound.why("no log for that program")),
                    }
                }
            },
            _ => refused::http("404 Not Found", Code::NotFound.why("not found")),
        }
    }
}
