use super::*;

const FP: &str = "3F1A00112233445566778899AABBCCDDEEFF00112233445566778899AABBCCDD";

fn info() -> Value {
    json!({"https": "https://192.168.1.5:29203", "cert_sha256": FP,
               "link": {"port": 29206, "addrs": ["192.168.1.5:29206"], "cert_sha256": FP,
                        "server_name": "3f1a.site.idn"},
               "latency": "low", "talkback": ["Band talkback"]})
}

#[test]
fn the_site_managers_answer_is_where_voice_is() {
    let v = VoiceInfo::from_json(&info()).unwrap();
    assert_eq!(v.https, "https://192.168.1.5:29203");
    assert_eq!(v.link_addrs, ["192.168.1.5:29206"]);
    assert_eq!(v.link_server_name, "3f1a.site.idn");
    assert_eq!((v.latency.as_str(), v.talkback.len()), ("low", 1));
    assert_eq!(VoiceInfo::from_json(&v.to_json()).unwrap(), v);
    assert!(VoiceInfo::from_json(&json!({"enabled": false})).is_err());
    assert!(VoiceInfo::from_json(&json!({})).is_err());
    assert!(VoiceInfo::from_json(&json!([])).is_err());
}

#[test]
fn a_configuration_becomes_the_voice_clients() {
    let c = TalkbackConfig::from_json(&json!({"voice": info(), "token": " idn1.a.b ",
            "app": "Stage", "version": "1.0"}))
    .unwrap();
    // The site's only talkback channel when none is named.
    assert_eq!(c.channel_name().unwrap(), "Band talkback");
    let vc = c.voice_config().unwrap();
    assert_eq!(vc.credential, "idn1.a.b");
    assert_eq!(vc.urls, ["wss://192.168.1.5:29203/voice/ws"]);
    assert_eq!(vc.link, ["192.168.1.5:29206"]);
    assert_eq!(vc.cert_sha256.unwrap()[0], 0x3f);
    assert_eq!(vc.link_cert_sha256, vc.cert_sha256);
    assert_eq!(vc.link_server_name.as_deref(), Some("3f1a.site.idn"));
    assert_eq!((vc.app.as_str(), vc.app_version.as_str()), ("Stage", "1.0"));

    let mut none = c.clone();
    none.token = String::new();
    assert!(none.voice_config().is_err());
    let mut two = c.clone();
    two.voice.talkback.push("Choir talkback".into());
    assert!(two.channel_name().is_err());
    two.channel = "Choir talkback".into();
    assert_eq!(two.channel_name().unwrap(), "Choir talkback");
    let mut bad = c;
    bad.voice.cert_sha256 = "12".into();
    assert!(bad.voice_config().is_err());
}

/// `urls` first, then `https`, without repeats; `urls` alone (HTTPS off) is enough.
#[test]
fn the_answers_urls_come_first() {
    let mut v = info();
    v["urls"] = json!([
        "https://hub.example.com/voice",
        "https://192.168.1.5:29203/voice/",
        "https://hub.example.com/voice"
    ]);
    let i = VoiceInfo::from_json(&v).unwrap();
    assert_eq!(
        i.urls,
        [
            "https://hub.example.com/voice",
            "https://192.168.1.5:29203/voice"
        ]
    );
    assert_eq!(VoiceInfo::from_json(&i.to_json()).unwrap(), i);
    let c = TalkbackConfig::new(i, "idn1.a.b", "");
    assert_eq!(
        c.voice_config().unwrap().urls,
        [
            "wss://hub.example.com/voice/ws",
            "wss://192.168.1.5:29203/voice/ws"
        ]
    );
    let only = VoiceInfo::from_json(&json!({"urls": ["https://hub.example.com/voice"]})).unwrap();
    assert!(only.https.is_empty());
    let c = TalkbackConfig::new(only, "idn1.a.b", "Band talkback");
    assert_eq!(
        c.voice_config().unwrap().urls,
        ["wss://hub.example.com/voice/ws"]
    );
    assert!(VoiceInfo::from_json(&json!({"urls": []})).is_err());
    assert!(VoiceInfo::from_json(&json!({"urls": "x"})).is_err());
}

#[test]
fn the_https_address_gets_voices_path() {
    assert_eq!(voice_base("https://h:29203"), "https://h:29203/voice");
    assert_eq!(voice_base("https://h:29203/"), "https://h:29203/voice");
    assert_eq!(
        voice_base("https://tunnel.example.com/voice"),
        "https://tunnel.example.com/voice"
    );
}

#[test]
fn the_channel_is_found_by_name() {
    let chans = json!([
        {"id": 3, "name": "Dispatch", "talkback": false},
        {"id": 7, "name": "Band talkback", "talkback": true},
    ]);
    assert_eq!(find_channel(&chans, "Band talkback"), Ok(7));
    assert_eq!(find_channel(&chans, "band TALKBACK"), Ok(7));
    assert!(
        find_channel(&chans, "Dispatch")
            .unwrap_err()
            .contains("not a talkback")
    );
    assert!(find_channel(&chans, "Choir").is_err());
    assert!(find_channel(&Value::Null, "Band talkback").is_err());
    // Two of one name: the talkback channel, whichever comes first.
    let twice = json!([
        {"id": 3, "name": "Band", "talkback": false},
        {"id": 9, "name": "band", "talkback": true},
        {"id": 7, "name": "Band", "talkback": true},
    ]);
    assert_eq!(find_channel(&twice, "Band"), Ok(7));
    assert_eq!(find_channel(&twice, "BAND"), Ok(9));
}

#[test]
fn a_password_goes_with_the_join() {
    let c = TalkbackConfig::from_json(&json!({"voice": info(), "token": "idn1.a.b",
            "password": "s3cret"}))
    .unwrap();
    assert_eq!(c.password.as_deref(), Some("s3cret"));
    let none = TalkbackConfig::from_json(&json!({"voice": info(), "token": "idn1.a.b",
            "password": ""}))
    .unwrap();
    assert_eq!(none.password, None);
    assert!(TalkbackConfig::from_json(&json!({"voice": info(), "password": 5})).is_err());

    let (inner, calls, _) = stand_in(Some("s3cret"));
    inner.on_event(hello(false, &[]));
    assert_eq!(calls.lock_ok()[1], Call::Join(7, Some("s3cret".into())));
}

/// Stereo in: mono out, a sample a frame, anything not a number as silence.
#[test]
fn the_microphone_is_made_mono() {
    let mut m = Mic::default();
    let stereo: Vec<f32> = (0..44_100).flat_map(|_| [0.5f32, 0.5]).collect();
    let mut n = 0;
    for c in stereo.chunks(882) {
        n += m.convert(c, 2).len();
    }
    assert_eq!(n, 44_100);
    let same = m.convert(&[0.25, f32::NAN, 0.75, 0.25], 2).to_vec();
    assert_eq!(same, [0.125, 0.5]);
}

#[test]
fn events_and_status_are_json() {
    let e = TalkbackEvent::Refused {
        reason: "no".into(),
    };
    assert_eq!(e.to_json()["type"], "refused");
    let s = TalkbackStatus {
        channel: "Band talkback".into(),
        frame_ms: 10,
        ..TalkbackStatus::default()
    };
    let j = s.to_json();
    assert_eq!(
        (j["frame_ms"].as_u64(), j["transport"].is_null()),
        (Some(10), true)
    );
}

/// What the stand-in Voice session was asked.
#[derive(Debug, Clone, PartialEq)]
enum Call {
    Join(u32, Option<String>),
    Leave(u32),
    Talk(u32),
    TalkStop,
    Volume(u32),
}

#[derive(Default)]
struct StandIn {
    calls: Arc<Mutex<Vec<Call>>>,
    stats: Arc<Mutex<Stats>>,
}

impl Voice for StandIn {
    fn join(&self, channel: u32, password: Option<&str>) {
        self.calls
            .lock_ok()
            .push(Call::Join(channel, password.map(str::to_owned)));
    }
    fn leave(&self, channel: u32) {
        self.calls.lock_ok().push(Call::Leave(channel));
    }
    fn talk_start(&self, channel: u32) {
        self.calls.lock_ok().push(Call::Talk(channel));
    }
    fn talk_stop(&self) {
        self.calls.lock_ok().push(Call::TalkStop);
    }
    fn set_channel_volume(&self, channel: u32, _gain: f32) {
        self.calls.lock_ok().push(Call::Volume(channel));
    }
    fn push_mic_f32(&self, _pcm: &[f32], _rate: u32) -> io::Result<()> {
        Ok(())
    }
    fn stats(&self) -> Stats {
        *self.stats.lock_ok()
    }
    fn channel_latency(&self, _channel: u32) -> Option<(idn_voice_client::Latency, u32)> {
        None
    }
    fn close(&self) {}
}

type Calls = Arc<Mutex<Vec<Call>>>;
type Events = Arc<Mutex<Vec<TalkbackEvent>>>;

/// Talkback's state machine over a stand-in session (no server): what it asked of
/// the session and the events it gave the app.
fn stand_in(password: Option<&str>) -> (Inner, Calls, Events) {
    let si = StandIn::default();
    let calls = si.calls.clone();
    let events: Events = Arc::default();
    let e2 = events.clone();
    let inner = Inner::new(
        "Band talkback".into(),
        password.map(str::to_owned),
        Box::new(si),
        Box::new(move |e: TalkbackEvent| e2.lock_ok().push(e)),
    );
    (inner, calls, events)
}

/// A `hello` listing the talkback channel (7) beside another; `joined` as the server
/// gives it on a resumed session.
fn hello(resumed: bool, joined: &[u32]) -> VoiceEvent {
    VoiceEvent::Hello {
        resumed,
        hello: json!({"t": "hello", "resumed": resumed,
                "channels": [{"id": 3, "name": "Dispatch", "talkback": false},
                             {"id": 7, "name": "Band talkback", "talkback": true}],
                "joined": joined.iter().map(|c| json!({"channel": c, "may_talk": true}))
                    .collect::<Vec<_>>()}),
    }
}

fn take<T>(m: &Arc<Mutex<Vec<T>>>) -> Vec<T> {
    std::mem::take(&mut *m.lock_ok())
}

fn talk(on: bool, why: Option<&str>) -> VoiceEvent {
    VoiceEvent::Talk {
        on,
        why: why.map(str::to_owned),
    }
}

#[test]
fn the_channel_is_joined_once_and_a_held_talk_asked_once_through_a_reconnect() {
    let (inner, calls, events) = stand_in(None);
    inner.on_event(VoiceEvent::Connected(Transport::Quic));
    inner.on_event(hello(false, &[]));
    assert_eq!(take(&calls), [Call::Volume(7), Call::Join(7, None)]);
    assert_eq!(
        take(&events),
        [TalkbackEvent::Connected {
            transport: Transport::Quic
        }]
    );

    // Pressed before the join's answer: asked once it comes.
    inner.talk_start().unwrap();
    assert!(take(&calls).is_empty());
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: true,
    });
    assert_eq!(take(&calls), [Call::Talk(7)]);
    inner.on_event(talk(true, None));
    assert_eq!(
        take(&events),
        [
            TalkbackEvent::Ready {
                channel: 7,
                may_talk: true
            },
            TalkbackEvent::Talking {
                on: true,
                why: None
            },
        ]
    );
    assert!(inner.status().talking);

    // The link drops; a fresh session: the client joins again and starts the held
    // talk again itself. Nothing asked here.
    inner.on_event(VoiceEvent::Reconnecting {
        attempt: 0,
        why: "timed out".into(),
    });
    assert!(!inner.status().talking && inner.status().held);
    inner.on_event(VoiceEvent::Connected(Transport::Quic));
    inner.on_event(hello(false, &[]));
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: true,
    });
    inner.on_event(talk(false, Some("replaced")));
    inner.on_event(talk(true, None));
    assert_eq!(take(&calls), [Call::Volume(7)], "no join and no talk again");
    assert_eq!(
        take(&events),
        [
            TalkbackEvent::Lost {
                reason: "timed out".into()
            },
            TalkbackEvent::Connected {
                transport: Transport::Quic
            },
            TalkbackEvent::Ready {
                channel: 7,
                may_talk: true
            },
            TalkbackEvent::Talking {
                on: true,
                why: None
            },
        ]
    );

    // A resumed session kept the channel: nothing asked, joined at once.
    inner.on_event(VoiceEvent::Reconnecting {
        attempt: 0,
        why: "moved".into(),
    });
    inner.on_event(hello(true, &[7]));
    assert_eq!(take(&calls), [Call::Volume(7)]);
    let s = inner.status();
    assert!(s.joined && s.held);

    // Released, pressed again: a new talk.
    inner.talk_stop();
    inner.on_event(talk(false, Some("released")));
    inner.talk_start().unwrap();
    assert_eq!(take(&calls), [Call::TalkStop, Call::Talk(7)]);
}

#[test]
fn a_talk_the_server_ends_or_refuses_is_over() {
    let (inner, calls, events) = stand_in(None);
    inner.on_event(hello(false, &[]));
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: true,
    });
    inner.talk_start().unwrap();
    take(&calls);
    take(&events);
    // A lost link or no sound: the client starts it again, the app still holds it.
    inner.on_event(talk(false, Some("link lost")));
    assert!(inner.status().held);
    // A time limit: over, refused, not asked again on the next join.
    inner.on_event(talk(false, Some("time limit")));
    let ev = take(&events);
    assert!(matches!(&ev[1], TalkbackEvent::Refused { reason } if reason.contains("time limit")));
    assert_eq!(
        ev[2],
        TalkbackEvent::Talking {
            on: false,
            why: Some("time limit".into())
        }
    );
    assert!(!inner.status().held);
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: true,
    });
    assert!(take(&calls).is_empty());

    // The server refuses a talk asked: over. One not asked (an old one): nothing.
    inner.talk_start().unwrap();
    inner.on_event(VoiceEvent::Error {
        what: Some("talk".into()),
        error: "no".into(),
        code: None,
        channel: None,
    });
    assert_eq!(
        take(&events)[1],
        TalkbackEvent::Refused {
            reason: "no".into()
        }
    );
    assert!(!inner.status().held);
    inner.on_event(VoiceEvent::Error {
        what: Some("talk".into()),
        error: "old".into(),
        code: None,
        channel: None,
    });
    assert!(take(&events).is_empty());
}

#[test]
fn a_user_who_may_not_talk_is_refused() {
    let (inner, calls, events) = stand_in(None);
    inner.on_event(hello(false, &[]));
    inner.talk_start().unwrap();
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: false,
    });
    assert_eq!(
        take(&calls),
        [Call::Volume(7), Call::Join(7, None)],
        "no talk"
    );
    assert!(matches!(take(&events)[1], TalkbackEvent::Refused { .. }));
    assert!(matches!(inner.talk_start(), Err(Error::NotAllowed(_))));
}

/// A refusal of the channel lets a held talk go: a later join that may talk starts
/// none nobody pressed for.
#[test]
fn a_refused_channel_lets_the_held_talk_go() {
    let joined = |may_talk| VoiceEvent::Joined {
        channel: 7,
        may_talk,
    };
    // May not talk, then given the right: the next join asks nothing.
    let (inner, calls, _) = stand_in(None);
    inner.on_event(hello(false, &[]));
    inner.talk_start().unwrap();
    inner.on_event(joined(false));
    assert!(!inner.status().held);
    inner.on_event(VoiceEvent::Reconnecting {
        attempt: 0,
        why: "x".into(),
    });
    inner.on_event(hello(false, &[]));
    inner.on_event(joined(true));
    assert!(!take(&calls).contains(&Call::Talk(7)), "no talk asked");
    // Out of the channel while talking, joined again: nothing asked.
    inner.talk_start().unwrap();
    assert_eq!(take(&calls), [Call::Talk(7)]);
    inner.on_event(VoiceEvent::Left {
        channel: 7,
        why: "removed".into(),
    });
    assert!(!inner.status().held);
    inner.on_event(joined(true));
    assert!(take(&calls).is_empty());
    // The join refused.
    let (inner, calls, _) = stand_in(None);
    inner.on_event(hello(false, &[]));
    inner.talk_start().unwrap();
    inner.on_event(VoiceEvent::Error {
        what: Some("join".into()),
        error: "wrong password".into(),
        code: None,
        channel: None,
    });
    assert!(!inner.status().held);
    inner.on_event(joined(true));
    assert!(!take(&calls).contains(&Call::Talk(7)));
    // No such channel at the hello.
    let (inner, calls, _) = stand_in(None);
    inner.talk_start().unwrap();
    inner.on_event(VoiceEvent::Hello {
        resumed: false,
        hello: json!({"channels": []}),
    });
    assert!(!inner.status().held);
    inner.on_event(hello(false, &[]));
    inner.on_event(joined(true));
    assert!(!take(&calls).contains(&Call::Talk(7)));
}

#[test]
fn out_of_the_channel_it_is_joined_again_on_the_next_session() {
    let (inner, calls, events) = stand_in(None);
    inner.on_event(hello(false, &[]));
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: true,
    });
    inner.on_event(VoiceEvent::Left {
        channel: 7,
        why: "removed".into(),
    });
    assert!(matches!(
        take(&events).last(),
        Some(TalkbackEvent::Refused { .. })
    ));
    take(&calls);
    inner.on_event(VoiceEvent::Reconnecting {
        attempt: 0,
        why: "x".into(),
    });
    inner.on_event(hello(false, &[]));
    assert_eq!(take(&calls), [Call::Volume(7), Call::Join(7, None)]);
}

#[test]
fn a_channel_made_again_is_left_and_the_new_one_joined() {
    let (inner, calls, _) = stand_in(None);
    inner.on_event(hello(false, &[]));
    inner.on_event(VoiceEvent::Joined {
        channel: 7,
        may_talk: true,
    });
    inner.talk_start().unwrap();
    take(&calls);
    inner.on_event(VoiceEvent::Reconnecting {
        attempt: 0,
        why: "x".into(),
    });
    inner.on_event(VoiceEvent::Hello {
        resumed: false,
        hello: json!({"channels": [{"id": 8, "name": "Band talkback", "talkback": true}]}),
    });
    assert_eq!(
        take(&calls),
        [
            Call::Volume(8),
            Call::TalkStop,
            Call::Leave(7),
            Call::Join(8, None)
        ]
    );
    inner.on_event(VoiceEvent::Joined {
        channel: 8,
        may_talk: true,
    });
    assert_eq!(take(&calls), [Call::Talk(8)]);
}

#[test]
fn closed_is_for_good_and_the_status_follows_the_clients_settings() {
    let si = StandIn::default();
    let stats = si.stats.clone();
    let inner = Inner::new(
        "Band talkback".into(),
        None,
        Box::new(si),
        Box::new(|_: TalkbackEvent| {}),
    );
    // A `settings` the client took in: shown without a reconnect.
    {
        let mut s = stats.lock_ok();
        s.latency = idn_voice_client::Latency::Low;
        s.frame_ms = 10;
    }
    assert_eq!(
        (inner.status().latency.as_str(), inner.status().frame_ms),
        ("low", 10)
    );
    inner.on_event(VoiceEvent::Closed {
        why: "token expired".into(),
    });
    assert!(inner.status().closed);
    assert!(matches!(inner.talk_start(), Err(Error::Closed)));
}
