//! A Google Drive sign-in from a page whose browser isn't on this machine ("paste-back"):
//! rclone's own sign-in (`rclone authorize drive`) is started here; its first address is
//! followed here to Google's consent page, which the person opens in their browser; when
//! they agree, Google sends their browser to an address on *their* machine
//! (`http://127.0.0.1:53682/?state=…&code=…`) that doesn't open: they paste it back, and
//! it is opened here instead, where rclone waits for it, takes the code and gives the
//! sign-in ([`SignIn::finish`]).
//!
//! The sign-in asks only for `drive.file`: rclone sees only what IDN made in the Drive.
//! (A service account needs no sign-in: its key is set in the destination itself,
//! [`crate::Remote::Drive`]'s `service_account`.)

use idn_common::sync::LockOk as _;
use std::io::{self, BufRead as _};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where rclone waits for Google's answer on this machine.
const LOCAL: &str = "http://127.0.0.1:53682/";
/// How long the start waits for rclone's first address.
const START_WAIT: Duration = Duration::from_secs(20);
/// How long the finish waits for the sign-in.
const FINISH_WAIT: Duration = Duration::from_secs(60);

/// A sign-in under way.
pub struct SignIn {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
    consent: String,
}

/// The JSON rclone takes after `authorize drive` for what to ask (unpadded URL-safe
/// base64): the scope only. A church's own Google client goes in the environment
/// ([`client_env`]), never on the command line, which other users of the machine can read.
fn blob() -> String {
    let v = serde_json::json!({ "scope": "drive.file" });
    idn_common::text::base64(v.to_string())
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// A church's own Google client (none: rclone's), as rclone's sign-in reads it from its
/// environment (the Drive backend's options as `RCLONE_DRIVE_*`).
fn client_env(client_id: &str, client_secret: &str) -> Vec<(&'static str, String)> {
    if client_id.is_empty() {
        return Vec::new();
    }
    vec![
        ("RCLONE_DRIVE_CLIENT_ID", client_id.to_owned()),
        ("RCLONE_DRIVE_CLIENT_SECRET", client_secret.to_owned()),
    ]
}

impl SignIn {
    /// Starts a sign-in (one at a time on a machine): Google's consent page's address
    /// is [`SignIn::consent_url`].
    pub fn start(client_id: &str, client_secret: &str) -> io::Result<SignIn> {
        let prog = crate::rclone_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, crate::NOT_INSTALLED))?;
        crate::checked(&prog)?;
        let mut cmd = Command::new(prog);
        cmd.args(["authorize", "drive", &blob(), "--auth-no-open-browser"])
            .envs(client_env(client_id, client_secret))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        idn_common::supervisor::only_given_idn_env(&mut cmd);
        let mut child = idn_common::supervisor::spawn_owned(&mut cmd)?;
        let lines = Arc::new(Mutex::new(Vec::new()));
        for out in [
            child
                .stdout
                .take()
                .map(|o| Box::new(o) as Box<dyn io::Read + Send>),
            child
                .stderr
                .take()
                .map(|o| Box::new(o) as Box<dyn io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let lines = lines.clone();
            let _ = std::thread::Builder::new()
                .name("idn-drive-signin".into())
                .spawn(move || {
                    for l in io::BufReader::new(out).lines().map_while(Result::ok) {
                        lines.lock_ok().push(l);
                    }
                });
        }
        let mut s = SignIn {
            child,
            lines,
            consent: String::new(),
        };
        let first = s.wait_for(START_WAIT, |ls| {
            ls.iter().find_map(|l| {
                let at = l.find(&format!("{LOCAL}auth?"))?;
                Some(l[at..].split_whitespace().next()?.to_owned())
            })
        })?;
        // (The first address only sends the browser on to Google's page: followed here.)
        s.consent = idn_web::httpc::redirect_of(&first, Duration::from_secs(10))?
            .ok_or_else(|| io::Error::other("rclone's sign-in didn't lead to Google"))?;
        Ok(s)
    }

    /// Google's consent page: to open in the person's browser.
    pub fn consent_url(&self) -> &str {
        &self.consent
    }

    /// The address the person's browser was sent to after they agreed (pasted back):
    /// the sign-in rclone gives (JSON, for [`crate::Remote::Drive`]'s `token`).
    pub fn finish(mut self, pasted: &str) -> io::Result<String> {
        let pasted = pasted.trim();
        let query = pasted
            .split_once('?')
            .map(|(_, q)| q)
            .filter(|q| q.contains("code=") && q.contains("state="))
            .ok_or_else(|| {
                idn_common::err::invalid_input(
                    "paste the whole address the browser went to after agreeing (it starts with http://127.0.0.1:53682/?state=)",
                )
            })?;
        let _ = idn_web::httpc::request(
            "GET",
            &format!("{LOCAL}?{query}"),
            &[],
            None,
            false,
            Duration::from_secs(30),
        )?;
        let token = self.wait_for(FINISH_WAIT, |ls| {
            let start = ls.iter().position(|l| l.contains("--->"))?;
            let end = ls[start..]
                .iter()
                .position(|l| l.contains("<---End paste"))?
                + start;
            let mut t = String::new();
            for l in &ls[start..=end] {
                let l = l.split("--->").last().unwrap_or(l);
                let l = l.split("<---End paste").next().unwrap_or(l);
                t.push_str(l.trim());
            }
            Some(t)
        })?;
        serde_json::from_str::<serde_json::Value>(&token)
            .ok()
            .filter(|v| v.is_object())
            .ok_or_else(|| io::Error::other("rclone's sign-in wasn't readable"))?;
        Ok(token)
    }

    /// Waits up to `wait` for `found` to find something in rclone's lines; an error with
    /// its last line when it ends or the time is up first.
    fn wait_for<T>(
        &mut self,
        wait: Duration,
        found: impl Fn(&[String]) -> Option<T>,
    ) -> io::Result<T> {
        let end = Instant::now() + wait;
        loop {
            if let Some(t) = found(&self.lines.lock_ok()) {
                return Ok(t);
            }
            let ended = self.child.try_wait().ok().flatten().is_some();
            if ended || Instant::now() >= end {
                // (Its last lines read first.)
                std::thread::sleep(Duration::from_millis(200));
                if let Some(t) = found(&self.lines.lock_ok()) {
                    return Ok(t);
                }
                let last = self.lines.lock_ok().last().cloned().unwrap_or_default();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "rclone's sign-in {}: {last}",
                        if ended { "ended" } else { "took too long" }
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for SignIn {
    fn drop(&mut self) {
        idn_common::cmd::kill_all(&mut self.child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_rclone_is_asked_for() {
        // {"scope":"drive.file"}
        assert_eq!(blob(), "eyJzY29wZSI6ImRyaXZlLmZpbGUifQ");
        assert!(client_env("", "").is_empty());
        let env = client_env("id", "secret");
        assert!(env.contains(&("RCLONE_DRIVE_CLIENT_SECRET", "secret".to_owned())));
    }
}
