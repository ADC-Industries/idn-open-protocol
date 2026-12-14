//! rclone run as its own program (`rclone rcd`), kept running ([`idn_common::supervisor::Keeper`]),
//! and its remote-control API: JSON over HTTP on this machine only (`127.0.0.1`), behind a
//! user and a password made for this run and given in its environment (not on its command
//! line, which other users of the machine can read).

use idn_common::supervisor::{ChildSpec, Keeper};
use serde_json::{Value, json};
use std::io;
use std::path::Path;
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
    auth: String,
}

impl Rclone {
    /// rclone started (the pinned one, [`crate::rclone_path`], checked), its config and
    /// cache in `work` (made if missing), once it answers.
    pub fn start(work: &Path) -> io::Result<Rclone> {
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
        let spec = ChildSpec::new(prog)
            .args([
                "rcd".to_owned(),
                format!("--rc-addr=127.0.0.1:{port}"),
                format!("--config={}", config.display()),
                format!("--cache-dir={}", work.join("cache").display()),
                "--log-level=NOTICE".to_owned(),
                "--use-mmap".to_owned(),
            ])
            .foreign()
            .env("RCLONE_RC_USER", "idn")
            .env("RCLONE_RC_PASS", &pass)
            .log_as("rclone");
        let r = Rclone {
            keeper: Some(Keeper::start(spec)),
            port,
            auth: format!("Basic {}", idn_common::text::base64(format!("idn:{pass}"))),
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

    /// Calls `method` (`sync/sync`, `job/status`…) with `params`: its answer, or its error.
    pub fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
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
            return Err(io::Error::other(format!("rclone {method}: {why}")));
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

/// A port free on `127.0.0.1` now.
fn free_port() -> io::Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}
