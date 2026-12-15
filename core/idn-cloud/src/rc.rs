//! rclone run as its own program (`rclone rcd`), kept running ([`idn_common::supervisor::Keeper`]),
//! and its remote-control API: JSON over HTTP on this machine only (`127.0.0.1`), behind a
//! user and a password made for this run and given in its environment (not on its command
//! line, which other users of the machine can read).
//!
//! The speed it may take is given on its command line ([`Rclone::start_with`]), so it
//! holds again after rclone was started afresh under its user: a speed set in a call would
//! be gone then.
//!
//! Its port is free when chosen, then let go of for rclone to take: another program may
//! take it first, or after rclone ended, before it is started again. A call carries the
//! password and the remote's sign-in, so one is made only while this run of rclone has
//! said it listens on that port ([`serving_line`]); while it does, the port is its own.

use idn_common::supervisor::{ChildSpec, Event, Keeper};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long a start waits for rclone to answer.
const START_WAIT: Duration = Duration::from_secs(15);
/// The longest one call to rclone waits (a long job runs with `_async`, looked at in
/// short calls).
const CALL_WAIT: Duration = Duration::from_secs(120);

/// rclone running, and the way to its remote-control API.
pub struct Rclone {
    keeper: Option<Keeper>,
    port: u16,
    /// This run of rclone said it listens on `port` (cleared as it starts and ends).
    serving: Arc<AtomicBool>,
    auth: String,
    work: PathBuf,
}

/// Whether `limit` is a speed as rclone writes it (`5M`, `500k`, `1M:off`), or empty (none).
pub fn limit_ok(limit: &str) -> bool {
    limit
        .trim()
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':'))
}

impl Rclone {
    /// rclone started (the pinned one, [`crate::rclone_path`], checked), its config and
    /// cache in `work` (made if missing), once it answers; no speed limit.
    pub fn start(work: &Path) -> io::Result<Rclone> {
        Rclone::start_with(work, "")
    }

    /// [`Rclone::start`], its transfers (up and down) at most `limit` a second, as rclone
    /// writes it (`5M`; empty: no limit).
    pub fn start_with(work: &Path, limit: &str) -> io::Result<Rclone> {
        let limit = limit.trim();
        if !limit_ok(limit) {
            return Err(idn_common::err::invalid_input(
                "limit: as rclone writes it (5M, 500k), or empty",
            ));
        }
        let prog = crate::rclone_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, crate::NOT_INSTALLED))?;
        crate::checked(&prog)?;
        std::fs::create_dir_all(work.join("cache"))?;
        // (An empty config of its own: remotes come in each call, never from the
        // machine's own rclone setup.)
        let config = work.join("rclone.conf");
        if !config.exists() {
            idn_common::fsutil::write_private(&config, b"")?;
        }
        let port = free_port()?;
        let pass = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<16>());
        let mut args = vec![
            "rcd".to_owned(),
            format!("--rc-addr=127.0.0.1:{port}"),
            format!("--config={}", config.display()),
            format!("--cache-dir={}", work.join("cache").display()),
            "--log-level=NOTICE".to_owned(),
            "--use-mmap".to_owned(),
        ];
        if !limit.is_empty() {
            args.push(format!("--bwlimit={limit}"));
        }
        let serving = Arc::new(AtomicBool::new(false));
        let seen = serving.clone();
        let spec = ChildSpec::new(prog)
            .args(args)
            .foreign()
            .env("RCLONE_RC_USER", "idn")
            .env("RCLONE_RC_PASS", &pass)
            .log_as("rclone")
            .watch(move |_, e| match e {
                Event::Started | Event::Ended { .. } => seen.store(false, Ordering::SeqCst),
                Event::Line { text, .. } if serving_line(text, port) => {
                    seen.store(true, Ordering::SeqCst)
                }
                Event::Line { .. } => {}
            });
        let r = Rclone {
            keeper: Some(Keeper::start(spec)),
            port,
            serving,
            auth: format!("Basic {}", idn_common::text::base64(format!("idn:{pass}"))),
            work: work.to_owned(),
        };
        let end = Instant::now() + START_WAIT;
        loop {
            match r.call("rc/noopauth", &json!({})) {
                Ok(_) => return Ok(r),
                Err(e) if Instant::now() >= end => {
                    let line = r.state_line();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("rclone didn't start ({e}){line}"),
                    ));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// Its last line, as `: LINE` (or nothing).
    fn state_line(&self) -> String {
        self.keeper
            .as_ref()
            .map(|k| k.state().line)
            .filter(|l| !l.is_empty())
            .map(|l| format!(": {l}"))
            .unwrap_or_default()
    }

    /// Whether it is running now.
    pub fn running(&self) -> bool {
        self.keeper.as_ref().is_some_and(|k| k.state().up)
    }

    /// Whether it stopped too often and isn't started again.
    pub fn gave_up(&self) -> bool {
        self.keeper.as_ref().is_none_or(|k| k.state().gave_up)
    }

    /// Its working folder (as given to [`Rclone::start`]).
    pub fn work(&self) -> &Path {
        &self.work
    }

    /// Calls `method` (`sync/sync`, `job/status`…) with `params`: its answer, or its error
    /// (of kind [`io::ErrorKind::NotFound`] when rclone says the file or folder isn't there;
    /// [`io::ErrorKind::NotConnected`], nothing sent, when rclone isn't running or hasn't
    /// said it listens on its port: whatever listens there may not be rclone).
    pub fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        if !(self.serving.load(Ordering::SeqCst) && self.running()) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("rclone {method}: rclone isn't listening on its port"),
            ));
        }
        let url = format!("http://127.0.0.1:{}/{method}", self.port);
        let headers = [
            ("Authorization".to_owned(), self.auth.clone()),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ];
        let body = params.to_string();
        let (status, b) = idn_web::httpc::request(
            "POST",
            &url,
            &headers,
            Some(body.as_bytes()),
            false,
            CALL_WAIT,
        )?;
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        if status != 200 {
            let why = v["error"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("HTTP {status}"));
            let kind = if not_found(status, &why) {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            return Err(io::Error::new(kind, format!("rclone {method}: {why}")));
        }
        Ok(v)
    }

    /// Stops it and waits for its end.
    pub fn stop(mut self) {
        if let Some(k) = self.keeper.take() {
            k.stop();
        }
    }
}

impl Drop for Rclone {
    fn drop(&mut self) {
        if let Some(k) = self.keeper.take() {
            k.stop();
        }
    }
}

/// Whether an error answer (HTTP `status`, rclone's `error`) says a file or folder isn't
/// there: rclone answers those with 404, and says "object not found" or "directory not
/// found". Never a refused sign-in ([`refused`]), whatever else it says: a wrong key must
/// not read as an empty folder.
fn not_found(status: u16, why: &str) -> bool {
    !refused(why)
        && (status == 404
            || why.contains("object not found")
            || why.contains("directory not found"))
}

/// Whether rclone's error says the remote refused the sign-in or the access (an S3 store's
/// 403 and its codes, an expired or withdrawn Google sign-in).
pub fn refused(why: &str) -> bool {
    const SAID: &[&str] = &[
        "status code: 403",
        "status code: 401",
        "Error 403",
        "Error 401",
        "HTTP 403",
        "HTTP 401",
        "Forbidden",
        "Unauthorized",
        "AccessDenied",
        "SignatureDoesNotMatch",
        "InvalidAccessKeyId",
        "InvalidToken",
        "ExpiredToken",
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
    ];
    SAID.iter().any(|s| why.contains(s))
}

/// Whether rclone's line `text` says it listens on `127.0.0.1:port` (`Serving remote
/// control on http://127.0.0.1:PORT/`): written once it holds the port.
fn serving_line(text: &str, port: u16) -> bool {
    let Some(at) = text.find("Serving remote control on ") else {
        return false;
    };
    let addr = format!("127.0.0.1:{port}");
    // (The address alone or in a list: `http://…/` or `[http://…/]`.)
    text[at..].split_whitespace().any(|w| {
        w.trim_matches(|c| matches!(c, '[' | ']' | '"' | ','))
            .trim_start_matches("http://")
            .trim_end_matches('/')
            == addr
    })
}

/// A port free on `127.0.0.1` now.
fn free_port() -> io::Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_counts_as_not_there() {
        assert!(not_found(404, ""));
        assert!(not_found(500, "directory not found"));
        assert!(not_found(500, "object not found"));
        assert!(!not_found(500, "couldn't connect"));
        // A refused sign-in is never "not there".
        assert!(!not_found(
            404,
            "directory not found: SignatureDoesNotMatch: status code: 403"
        ));
        assert!(!not_found(500, "AccessDenied: Access Denied"));
        assert!(refused(
            "oauth2: \"invalid_grant\" \"Token has been expired or revoked.\""
        ));
        assert!(!refused("object not found"));
    }

    #[test]
    fn listening_as_rclone_says_it() {
        let l = "2026/01/02 03:04:05 NOTICE: Serving remote control on http://127.0.0.1:5572/";
        assert!(serving_line(l, 5572));
        // Another port (one that starts alike too), or another line: not it.
        assert!(!serving_line(l, 557));
        assert!(!serving_line(l, 55720));
        assert!(!serving_line(
            "ERROR: Failed to start remote control: listen tcp 127.0.0.1:5572: bind",
            5572
        ));
        assert!(!serving_line("", 5572));
        // The address in a list, as newer versions write it.
        assert!(serving_line(
            "NOTICE: Serving remote control on [http://127.0.0.1:5572/]",
            5572
        ));
    }

    #[test]
    fn speeds_as_rclone_writes_them() {
        assert!(limit_ok(""));
        assert!(limit_ok("5M"));
        assert!(limit_ok("1M:off"));
        assert!(!limit_ok("5M --config=x"));
    }
}
