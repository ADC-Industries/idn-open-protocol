//! A channel's programs, `idn-codec` started next to the Site Manager and again if they
//! end, each with a token of its own on the WebSocket (§V.9, §V.10):
//! - an IEM channel's feed (`voice-feed SOURCE`): its source's sound, always;
//! - a Walkie-Talkie channel's talk source (`voice-feed SOURCE --vox ID`): talking while
//!   it has sound (the desk's talkback);
//! - a channel made an IDN source (`voice-out --name "Voice NAME"`): listening, its
//!   talkers mixed as a source's sound.

use crate::VoiceConfig;
use crate::hub::Program;
use crate::model::{Channel, Kind};
use idn_common::supervisor::{ChildSpec, Keeper};
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One program: its arguments (what it is), token, and the keeper running it (`None`: it
/// can't run here, `missing` says why).
struct Prog {
    args: Vec<String>,
    token: String,
    name: String,
    keeper: Option<Keeper>,
    missing: Option<String>,
}

impl Prog {
    /// How it is doing, in words.
    fn state(&self) -> String {
        let Some(k) = &self.keeper else {
            return self.missing.clone().unwrap_or_default();
        };
        let st = k.state();
        if st.up {
            return "running".into();
        }
        let again = st
            .again_in_s
            .map(|s| format!("; starting again in {s} s"))
            .unwrap_or_default();
        if st.line.is_empty() {
            format!("ended{again}")
        } else {
            format!("ended: {}{again}", st.line)
        }
    }
}

pub struct Feeds {
    cfg: Arc<VoiceConfig>,
    progs: Mutex<HashMap<(u32, Key), Prog>>,
}

/// The program kinds, as map keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Feed,
    Vox,
    Out,
}

impl Key {
    fn program(self) -> Program {
        match self {
            Key::Feed => Program::Feed,
            Key::Vox => Program::Vox,
            Key::Out => Program::Out,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Key::Feed => "feed",
            Key::Vox => "talk source",
            Key::Out => "as a source",
        }
    }
}

/// The programs a channel asks for: (kind, arguments, its name on the WebSocket).
fn wanted(c: &Channel) -> Vec<(Key, Vec<String>, String)> {
    let mut v = Vec::new();
    match &c.kind {
        Kind::Iem { source } => v.push((
            Key::Feed,
            vec!["voice-feed".into(), source.clone()],
            format!("{source} (feed)"),
        )),
        Kind::Walkie { .. } => {
            if let Some(s) = c.talk_source.as_deref().filter(|s| !s.trim().is_empty()) {
                v.push((
                    Key::Vox,
                    vec![
                        "voice-feed".into(),
                        s.to_owned(),
                        "--vox".into(),
                        c.id.to_string(),
                    ],
                    s.to_owned(),
                ));
            }
        }
    }
    if c.as_source {
        let name = format!("Voice {}", c.name);
        v.push((
            Key::Out,
            vec!["voice-out".into(), "--name".into(), name.clone()],
            format!("{name} (source)"),
        ));
    }
    v
}

impl Feeds {
    pub fn new(cfg: Arc<VoiceConfig>) -> Arc<Feeds> {
        Arc::new(Feeds {
            cfg,
            progs: Mutex::new(HashMap::new()),
        })
    }

    /// The channel, name and kind a program's token is for.
    pub fn channel_of(&self, token: &str) -> Option<(u32, String, Program)> {
        self.progs
            .lock_ok()
            .iter()
            .find(|(_, p)| {
                idn_open_protocol::trust::proto::same_secret(token.as_bytes(), p.token.as_bytes())
            })
            .map(|((c, k), p)| (*c, p.name.clone(), k.program()))
    }

    /// How channel `c`'s programs are doing, for the administrators' list.
    pub fn state(&self, c: u32) -> Option<String> {
        let m = self.progs.lock_ok();
        let list: Vec<String> = m
            .iter()
            .filter(|((ch, _), _)| *ch == c)
            .map(|((_, k), p)| format!("{}: {}", k.label(), p.state()))
            .collect();
        (!list.is_empty()).then(|| list.join("; "))
    }

    /// The programs the channels ask for: started, stopped, started again when changed.
    /// The channels are read (`channels`) under the programs' lock: two changes at once
    /// are applied in the order they read the list, the newest last (read before it, an
    /// older list could be applied after a newer one).
    pub fn sync(&self, channels: impl FnOnce() -> Vec<Channel>) {
        let mut m = self.progs.lock_ok();
        let want: HashMap<(u32, Key), (Vec<String>, String)> = channels()
            .iter()
            .flat_map(|c| {
                wanted(c)
                    .into_iter()
                    .map(move |(k, a, n)| ((c.id, k), (a, n)))
            })
            .collect();
        // (A program no longer wanted, or changed, is stopped as its keeper drops.)
        m.retain(|key, p| want.get(key).is_some_and(|(a, _)| *a == p.args));
        for (key, (args, name)) in want {
            if m.contains_key(&key) {
                continue;
            }
            let token = idn_open_protocol::random::token_hex(20);
            let (keeper, missing) = match (&self.cfg.codec, &self.cfg.feed_url) {
                (Some(exe), Some(url)) => {
                    let mut spec = ChildSpec::new(exe)
                        .args(args.iter().cloned())
                        .args(["--url".to_owned(), url.clone()])
                        .env("IDN_VOICE_FEED_TOKEN", &token)
                        // Its input closed first: it says goodbye (voice-out's empty
                        // talkers, so the desk stops naming anyone) and ends.
                        .stdin_goodbye(FEED_GOODBYE)
                        .log_as(&format!("voice: {name}"));
                    if let Some(node) = &self.cfg.node {
                        spec = spec.env("IDN_NODE", node);
                    }
                    (Some(Keeper::start(spec)), None)
                }
                _ => (None, Some("needs idn-codec on this machine".to_owned())),
            };
            m.insert(
                key,
                Prog {
                    args,
                    token,
                    name,
                    keeper,
                    missing,
                },
            );
        }
    }
}

impl Drop for Feeds {
    /// Voice let go: its programs end with it.
    fn drop(&mut self) {
        self.progs.lock_ok().clear();
    }
}

/// How long a feed stopped may take to say goodbye once its input is closed.
const FEED_GOODBYE: Duration = Duration::from_millis(2500);

#[cfg(test)]
mod tests {
    use super::*;

    /// The channels are read under the programs' lock, so an older list can't be applied
    /// after a newer one.
    #[test]
    fn the_channels_are_read_under_the_programs_lock() {
        let f = Feeds::new(Arc::new(VoiceConfig::new(std::env::temp_dir())));
        let mut held = false;
        f.sync(|| {
            held = f.progs.try_lock().is_err();
            Vec::new()
        });
        assert!(held);
    }

    /// The Node the programs use is the one Voice was told of.
    #[cfg(unix)]
    #[test]
    fn its_programs_are_told_the_node() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = idn_common::testing::TempDir::new("voice-feed-node");
        // A stand-in for idn-codec: writes which Node it was given, then waits.
        let (exe, said) = (dir.join("idn-codec"), dir.join("said"));
        let script = format!(
            "#!/bin/sh\necho \"$IDN_NODE\" > '{}'\nexec sleep 30\n",
            said.display()
        );
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = VoiceConfig::new(dir.join("voice"));
        cfg.codec = Some(exe);
        cfg.feed_url = Some("ws://127.0.0.1:9/voice/ws".into());
        cfg.node = Some("/run/of-its-own/node.sock".into());
        let f = Feeds::new(Arc::new(cfg));
        let channel: Channel = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "Desk", "kind": "walkie", "half_duplex": false, "limit_s": 0,
            "access": "open", "talk_source": "FOH (Desk)",
        }))
        .unwrap();
        f.sync(|| vec![channel]);
        let told = || std::fs::read_to_string(&said).unwrap_or_default();
        let ok = idn_common::testing::wait_until(Duration::from_secs(10), || {
            told().trim() == "/run/of-its-own/node.sock"
        });
        assert!(ok, "{:?}", told());
    }
}
