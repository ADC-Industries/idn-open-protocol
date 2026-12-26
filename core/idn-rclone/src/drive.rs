//! A Google Drive sign-in from a page whose browser isn't on this machine ("paste-back"):
//! rclone's own sign-in (`rclone authorize drive`) is started here; its first address is
//! followed here to Google's consent page, which the person opens in their browser; when
//! they agree, Google sends their browser to an address on *their* machine
//! (`http://127.0.0.1:53682/?state=…&code=…`) that doesn't open: they paste it back, and
//! it is opened here instead, where rclone waits for it, takes the code and gives the
//! sign-in ([`SignIn::finish`]). A browser on this machine does open that address: rclone
//! has the sign-in already when the address is pasted, and the finish gives it.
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
        // (A browser on this machine was sent to rclone itself: it has the sign-in, and
        // waits at that address no more. Asked again there, the finish was "connection
        // refused" with the sign-in in hand.)
        let have = pasted_in(&self.lines.lock_ok()).is_some();
        if !have {
            let asked = idn_web::httpc::request(
                "GET",
                &format!("{LOCAL}?{query}"),
                &[],
                None,
                false,
                Duration::from_secs(30),
            );
            if let Err(e) = asked {
                // (The browser's own request may be the one rclone is answering now.)
                self.wait_for(Duration::from_secs(3), pasted_in)
                    .map_err(|_| e)?;
            }
        }
        let pasted = self.wait_for(FINISH_WAIT, pasted_in)?;
        token_of(&pasted).ok_or_else(|| io::Error::other("rclone's sign-in wasn't readable"))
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
                let last = last_words(&self.lines.lock_ok());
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

/// rclone's last line for an error, with no secret in it; none of its lines once it began to
/// print the sign-in (an end between its two marks left the sign-in in the error).
fn last_words(ls: &[String]) -> String {
    if ls.iter().any(|l| l.contains("--->")) {
        return "while it gave the sign-in".into();
    }
    // (Its last line that says something: not a heading such as "Help:", and without
    // rclone's own time and level before it.)
    let said = ls
        .iter()
        .rev()
        .map(|l| plain(l))
        .find(|l| !l.is_empty() && !l.ends_with(':'));
    // (The state it expected is the sign-in's own: not shown.)
    if said.is_some_and(|l| l.contains("Expecting") && l.contains(" got ")) {
        return "the address pasted isn't this sign-in's".into();
    }
    crate::rc::hidden(said.unwrap_or(""))
}

/// A line of rclone's log without its time stamp and level (`2006/01/02 15:04:05 ERROR : `).
fn plain(line: &str) -> &str {
    let l = line.trim();
    let b = l.as_bytes();
    let stamped = b.len() > 19
        && b[4] == b'/'
        && b[7] == b'/'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b' '
        && b[..4].iter().all(u8::is_ascii_digit);
    let rest = if stamped { l[20..].trim_start() } else { l };
    // Its level: `ERROR : ` in the log's form, `NOTICE: ` in what it prints at its end.
    for mark in [" : ", ": "] {
        if let Some((level, text)) = rest.split_once(mark)
            && LEVELS.contains(&level.trim())
        {
            return text.trim();
        }
    }
    rest
}

/// rclone's log levels.
const LEVELS: [&str; 6] = ["DEBUG", "INFO", "NOTICE", "WARNING", "ERROR", "CRITICAL"];

/// What rclone printed for pasting, between its two marks, once both are there.
fn pasted_in(ls: &[String]) -> Option<String> {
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
}

/// The sign-in (JSON, an object) in what rclone printed for pasting: the sign-in itself,
/// or, asked with a [`blob`] as here, base64 (URL-safe or not, padded or not) of
/// `{"client_id", "client_secret", "token"}` whose `token` is the sign-in as text. (Only
/// the first was read: asked this way no sign-in ever finished.)
fn token_of(pasted: &str) -> Option<String> {
    let object = |t: &str| {
        serde_json::from_str::<serde_json::Value>(t)
            .ok()
            .filter(serde_json::Value::is_object)
    };
    let token_in = |v: &serde_json::Value| match &v["token"] {
        serde_json::Value::String(t) => object(t).map(|_| t.clone()),
        t @ serde_json::Value::Object(_) => Some(t.to_string()),
        _ => None,
    };
    if let Some(v) = object(pasted) {
        // (The sign-in has an `access_token`; the wrapping has a `token`.)
        return if v.get("access_token").is_some() {
            Some(pasted.to_owned())
        } else {
            token_in(&v).or_else(|| Some(pasted.to_owned()))
        };
    }
    let mut b: String = pasted
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    while !b.len().is_multiple_of(4) {
        b.push('=');
    }
    let wrapped = String::from_utf8(idn_common::text::unbase64(&b)?).ok()?;
    token_in(&object(&wrapped)?)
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

    /// An error of the sign-in never repeats the sign-in, also when rclone ended before all of
    /// it was printed.
    #[test]
    fn an_error_never_repeats_the_sign_in() {
        let ls = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let cut = ls(&["Paste the following", "--->", "eyJ0b2tlbiI6InMzY3JldCJ9"]);
        assert!(pasted_in(&cut).is_none());
        assert!(!last_words(&cut).contains("eyJ"));
        let said = last_words(&ls(&["failed: {\"access_token\": \"s3cret\"}"]));
        assert!(
            said.contains("failed") && !said.contains("s3cret"),
            "{said}"
        );
        assert_eq!(last_words(&ls(&["no network"])), "no network");
        // Its own time and level aren't repeated, and a heading isn't its last word.
        let said = last_words(&ls(&[
            "2026/01/02 15:04:05 ERROR : Failed to configure token: invalid_grant",
            "",
            "Help:",
        ]));
        assert_eq!(said, "Failed to configure token: invalid_grant");
        assert_eq!(
            last_words(&ls(&["2026/01/02 15:04:05 plain words"])),
            "plain words"
        );
        assert_eq!(last_words(&ls(&["Help: "])), "");
        let said = last_words(&ls(&["NOTICE: Fatal error: failed to get token: no code"]));
        assert_eq!(said, "Fatal error: failed to get token: no code");
        let said = last_words(&ls(&[
            "Description: Expecting \"ADqb\" got \"wrong-state\"",
        ]));
        assert!(
            !said.contains("ADqb") && said.contains("isn't this sign-in's"),
            "{said}"
        );
    }

    #[test]
    fn the_sign_in_is_read_as_rclone_prints_it() {
        let token = r#"{"access_token":"a?b>c","token_type":"Bearer","refresh_token":"r","expiry":"2026-01-01T00:00:00Z"}"#;
        // As it is.
        assert_eq!(token_of(token).as_deref(), Some(token));
        // Wrapped, as base64 of every kind, whatever the length.
        for pad in 0..4 {
            let wrapped = serde_json::json!({
                "client_id": "x".repeat(pad), "client_secret": "", "token": token
            })
            .to_string();
            let padded = idn_common::text::base64(&wrapped);
            let url = padded.replace('+', "-").replace('/', "_");
            for b in [
                padded.clone(),
                padded.trim_end_matches('=').to_owned(),
                url.clone(),
                url.trim_end_matches('=').to_owned(),
            ] {
                assert_eq!(token_of(&b).as_deref(), Some(token), "{b}");
            }
        }
        // Wrapped and not coded.
        let plain = serde_json::json!({"client_id": "", "token": token}).to_string();
        assert_eq!(token_of(&plain).as_deref(), Some(token));
        for bad in ["", "nothing", "e30", "[1]", "eyJ0b2tlbiI6MX0"] {
            assert_eq!(token_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn what_rclone_printed_is_found_between_its_marks() {
        let ls = |t: &[&str]| t.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>();
        assert_eq!(pasted_in(&ls(&["Paste the following", "abc--->"])), None);
        assert_eq!(
            pasted_in(&ls(&["x", "--->", "eyJ0", "b2tl", "<---End paste", "y"])).as_deref(),
            Some("eyJ0b2tl")
        );
        assert_eq!(
            pasted_in(&ls(&["---> {\"a\":1} <---End paste"])).as_deref(),
            Some("{\"a\":1}")
        );
    }
}
