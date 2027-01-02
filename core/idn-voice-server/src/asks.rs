//! What a program asks of the Voice it has, beyond its routes: the site's switches, the
//! origins, the sessions, app data and a copy of its store. Asked of a [`Voice`] in the same
//! process, or by a Site Manager of its Voice server ([`Server`]), with the same answers.

use crate::here::Features;
use crate::wire::{
    self, Answer, AnswerSaid, Copied, FeaturesAsk, OriginsAsk, PushAsk, PushStateAsk, PushStateNow,
    SessionsNow, Wire,
};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice::Voice;
use idn_voice::data::{DataAnswer, DataDelivery, DataPushed};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One of Voice's sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceSession {
    /// The person's key.
    pub key: String,
    /// The session's number while Voice runs.
    pub session: u64,
    pub name: String,
    /// `false`: its connection is gone and it may still resume.
    pub connected: bool,
}

/// The site's switches of `v` changed, one not given left as it is; what is on now. As a
/// change of the settings over HTTP: one edit at a time, refused while the site's own settings
/// can't be read, audited (`voice.settings`), the channels' programs following. On a thread
/// that may wait.
pub fn set_features(v: Voice, ask: &FeaturesAsk) -> Result<Features, Refusal> {
    let hub = &v.hub;
    let now = {
        let _edit = hub.edits.lock_ok();
        hub.read_settings_again();
        let mut s = hub.settings();
        let was = Features::of(&s);
        if ask.voice.is_none() && ask.messaging.is_none() && ask.data.is_none() {
            return Ok(was);
        }
        // (A save now would replace them all with the defaults.)
        if hub.settings_error().is_some() {
            return Err(Code::Conflict.why(
                "the site's Voice settings can't be read now, so none is changed (Voice's \
                 GET /api/settings says why)",
            ));
        }
        s.voice_on = ask.voice.unwrap_or(s.voice_on);
        s.messaging_on = ask.messaging.unwrap_or(s.messaging_on);
        s.data_on = ask.data.unwrap_or(s.data_on);
        let now = Features::of(&s);
        if now == was {
            return Ok(was);
        }
        let told = s.public();
        hub.put_settings(s)?;
        hub.host.audit(&ask.by, "voice.settings", told);
        now
    };
    // (Not waited for: a program stopped says goodbye first.)
    std::thread::spawn(move || v.sync_feeds());
    Ok(now)
}

/// Pages of `origins` may use `v` from now on, in place of those it listed until now, until
/// it stops. Audited (`voice.origins`, by `by`). `bad_request`: one of them isn't an origin,
/// nothing changed.
pub fn set_origins(v: &Voice, origins: &[String], by: &str) -> Result<(), Refusal> {
    v.set_origins(origins)
        .map_err(|e| Code::BadRequest.why(e))?;
    let told = serde_json::json!({ "origins": origins });
    v.hub.host.audit(by, "voice.origins", told);
    Ok(())
}

/// The sessions of `v`.
pub fn sessions(v: &Voice) -> Vec<VoiceSession> {
    v.data_sessions()
        .into_iter()
        .map(|(who, connected)| VoiceSession {
            key: who.key,
            session: who.session,
            name: who.name,
            connected,
        })
        .collect()
}

/// What became of push `push` of `v` for each session it was for; `not_found`: no such push,
/// or too long ago.
pub fn data_state(v: &Voice, push: u64) -> Result<Vec<DataDelivery>, Refusal> {
    v.data_state(push).ok_or_else(|| {
        Code::NotFound.why(format!("push {push} isn't known (any more: data_state_s)"))
    })
}

/// The start of a store's copy's name in Voice's folder, and its end: never in a backup
/// itself.
const COPY: (&str, &str) = ("voice-backup-", ".redb.part");

/// A consistent copy of Voice's open redb store `kv` (one read transaction), made in Voice's
/// folder `vdir`: its file, for the caller to remove.
pub fn copy_store(kv: &idn_store::Store, vdir: &Path) -> io::Result<PathBuf> {
    let name = idn_open_protocol::random::token_hex(8);
    let path = vdir.join(format!("{}{name}{}", COPY.0, COPY.1));
    let made = kv.read(|r| {
        let copy = idn_store::Store::open_redb(&path)?;
        // One commit (a commit per table synced the file each time).
        idn_store::snapshot::copy_tables_in_one(r, &copy, idn_voice::store::TABLES, &[]).map(drop)
    });
    if made.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    made.map(|()| path)
}

/// Voice's server as its Site Manager asks it. A server that can't be reached is the refusal
/// `not_reached`; anything else it says goes through as it is.
pub struct Server<'a> {
    wire: &'a dyn Wire,
    /// The longest one call may take.
    within: Duration,
}

impl<'a> Server<'a> {
    pub fn new(wire: &'a dyn Wire, within: Duration) -> Server<'a> {
        Server { wire, within }
    }

    /// The Site Manager is there: it is asked now, not at the next look.
    pub fn look(&self) -> Result<(), Refusal> {
        self.call::<(), Value>("POST", wire::LOOK, None).map(drop)
    }

    /// [`set_features`].
    pub fn features(&self, ask: &FeaturesAsk) -> Result<Features, Refusal> {
        self.call("POST", wire::FEATURES, Some(ask))
    }

    /// [`set_origins`].
    pub fn origins(&self, origins: &[String], by: &str) -> Result<(), Refusal> {
        let ask = OriginsAsk {
            origins: origins.to_vec(),
            by: by.to_owned(),
        };
        self.call::<_, Value>("POST", wire::ORIGINS, Some(&ask))
            .map(drop)
    }

    /// [`sessions`].
    pub fn sessions(&self) -> Result<Vec<VoiceSession>, Refusal> {
        self.call::<(), SessionsNow>("GET", wire::SESSIONS, None)
            .map(|s| s.sessions)
    }

    /// [`Voice::send_data`].
    pub fn push(&self, keys: &[String], topic: &str, payload: &str) -> Result<DataPushed, Refusal> {
        let ask = PushAsk {
            keys: keys.to_vec(),
            topic: topic.to_owned(),
            payload: payload.to_owned(),
        };
        self.call("POST", wire::PUSH, Some(&ask))
    }

    /// [`data_state`].
    pub fn data_state(&self, push: u64) -> Result<Vec<DataDelivery>, Refusal> {
        let ask = PushStateAsk { push };
        self.call::<_, PushStateNow>("POST", wire::PUSH_STATE, Some(&ask))
            .map(|s| s.sessions)
    }

    /// The answer to a request of app data, or why there is none.
    pub fn answer(&self, request: &str, a: Result<DataAnswer, Refusal>) -> Result<(), Refusal> {
        let said = AnswerSaid {
            request: request.to_owned(),
            answer: match a {
                Ok(a) => Answer::Given {
                    status: a.status,
                    payload: a.payload,
                },
                Err(e) => Answer::Refused {
                    code: e.code.as_str().to_owned(),
                    text: e.text,
                },
            },
        };
        self.call::<_, Value>("POST", wire::ANSWER, Some(&said))
            .map(drop)
    }

    /// [`copy_store`]: the bytes of the copy, read from Voice's folder `vdir` and removed
    /// there; `None`: its store is no file.
    pub fn store(&self, vdir: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        let made: Copied = self.call::<(), _>("POST", wire::STORE, None)?;
        let Some(name) = made.file else {
            return Ok(None);
        };
        // (A file of this folder with a copy's name, nothing else.)
        let plain =
            name.starts_with(COPY.0) && name.ends_with(COPY.1) && !name.contains(['/', '\\', ':']);
        if !plain {
            return Err(Code::Internal.why("the Voice server named no copy of its store"));
        }
        let path = vdir.join(name);
        let bytes = std::fs::read(&path);
        let _ = std::fs::remove_file(&path);
        Ok(Some(bytes?))
    }

    fn call<B: Serialize, A: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
    ) -> Result<A, Refusal> {
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|e| Code::Internal.why(e))?;
        let (status, answer) = self
            .wire
            .ask(method, path, body.as_deref(), self.within)
            .map_err(|_| not_reached())?;
        if status != 200 {
            return Err(Refusal::read(&answer, Code::OutsideFailed));
        }
        // (Without the parser's text: it may quote app data.)
        serde_json::from_slice(&answer)
            .map_err(|_| Code::OutsideFailed.why("the Voice server's answer can't be read"))
    }
}

/// Why nothing can be asked of a Voice server that isn't there. (The way to it is in no
/// answer: the health and the log say more.)
pub fn not_reached() -> Refusal {
    Code::NotReached.why("the Voice server (idn-voice-server) doesn't answer now; try again")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers each call with what the test gives, and keeps what was asked.
    struct Says {
        answer: Option<(u16, Vec<u8>)>,
        asked: Mutex<Vec<(String, Value)>>,
    }

    impl Wire for Says {
        fn ask(
            &self,
            method: &str,
            path: &str,
            body: Option<&[u8]>,
            _within: Duration,
        ) -> io::Result<(u16, Vec<u8>)> {
            let body = body.map_or(Value::Null, |b| serde_json::from_slice(b).unwrap());
            let what = format!("{method} {path}");
            self.asked.lock_ok().push((what, body));
            let gone = || io::Error::from(io::ErrorKind::ConnectionRefused);
            self.answer.clone().ok_or_else(gone)
        }
    }

    fn says(answer: Option<(u16, Value)>) -> Says {
        Says {
            answer: answer.map(|(s, v)| (s, v.to_string().into_bytes())),
            asked: Mutex::default(),
        }
    }

    #[test]
    fn a_server_away_is_not_reached_and_its_own_refusals_go_through() {
        let within = Duration::from_secs(1);
        let gone = says(None);
        let e = Server::new(&gone, within).sessions().unwrap_err();
        assert_eq!(e.code, Code::NotReached);
        let no = says(Some((
            409,
            serde_json::json!({"ok": false, "error": "not now", "code": "conflict"}),
        )));
        let e = Server::new(&no, within)
            .features(&FeaturesAsk::default())
            .unwrap_err();
        assert_eq!((e.code, e.text.as_str()), (Code::Conflict, "not now"));
        // What is sent, and an answer that isn't one.
        let odd = says(Some((
            200,
            serde_json::json!({"sessions": 3, "push": 9, "kept": 1}),
        )));
        let keys = ["ann".to_owned()];
        let pushed = Server::new(&odd, within).push(&keys, "t", "p").unwrap();
        assert_eq!((pushed.sessions, pushed.push, pushed.kept), (3, 9, 1));
        let asked = odd.asked.lock_ok().clone();
        assert_eq!(asked[0].0, "POST /api/v1/voice/server/data");
        assert_eq!(
            asked[0].1,
            serde_json::json!({"keys": ["ann"], "topic": "t", "payload": "p"})
        );
        let e = Server::new(&odd, within).sessions().unwrap_err();
        assert_eq!(e.code, Code::OutsideFailed);
    }

    /// What became of a push comes as Voice has it; one not known is `not_found` there too.
    #[test]
    fn a_push_s_state_is_asked_by_its_id() {
        let within = Duration::from_secs(1);
        let one = serde_json::json!({"push": 9, "key": "ann", "session": 2, "state": "delivered"});
        let s = says(Some((200, serde_json::json!({"sessions": [one]}))));
        let got = Server::new(&s, within).data_state(9).unwrap();
        assert_eq!(got[0].state, idn_voice::PushState::Delivered);
        assert_eq!((got[0].push, got[0].session), (9, 2));
        let asked = s.asked.lock_ok().clone();
        assert_eq!(asked[0].0, "POST /api/v1/voice/server/data_state");
        assert_eq!(asked[0].1, serde_json::json!({"push": 9}));
        let no = says(Some((
            404,
            serde_json::json!({"ok": false, "error": "gone", "code": "not_found"}),
        )));
        let e = Server::new(&no, within).data_state(9).unwrap_err();
        assert_eq!(e.code, Code::NotFound);
    }

    /// A copy's name is a file of Voice's folder with a copy's name, nothing else.
    #[test]
    fn only_a_copy_is_read_and_removed() {
        let dir = idn_common::testing::TempDir::new("idn-voice-copy");
        let within = Duration::from_secs(1);
        for name in ["../site.redb", "voice.redb", "voice-backup-/../x.redb.part"] {
            let s = says(Some((200, serde_json::json!({"file": name}))));
            let e = Server::new(&s, within).store(&dir).unwrap_err();
            assert_eq!(e.code, Code::Internal, "{name}");
        }
        let kv = idn_store::Store::open_redb(&dir.join("voice.redb")).unwrap();
        let made = copy_store(&kv, &dir).unwrap();
        let name = made.file_name().unwrap().to_string_lossy().into_owned();
        let s = says(Some((200, serde_json::json!({"file": name}))));
        let bytes = Server::new(&s, within).store(&dir).unwrap().unwrap();
        assert!(!bytes.is_empty() && !made.exists());
        let s = says(Some((200, serde_json::json!({"file": null}))));
        assert!(Server::new(&s, within).store(&dir).unwrap().is_none());
    }
}
