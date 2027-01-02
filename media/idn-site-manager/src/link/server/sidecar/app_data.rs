//! App data on Voice's connection, the application's side: a request of a person's
//! session numbered and handed to the event stream's reader as a live notice
//! (`voice.data`), the application's answer handed back, sessions told as they start,
//! resume and end (`voice.session`), and what became of each push (`voice.data_delivered`).
//! Live only: no such notice goes into the journal, the audit, the broker or a log line, and
//! nothing is kept here but who waits for an answer. At most once: a reader that falls behind
//! or goes away loses what it hadn't read.

use super::*;
use idn_common::code::{Code, Refusal};
use idn_voice::data::{
    DataAnswer, DataDelivery, DataFrom, DataHost, DataPushed, DataReply, DataRequest, SessionEvent,
};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// Requests waiting for the application's answer at most; one more is refused.
const WAITING_MOST: usize = 4096;
/// The longest `status` of an answer, in bytes.
const STATUS_BYTES: usize = 32;

/// Where the answer to a request goes, or its refusal.
type Reply = Box<dyn FnOnce(Result<DataAnswer, Refusal>) + Send>;

struct Waits {
    /// The engine has told the session `timeout` by then.
    until: Instant,
    reply: Reply,
}

/// The requests handed to the application and not answered yet. (No `Debug`, nor of the
/// notices below: a payload is shown nowhere.)
#[derive(Default)]
pub(crate) struct Requests {
    /// The last request's number: none is used twice while this runs.
    last: AtomicU64,
    waiting: Mutex<HashMap<u64, Waits>>,
}

impl Requests {
    /// Request `n`'s place given up, if it still waits. (The lock let go before the reply
    /// is used.)
    fn take(&self, n: u64) -> Option<Reply> {
        let w = self.waiting.lock_ok().remove(&n)?;
        (w.until > Instant::now()).then_some(w.reply)
    }
}

/// Whose session it is, as the engine knows it ([`DataNotice::from`]).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DataSender {
    pub key: String,
    pub session: u64,
    pub name: String,
}

/// `voice.data`'s body (the napi binding's `VoiceDataBody`, held to its index.d.ts by
/// `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DataNotice {
    /// What [`SiteManager::answer_data`] answers it by.
    pub request: u64,
    /// The client's own id for it, the same when it tries again.
    pub id: String,
    pub from: DataSender,
    pub topic: String,
    pub payload: String,
}

/// `voice.session`'s body (the napi binding's `VoiceSessionBody`, held to its index.d.ts by
/// `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct SessionNotice {
    /// `started`, `resumed` or `ended`.
    pub what: &'static str,
    pub key: String,
    pub session: u64,
    pub name: String,
}

/// `voice.data_delivered`'s body, and one of [`SiteManager::data_state`]'s as the API tells it
/// (the napi binding's `VoiceDeliveredBody`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DeliveryNotice {
    /// [`DataPushed::push`].
    pub push: u64,
    pub key: String,
    /// The session it was handed to or kept for.
    pub session: u64,
    /// `delivered`, `not_in_time` or `no_ack`; asked for, `waiting` too.
    pub state: &'static str,
}

impl From<DataDelivery> for DeliveryNotice {
    fn from(d: DataDelivery) -> DeliveryNotice {
        DeliveryNotice {
            push: d.push,
            key: d.key,
            session: d.session,
            state: d.state.word(),
        }
    }
}

/// The endpoint as the program Voice hands app data to, holding it weakly (Voice is held
/// by it).
struct AppData(WeakSiteManager);

impl DataHost for AppData {
    fn request(&self, r: DataRequest, answer: DataReply) {
        let reply: Reply = Box::new(move |a| match a {
            Ok(a) => answer.send(a),
            Err(e) => answer.refuse(e),
        });
        match self.0.upgrade() {
            Some(sm) => sm.data_request(r, reply),
            None => reply(Err(nobody_reads())),
        }
    }

    fn session(&self, what: SessionEvent, who: DataFrom) {
        if let Some(sm) = self.0.upgrade() {
            sm.session_notice(what, who);
        }
    }

    fn delivered(&self, d: DataDelivery) {
        if let Some(sm) = self.0.upgrade() {
            sm.delivery_notice(d);
        }
    }
}

fn nobody_reads() -> Refusal {
    Code::NotRunning.why("the site's program isn't listening")
}

impl SiteManager {
    /// What Voice is given to hand app data to
    /// ([`Parts::data`](crate::voice::Parts::data)).
    pub(crate) fn data_host(&self) -> Arc<dyn DataHost> {
        Arc::new(AppData(self.downgrade()))
    }

    /// The application's answer to request `request` of a `voice.data` notice: `status` its
    /// own word (1 to 32 of `a-z`, `0-9`, `_`). Refused: `not_found` when it isn't waiting
    /// (answered already, or later than Voice's `data_timeout_s`: the session was told
    /// `timeout`), `bad_request` for the status, `too_large` past `data_max_bytes` (it still
    /// waits after these two), `not_running` without Voice. Accepted: handed to the
    /// session's connection, not that it arrived.
    pub fn answer_data(
        &self,
        request: u64,
        status: &str,
        payload: Option<String>,
    ) -> Result<(), Refusal> {
        let found = self.voice_found().ok_or_else(crate::voice::not_running)?;
        let (_, most) = found.data_limits()?;
        self.data_answer(request, status, payload, most)
    }

    /// `payload` pushed under `topic` to every session of the people `keys` connected now: how
    /// many it was handed to, its id, and how many apps away now it is kept for. At most once.
    /// Kept until the app acknowledges it, Voice's `data_keep_s` at most, where its client
    /// does; what became of it comes as `voice.data_delivered` notices, or asked for
    /// ([`data_state`](Self::data_state)). Refused as Voice refuses it (`turned_off`,
    /// `too_large`, `bad_request`), or `not_running` without Voice (a whole Site Manager's:
    /// [`Handle::send_data`](crate::host::Handle::send_data)).
    pub fn send_data(
        &self,
        keys: &[String],
        topic: &str,
        payload: &str,
    ) -> Result<DataPushed, Refusal> {
        crate::voice::send_data(self.own_voice(), keys, topic, payload)
    }

    /// What became of push `push` ([`DataPushed::push`]) for each session it was for, those
    /// still waiting too. `not_found`: no such push, or longer ago than Voice's
    /// `data_state_s`; `not_running` without Voice (a whole Site Manager's:
    /// [`Handle::data_state`](crate::host::Handle::data_state)).
    pub fn data_state(&self, push: u64) -> Result<Vec<DataDelivery>, Refusal> {
        crate::voice::data_state(self.own_voice(), push)
    }

    /// Voice's sessions now, those waiting to resume too: for an application that starts,
    /// once its reader is attached (`voice.session` tells the changes from then on).
    /// `not_running` without Voice (a whole Site Manager's:
    /// [`Handle::voice_sessions`](crate::host::Handle::voice_sessions)).
    pub fn voice_sessions(&self) -> Result<Vec<crate::VoiceSession>, Refusal> {
        crate::voice::sessions(self.own_voice())
    }

    /// A session's request to the application, for as long as the engine waits.
    fn data_request(&self, r: DataRequest, reply: Reply) {
        match self.voice_found().and_then(|f| f.data_limits().ok()) {
            Some((within, _)) => self.data_ask(r, reply, within),
            None => reply(Err(nobody_reads())),
        }
    }

    fn data_ask(&self, r: DataRequest, reply: Reply, within: Duration) {
        let side = &self.0.sidecar;
        // (Half the notices' room at most: requests alone never push Voice's own out of it.)
        let room = (self.0.cfg.inbox.voice_notices / 2).max(1);
        let behind = side.voice.unread() >= room;
        let n = side.data.last.fetch_add(1, Ordering::Relaxed) + 1;
        let refused = {
            let mut w = side.data.waiting.lock_ok();
            let now = Instant::now();
            w.retain(|_, x| x.until > now);
            if behind || w.len() >= WAITING_MOST {
                Some(reply)
            } else {
                let until = now + within;
                w.insert(n, Waits { until, reply });
                None
            }
        };
        if let Some(reply) = refused {
            reply(Err(Code::TooMany.why(
                "too many requests wait for the site's program; try again",
            )));
            return;
        }
        let notice = DataNotice {
            request: n,
            id: r.id,
            from: DataSender {
                key: r.from.key,
                session: r.from.session,
                name: r.from.name,
            },
            topic: r.topic,
            payload: r.payload,
        };
        let body = serde_json::to_value(notice).unwrap_or_default();
        if !self.live_notice("voice.data".into(), body) {
            // (No reader: said at once, not left to the timeout.)
            let reply = side.data.take(n);
            if let Some(reply) = reply {
                reply(Err(nobody_reads()));
            }
        }
    }

    fn data_answer(
        &self,
        request: u64,
        status: &str,
        payload: Option<String>,
        most: usize,
    ) -> Result<(), Refusal> {
        let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        if status.is_empty() || status.len() > STATUS_BYTES || !status.bytes().all(word) {
            return Err(Code::BadRequest.why(format!(
                "an answer's status is 1 to {STATUS_BYTES} of a-z, 0-9 and _"
            )));
        }
        if let Some(len) = payload.as_ref().map(String::len).filter(|l| *l > most) {
            return Err(Code::TooLarge.why(format!(
                "the answer's payload has {len} bytes, more than {most}"
            )));
        }
        let Some(reply) = self.0.sidecar.data.take(request) else {
            return Err(Code::NotFound.why(format!(
                "request {request} isn't waiting for an answer (answered already, or too late)"
            )));
        };
        reply(Ok(DataAnswer {
            status: status.to_owned(),
            payload,
        }));
        Ok(())
    }

    fn session_notice(&self, what: SessionEvent, who: DataFrom) {
        let notice = SessionNotice {
            what: match what {
                SessionEvent::Started => "started",
                SessionEvent::Resumed => "resumed",
                SessionEvent::Ended => "ended",
            },
            key: who.key,
            session: who.session,
            name: who.name,
        };
        let body = serde_json::to_value(notice).unwrap_or_default();
        self.live_notice("voice.session".into(), body);
    }

    /// (A push to many people makes as many of these. Past half the notices' room they are
    /// left out, so they never push Voice's others out of it: the state can be asked for.)
    fn delivery_notice(&self, d: DataDelivery) {
        let room = (self.0.cfg.inbox.voice_notices / 2).max(1);
        if self.0.sidecar.voice.unread() < room {
            let body = serde_json::to_value(DeliveryNotice::from(d)).unwrap_or_default();
            self.live_notice("voice.data_delivered".into(), body);
        }
    }

    /// Voice has stopped: nobody waits for an answer any more.
    pub(super) fn data_forget(&self) {
        let gone = std::mem::take(&mut *self.0.sidecar.data.waiting.lock_ok());
        drop(gone);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;

    /// In no file, text or answer but the notice itself.
    const SECRET: &str = "payload-shown-nowhere";
    const LONG: Duration = Duration::from_secs(60);

    async fn site(dir: &std::path::Path, voice_notices: usize) -> SiteManager {
        SiteManager::start(Config {
            data_dir: dir.to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            inbox: InboxLimits {
                voice_notices,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap()
    }

    fn ann() -> DataFrom {
        DataFrom {
            key: "person:ann".into(),
            session: 7,
            name: "Ann".into(),
        }
    }

    fn request() -> DataRequest {
        DataRequest {
            id: "r-1".into(),
            from: ann(),
            topic: "orders/new".into(),
            payload: SECRET.into(),
        }
    }

    type Answered = Result<DataAnswer, Refusal>;

    /// A request asked of `sm`; where its answer arrives.
    fn ask(sm: &SiteManager, within: Duration) -> mpsc::Receiver<Answered> {
        let (tx, rx) = mpsc::channel();
        let reply = Box::new(move |a| {
            let _ = tx.send(a);
        });
        sm.data_ask(request(), reply, within);
        rx
    }

    fn refused(rx: &mpsc::Receiver<Answered>) -> Code {
        match rx.try_recv().expect("answered at once") {
            Err(e) => {
                assert!(!e.text.contains(SECRET));
                e.code
            }
            Ok(_) => panic!("answered, not refused"),
        }
    }

    fn of_voice(due: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
        due.into_iter().filter(|m| m["msg"] == "voice").collect()
    }

    /// Whether a file under `dir` has `text` in it.
    fn in_files(dir: &std::path::Path, text: &str) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|e| {
            let p = e.path();
            if p.is_dir() {
                return in_files(&p, text);
            }
            std::fs::read(&p).is_ok_and(|b| b.windows(text.len()).any(|w| w == text.as_bytes()))
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_reaches_the_reader_and_the_answer_goes_back_once() {
        let d = idn_common::testing::TempDir::new("idn-sm-app-data");
        let sm = site(d.path(), 16).await;
        let (_, mut pump) = sm.event_pump(None, None, None).await.unwrap();
        let rx = ask(&sm, LONG);
        let got = of_voice(pump.due().await.unwrap().0);
        assert_eq!(
            got,
            [json!({"msg": "voice", "type": "voice.data", "body": {
                "request": 1, "id": "r-1",
                "from": {"key": "person:ann", "session": 7, "name": "Ann"},
                "topic": "orders/new", "payload": SECRET}})]
        );
        assert!(rx.try_recv().is_err(), "waits for the application");
        // Refused answers leave it waiting, and don't say what was in them.
        for bad in ["", "Not OK", "x".repeat(STATUS_BYTES + 1).as_str()] {
            let e = sm.data_answer(1, bad, None, 100).unwrap_err();
            assert_eq!(e.code, Code::BadRequest, "{bad:?}");
        }
        let e = sm
            .data_answer(1, "ok", Some(SECRET.into()), SECRET.len() - 1)
            .unwrap_err();
        assert_eq!(e.code, Code::TooLarge);
        assert!(!e.text.contains(SECRET));
        sm.data_answer(1, "ok", Some("done".into()), SECRET.len())
            .unwrap();
        let Ok(a) = rx.try_recv().unwrap() else {
            panic!("refused");
        };
        assert_eq!(
            (a.status.as_str(), a.payload.as_deref()),
            ("ok", Some("done"))
        );
        let e = sm.data_answer(1, "ok", None, 100).unwrap_err();
        assert_eq!(e.code, Code::NotFound, "once");
        // The next has a number of its own.
        let _rx = ask(&sm, LONG);
        let got = of_voice(pump.due().await.unwrap().0);
        assert_eq!(got[0]["body"]["request"], 2);
        sm.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_reader_a_late_answer_and_too_many_are_refused() {
        let d = idn_common::testing::TempDir::new("idn-sm-app-data-refused");
        let sm = site(d.path(), 16).await;
        assert_eq!(refused(&ask(&sm, LONG)), Code::NotRunning);
        assert!(sm.0.sidecar.data.waiting.lock_ok().is_empty());
        let (_, pump) = sm.event_pump(None, None, None).await.unwrap();
        // Out of time: the answer comes too late, and the next request clears its place.
        let late = ask(&sm, Duration::ZERO);
        let n = sm.0.sidecar.data.last.load(Ordering::Relaxed);
        let e = sm.data_answer(n, "ok", None, 100).unwrap_err();
        assert_eq!(e.code, Code::NotFound);
        assert!(late.try_recv().is_err(), "the engine says it");
        let _late = ask(&sm, Duration::ZERO);
        // A reader that reads nothing: half the notices' room (16) is theirs, no more.
        let waiting: Vec<_> = (0..6).map(|_| ask(&sm, LONG)).collect();
        assert_eq!(sm.0.sidecar.data.waiting.lock_ok().len(), 6);
        assert_eq!(refused(&ask(&sm, LONG)), Code::TooMany);
        assert!(waiting.iter().all(|w| w.try_recv().is_err()));
        // The reader gone: nobody listens again.
        drop(pump);
        assert_eq!(refused(&ask(&sm, LONG)), Code::NotRunning);
        // Without Voice there is nothing to answer, push to or list.
        let e = sm.answer_data(1, "ok", None).unwrap_err();
        assert_eq!(e.code, Code::NotRunning);
        let e = sm.send_data(&["person:ann".into()], "t", SECRET);
        let e = e.unwrap_err();
        assert_eq!(e.code, Code::NotRunning);
        assert!(!e.text.contains(SECRET));
        let e = sm.voice_sessions().err().map(|e| e.code);
        assert_eq!(e, Some(Code::NotRunning));
        let e = sm.data_state(1).err().map(|e| e.code);
        assert_eq!(e, Some(Code::NotRunning));
        sm.shutdown().await;
    }

    /// Live notices never pass the journal: a reader that comes later, from the journal's
    /// start or not, gets neither, and no file of the folder has the payload.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_notices_are_neither_kept_nor_sent_again() {
        let d = idn_common::testing::TempDir::new("idn-sm-app-data-live");
        let sm = site(d.path(), 16).await;
        let (hello, mut pump) = sm.event_pump(None, None, None).await.unwrap();
        let before = sm.journal_last().unwrap();
        let _rx = ask(&sm, LONG);
        for what in [
            SessionEvent::Started,
            SessionEvent::Resumed,
            SessionEvent::Ended,
        ] {
            sm.session_notice(what, ann());
        }
        let got = of_voice(pump.due().await.unwrap().0);
        let kinds: Vec<_> = got.iter().map(|m| m["type"].as_str().unwrap()).collect();
        assert_eq!(kinds[0], "voice.data");
        assert_eq!(kinds[1..], ["voice.session"; 3]);
        assert_eq!(
            got[1]["body"],
            json!({"what": "started", "key": "person:ann", "session": 7, "name": "Ann"})
        );
        assert_eq!(got[2]["body"]["what"], "resumed");
        assert_eq!(got[3]["body"]["what"], "ended");
        assert_eq!(sm.journal_last().unwrap(), before, "not journaled");
        drop(pump);
        let id = hello["stream"].as_str().unwrap();
        for (stream, after) in [(None, None), (Some(id), Some(0)), (Some(id), Some(before))] {
            let (_, mut again) = sm.event_pump(stream, after, None).await.unwrap();
            let due = again.due().await.unwrap().0;
            assert!(!json!(due).to_string().contains(SECRET));
            assert!(of_voice(due).is_empty(), "never sent again");
        }
        assert!(!sm.health().to_string().contains(SECRET));
        assert!(!in_files(d.path(), SECRET));
        sm.shutdown().await;
        assert!(sm.0.sidecar.data.waiting.lock_ok().is_empty());
        assert!(!in_files(d.path(), SECRET));
    }

    /// What became of a push reaches the reader as it is; many at once leave half the room to
    /// Voice's other notices.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_became_of_a_push_is_told() {
        use idn_voice::data::PushState;
        let d = idn_common::testing::TempDir::new("idn-sm-app-data-delivered");
        let sm = site(d.path(), 16).await;
        let (_, mut pump) = sm.event_pump(None, None, None).await.unwrap();
        for push in 1..=20 {
            sm.delivery_notice(DataDelivery {
                push,
                key: "person:ann".into(),
                session: 7,
                state: PushState::NotInTime,
            });
        }
        let got = of_voice(pump.due().await.unwrap().0);
        assert_eq!(got.len(), 8);
        assert_eq!(
            got[0],
            json!({"msg": "voice", "type": "voice.data_delivered", "body": {
                "push": 1, "key": "person:ann", "session": 7, "state": "not_in_time"}})
        );
        sm.shutdown().await;
    }

    #[test]
    fn debug_shows_no_payload() {
        let answer = DataAnswer {
            status: "ok".into(),
            payload: Some(SECRET.into()),
        };
        let text = format!("{:?} {answer:?}", request());
        assert!(!text.contains(SECRET), "{text}");
    }
}
