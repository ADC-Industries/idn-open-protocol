//! The person at the machine: a session's notice where no desktop worker shows it, and the
//! chat both ways.

use super::*;
use idn_open_protocol::trust::check_remote_text;

/// Where the Node reports a session's notice and the chat when no desktop worker shows
/// them: [`LogStation`] logs the notice (the notice itself is the worker's, or the
/// Node's own when it runs in the person's session) and keeps chat for the local API to
/// hand to a helper when it starts (so a message waits for a login).
pub trait Station: Send + Sync {
    /// A session started or ended: show or hide the banner ("`<user>` is viewing" or
    /// "controlling"), unless `notify` is false (a silent session shows nothing).
    fn session(&self, session: &str, user: &str, controlling: bool, notify: bool, on: bool);
    /// A chat message to the operator.
    fn chat(&self, from: &str, text: &str);
}

/// The default [`Station`]: logs the banner, queues chat for the local API.
#[derive(Default)]
pub struct LogStation {
    pending: Mutex<Vec<ChatMessage>>,
}

/// A chat message kept for the operator (idn-site-manager.md §SM.10.5).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatMessage {
    pub from: String,
    pub text: String,
    pub time_ms: i64,
}

impl LogStation {
    /// The chat messages waiting (and clears them): the helper polls this at login.
    pub fn take_pending(&self) -> Vec<ChatMessage> {
        std::mem::take(&mut self.pending.lock_ok())
    }
}

impl Station for LogStation {
    fn session(&self, _session: &str, user: &str, controlling: bool, notify: bool, on: bool) {
        if notify {
            idn_open_protocol::log::log(&format!(
                "remote: {user} {} {}",
                if controlling {
                    "is controlling"
                } else {
                    "is viewing"
                },
                if on { "(session started)" } else { "ended" }
            ));
        }
    }
    fn chat(&self, from: &str, text: &str) {
        // (Kept for a helper not connected yet: the newest 100, 4000 characters each; it
        // grew with every message, up to 2 MB each.)
        let text: String = text.chars().take(4000).collect();
        idn_open_protocol::log::log(&format!("remote: chat from {from}: {text}"));
        let mut pending = self.pending.lock_ok();
        pending.push(ChatMessage {
            from: from.chars().take(64).collect(),
            text,
            time_ms: wire::now_ms(),
        });
        let extra = pending.len().saturating_sub(100);
        pending.drain(..extra);
    }
}

#[derive(Deserialize)]
struct ChatBody {
    #[serde(default)]
    from: String,
    text: String,
}

impl Remote {
    pub(super) fn chat(&self, payload: &[u8]) -> io::Result<serde_json::Value> {
        let b: ChatBody = serde_json::from_slice(payload).map_err(bad_request)?;
        check_remote_text("the chat message", &b.text).map_err(too_large)?;
        let from = if b.from.is_empty() {
            "support"
        } else {
            &b.from
        };
        // The desktop worker shows it on the station when connected (Windows: there is no
        // chat window elsewhere yet); otherwise it is kept for the local API.
        match self.worker() {
            Some(worker) if cfg!(windows) => worker.chat(from, &b.text),
            _ => self.station.chat(from, &b.text),
        }
        Ok(serde_json::json!({ "shown": true }))
    }

    /// The operator's reply from the station's chat window (idn-site-manager.md §SM.10.5): sent up to the Site
    /// Manager, which audits it and publishes it on `idn/site/events`.
    /// It goes back the way the last request came (the link, or the trust connection of
    /// a machine with no link: the Node's membership now, [`set_trust_source`]); the link
    /// before any came, or when the machine is no longer on a site's trust connection. A
    /// reply over [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) is
    /// refused.
    ///
    /// [`set_trust_source`]: Remote::set_trust_source
    pub fn chat_reply(&self, text: &str) -> io::Result<()> {
        check_remote_text("the chat reply", text).map_err(too_large)?;
        let v = serde_json::json!({ "user": "station", "text": text, "to_station": false });
        let last = self.last_way.lock_ok().clone();
        let via = match last {
            Some(LastWay::Trust(was)) => {
                let source = self.trust_source.lock_ok().clone();
                match source {
                    Some(now) => now(),
                    None => was.upgrade(),
                }
                .map(Uplink::Trust)
            }
            _ => None,
        }
        .unwrap_or_else(|| Uplink::Link(self.node.clone()));
        via.send("audit.chat", serde_json::to_vec(&v).unwrap_or_default());
        Ok(())
    }
}
