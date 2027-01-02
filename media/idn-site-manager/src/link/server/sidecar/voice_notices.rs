//! Voice's publications to the event streams connected now, as live notices: what each is
//! called on the stream, and how it gets there ([`notices`] holds them on the way).

use super::*;

impl SiteManager {
    /// One of Voice's publications (its topic under `idn/site/voice/` and the body it
    /// publishes there) to the event stream as a live notice, `{"msg": "voice", "type",
    /// "body"}` ([`VoiceNotice`]): `presence` → `voice.presence`, `messages/…` →
    /// `voice.message`, an `events` one → `voice.` and its `event`. Not journaled and
    /// never sent again: a stream connected later gets none. Never waits (a reader that
    /// falls behind loses the oldest, counted; an SOS's have room of their own).
    pub(crate) fn voice_notice(&self, topic: &str, body: &serde_json::Value) {
        let Some(kind) = voice_notice_type(topic, body) else {
            return;
        };
        // (No stream connected: nobody to tell.)
        self.live_notice(kind, body.clone());
    }

    /// A notice of type `kind` to the streams connected now, and nowhere else: never the
    /// journal (only [`journal`](Self::journal) writes that, and only its events are sent
    /// again). `false`: no stream is connected.
    pub(super) fn live_notice(&self, kind: String, body: serde_json::Value) -> bool {
        let v = serde_json::to_value(VoiceNotice {
            msg: "voice",
            kind: kind.clone(),
            body,
        })
        .unwrap_or_default();
        self.0.sidecar.voice.send(&kind, v)
    }

    /// A stream's own reader of Voice's notices, from now on.
    pub(crate) fn voice_notices(&self) -> notices::Reader {
        self.0.sidecar.voice.reader()
    }

    /// `n` of Voice's notices a slow stream reader lost.
    pub(crate) fn voice_notices_lost(&self, n: u64) {
        self.0.sidecar.voice_dropped.fetch_add(n, Ordering::Relaxed);
        self.log(&format!(
            "site manager: event stream: {n} of Voice's notices dropped (the reader is behind)"
        ));
    }
}

/// One of Voice's live notices on the event stream ([`SiteManager::voice_notice`]; the
/// napi binding's `VoiceMessage`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceNotice {
    pub msg: &'static str,
    /// `voice.sos`, `voice.sos_realert`, `voice.sos_ack`, `voice.talk_start`,
    /// `voice.talk_end`, `voice.message`, `voice.presence`; `voice.data`, `voice.session`,
    /// `voice.data_delivered`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Exactly what Voice publishes on the site's broker for it; the last three are on the
    /// stream alone ([`app_data::DataNotice`], [`app_data::SessionNotice`],
    /// [`app_data::DeliveryNotice`]).
    pub body: serde_json::Value,
}

/// A notice's `type` for Voice's publication on `topic` (`body` an `events` one's):
/// `None` for a topic it doesn't publish.
pub(crate) fn voice_notice_type(topic: &str, body: &serde_json::Value) -> Option<String> {
    match topic {
        "presence" => Some("voice.presence".into()),
        "events" => body["event"].as_str().map(|e| format!("voice.{e}")),
        t if t.starts_with("messages/") => Some("voice.message".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Voice's publications reach a stream as live notices, in order, from its start
    /// (nothing from before), each its `type` and the body as published; a reader behind
    /// by more than the room loses the oldest, counted in the health.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn voice_notices_reach_the_stream_and_a_slow_reader_loses_the_oldest() {
        use serde_json::json;
        let d = idn_common::testing::TempDir::new("idn-sm-voice-notices");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            inbox: InboxLimits {
                voice_notices: 16,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let voice = |due: Vec<serde_json::Value>| -> Vec<serde_json::Value> {
            due.into_iter().filter(|m| m["msg"] == "voice").collect()
        };
        // Before any stream: nobody's, and never sent later.
        sm.voice_notice("events", &json!({"event": "sos", "id": 1}));
        let (_, mut pump) = sm.event_pump(None, None, None).await.unwrap();
        assert!(voice(pump.due().await.unwrap().0).is_empty());
        let sos = json!({"event": "sos", "id": 2, "handset": {"id": "h1", "name": "Truck 12"},
            "position": {"lat": 53.3498, "lon": -6.2603}, "text": "slid off the road"});
        let presence = json!({"users": ["ann"], "handsets": [], "time_ms": 5});
        let message = json!({"seq": 3, "conv": "c:1", "from": "ann", "text": "hi", "time_ms": 6});
        sm.voice_notice("events", &sos);
        sm.voice_notice("presence", &presence);
        sm.voice_notice("messages/Crew", &message);
        // (Not a topic Voice publishes: no notice.)
        sm.voice_notice("elsewhere", &json!({}));
        tokio::time::timeout(Duration::from_secs(10), pump.changed())
            .await
            .expect("woken by a notice");
        assert_eq!(
            voice(pump.due().await.unwrap().0),
            [
                json!({"msg": "voice", "type": "voice.sos", "body": sos}),
                json!({"msg": "voice", "type": "voice.presence", "body": presence}),
                json!({"msg": "voice", "type": "voice.message", "body": message}),
            ]
        );
        assert_eq!(sm.health()["voice_notices_dropped"], 0);
        // 20 while the reader reads nothing: the oldest 4 lost, the newest 16 sent.
        for i in 0..20 {
            sm.voice_notice("events", &json!({"event": "talk_start", "time_ms": i}));
        }
        let got = voice(pump.due().await.unwrap().0);
        let times: Vec<i64> = got
            .iter()
            .map(|m| m["body"]["time_ms"].as_i64().unwrap())
            .collect();
        assert_eq!(times, (4..20).collect::<Vec<_>>());
        assert!(got.iter().all(|m| m["type"] == "voice.talk_start"));
        assert_eq!(sm.health()["voice_notices_dropped"], 4);
        // An SOS and its acknowledgement among more talk than there is room for: only talk
        // is lost, and what is left comes in the order it was sent.
        let talk = |n: i64| {
            for i in 0..n {
                sm.voice_notice("events", &json!({"event": "talk_end", "time_ms": i}));
            }
        };
        sm.voice_notice("events", &json!({"event": "sos", "id": 3}));
        talk(20);
        sm.voice_notice("events", &json!({"event": "sos_ack", "id": 3}));
        talk(5);
        let got = voice(pump.due().await.unwrap().0);
        let types: Vec<&str> = got.iter().map(|m| m["type"].as_str().unwrap()).collect();
        let mut sent = vec!["voice.sos"];
        sent.extend(["voice.talk_end"; 11]);
        sent.push("voice.sos_ack");
        sent.extend(["voice.talk_end"; 5]);
        assert_eq!(types, sent);
        assert_eq!(sm.health()["voice_notices_dropped"], 13);
        sm.shutdown().await;
    }

    #[test]
    fn voice_notice_types_follow_the_topics() {
        use serde_json::json;
        let t = |topic: &str, body: serde_json::Value| voice_notice_type(topic, &body);
        assert_eq!(t("presence", json!({})).as_deref(), Some("voice.presence"));
        assert_eq!(
            t("messages/Crew", json!({})).as_deref(),
            Some("voice.message")
        );
        for e in ["sos", "sos_realert", "sos_ack", "talk_start", "talk_end"] {
            assert_eq!(
                t("events", json!({ "event": e })),
                Some(format!("voice.{e}"))
            );
        }
        assert_eq!(t("events", json!({})), None);
        assert_eq!(t("other", json!({"event": "sos"})), None);
    }
}
