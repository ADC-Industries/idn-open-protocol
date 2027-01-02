//! App data on Voice's connection over HTTP, for an application that reads the event
//! stream there (`GET /api/stream`): a `voice.data` request answered, a push, what became
//! of one, and the sessions there are. The checks and the work are
//! [`SiteManager::answer_data`], [`SiteManager::send_data`], [`SiteManager::data_state`] and
//! [`SiteManager::voice_sessions`], as an embedding program calls them. An administrator's
//! (the API key is one): they speak as the site's program. Not audited, and a payload is
//! shown nowhere.

use super::*;
use crate::link::server::sidecar::DeliveryNotice;
use idn_common::code::{Code, Refusal};
use idn_web::axum::refused as refused_as;

/// `f` done for a caller of at least `need`, on an application's endpoint. (Off the
/// runtime's workers: a Voice stopping meanwhile may be let go here last.)
async fn done(
    app: &App,
    c: &Caller,
    need: Role,
    f: impl FnOnce(&SiteManager) -> Result<Response, Refusal> + Send + 'static,
) -> Response {
    if let Err(e) = c.need(app, need) {
        return e;
    }
    if app.sm.sidecar().is_none() {
        return refused_as(
            StatusCode::CONFLICT,
            Code::Unsupported,
            "app data over HTTP is an application's endpoint's, as the event stream is \
             (IDN_SIDECAR): the program a whole Site Manager runs in calls its handle",
        );
    }
    let sm = app.sm.clone();
    tokio::task::spawn_blocking(move || f(&sm))
        .await
        .unwrap_or_else(|_| Err(Code::Internal.why("app data: the call didn't finish")))
        .unwrap_or_else(not_done)
}

fn not_done(e: Refusal) -> Response {
    let status = match e.code {
        Code::BadRequest => StatusCode::BAD_REQUEST,
        Code::TurnedOff => StatusCode::FORBIDDEN,
        Code::NotFound => StatusCode::NOT_FOUND,
        Code::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        Code::NotRunning | Code::NotReached => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    refused_as(status, e.code, e)
}

/// (No `Debug`, nor of the next: a payload is shown nowhere.)
#[derive(Deserialize)]
pub(super) struct AnswerBody {
    status: String,
    #[serde(default)]
    payload: Option<String>,
}

/// `POST /api/voice/data/{request}/answer {"status", "payload"?}`: 204, or 404 when the
/// request isn't waiting.
pub(super) async fn answer(
    State(app): State<App>,
    c: Caller,
    Path(request): Path<u64>,
    Json(b): Json<AnswerBody>,
) -> Response {
    done(
        &app,
        &c,
        link_needs("POST", "voice_data_answer"),
        move |sm| {
            sm.answer_data(request, &b.status, b.payload)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        },
    )
    .await
}

#[derive(Deserialize)]
pub(super) struct PushBody {
    keys: Vec<String>,
    topic: String,
    payload: String,
}

/// `POST /api/voice/data {"keys": […], "topic", "payload"}`: `{"sessions", "push", "kept"}`,
/// how many it was handed to, its id, and how many apps away now it is kept for.
pub(super) async fn push(State(app): State<App>, c: Caller, Json(b): Json<PushBody>) -> Response {
    done(&app, &c, link_needs("POST", "voice_data"), move |sm| {
        let pushed = sm.send_data(&b.keys, &b.topic, &b.payload)?;
        Ok(Json(pushed).into_response())
    })
    .await
}

/// `GET /api/voice/push/{push}`: `[{"push", "key", "session", "state"}]`, or 404 when it isn't
/// known any more.
pub(super) async fn pushed(State(app): State<App>, c: Caller, Path(push): Path<u64>) -> Response {
    done(&app, &c, link_needs("GET", "voice_push"), move |sm| {
        let all = sm.data_state(push)?;
        let all: Vec<_> = all.into_iter().map(DeliveryNotice::from).collect();
        Ok(Json(all).into_response())
    })
    .await
}

/// `GET /api/voice/sessions`: `[{"key", "session", "name", "connected"}]`.
pub(super) async fn sessions(State(app): State<App>, c: Caller) -> Response {
    done(&app, &c, link_needs("GET", "voice_sessions"), |sm| {
        Ok(Json(sm.voice_sessions()?).into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::server::{Config, OffSite, SidecarOptions};
    use serde_json::{Value, json};
    use tungstenite::client::IntoClientRequest as _;

    type Socket = tungstenite::WebSocket<std::net::TcpStream>;

    /// An application's endpoint with Voice, served on a port of its own under its key.
    struct Endpoint {
        sm: SiteManager,
        key: &'static str,
        port: u16,
        stop: tokio::sync::watch::Sender<bool>,
        served: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl Endpoint {
        async fn start(dir: std::path::PathBuf, key: &'static str) -> Endpoint {
            Endpoint::start_as(dir, key, false, None).await
        }

        /// `elsewhere`: Voice is a program's of its own. `messaging`: the option.
        async fn start_as(
            dir: std::path::PathBuf,
            key: &'static str,
            elsewhere: bool,
            messaging: Option<bool>,
        ) -> Endpoint {
            let sm = SiteManager::start(Config {
                data_dir: dir,
                endpoint: Some(SidecarOptions {
                    revocations_first: false,
                    voice: true,
                    voice_elsewhere: elsewhere,
                    messaging,
                    voice_https: Some(None),
                }),
                off_site: OffSite {
                    stun: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
            let opts = RouterOptions {
                voice: true,
                voice_routes: None,
                trust: TrustedProxies::default(),
            };
            let api = router_opts(sm.clone(), key.into(), opts);
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let (stop, served) = serve(l, api);
            Endpoint {
                sm,
                key,
                port,
                stop,
                served,
            }
        }

        /// [`stop`](Self::stop), its store closed after it: it can be started again.
        fn stop_whole(self, rt: &tokio::runtime::Runtime) {
            let closed = self.sm.closed_probe();
            rt.block_on(self.stop());
            idn_common::testing::wait_for("the endpoint closed", Duration::from_secs(30), || {
                closed.is_closed()
            });
        }

        async fn stop(self) {
            let within = Duration::from_secs(4);
            let _ = tokio::time::timeout(within, self.sm.shutdown()).await;
            let _ = self.stop.send(true);
            let _ = tokio::time::timeout(within, self.served).await;
        }

        /// A request with the bearer token `key`: the status and the JSON answered.
        fn call_as(&self, key: &str, method: &str, path: &str, body: &Value) -> (u16, Value) {
            let sent = (!body.is_null()).then(|| body.to_string());
            let (status, out) = idn_web::httpc::request(
                method,
                &format!("http://127.0.0.1:{}{path}", self.port),
                &[
                    ("Authorization".into(), format!("Bearer {key}")),
                    ("Content-Type".into(), "application/json".into()),
                    ("X-Forwarded-Proto".into(), "https".into()),
                ],
                sent.as_deref().map(str::as_bytes),
                false,
                Duration::from_secs(10),
            )
            .unwrap();
            (status, serde_json::from_slice(&out).unwrap_or_default())
        }

        fn call(&self, method: &str, path: &str, body: &Value) -> (u16, Value) {
            self.call_as(self.key, method, path, body)
        }

        fn answer(&self, request: u64, body: &Value) -> (u16, Value) {
            self.call("POST", &format!("/api/voice/data/{request}/answer"), body)
        }

        fn socket(&self, path: &str, key: &str) -> Socket {
            let tcp = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = format!("ws://127.0.0.1:{}{path}", self.port)
                .into_client_request()
                .unwrap();
            let h = req.headers_mut();
            h.insert("authorization", format!("Bearer {key}").parse().unwrap());
            h.insert("x-forwarded-proto", "https".parse().unwrap());
            tungstenite::client(req, tcp).expect("the socket opens").0
        }

        /// The application's reader of the event stream, over HTTP.
        fn reader(&self) -> Socket {
            let mut ws = self.socket("/api/stream", self.key);
            next(&mut ws, "msg", "hello");
            ws
        }

        /// Person `U17` signed in by the application, connected to Voice.
        fn person(&self) -> Socket {
            let who = json!({"person": {"id": "U17", "name": "Ann", "channels": []}});
            let (status, made) = self.call("POST", "/voice/api/person", &who);
            assert_eq!(status, 200, "{made}");
            let mut ws = self.socket("/voice/ws", made["credential"].as_str().unwrap());
            next(&mut ws, "t", "hello");
            ws
        }
    }

    /// The next message on `ws` whose `field` is `is` (others passed over).
    fn next(ws: &mut Socket, field: &str, is: &str) -> Value {
        loop {
            match ws.read() {
                Ok(tungstenite::Message::Text(m)) => {
                    let v: Value = serde_json::from_str(m.as_str()).unwrap_or_default();
                    if v[field] == is {
                        return v;
                    }
                }
                Ok(_) => {}
                Err(e) => panic!("no {is}: {e}"),
            }
        }
    }

    /// The person on `ws` asks; the request's number, as the reader `stream` is told it.
    fn ask(ws: &mut Socket, stream: &mut Socket, id: &str) -> u64 {
        let m = json!({"t": "data", "id": id, "topic": "orders/new", "payload": "one"});
        ws.send(tungstenite::Message::text(m.to_string())).unwrap();
        let notice = next(stream, "type", "voice.data");
        assert_eq!(notice["body"]["id"], id);
        assert_eq!(notice["body"]["from"]["key"], "person:U17");
        notice["body"]["request"].as_u64().unwrap()
    }

    /// An application that reads the stream over HTTP takes part whole: it answers, pushes
    /// and lists the sessions, each held to what the calls in process are.
    #[test]
    fn a_request_is_answered_and_a_push_sent_over_http() {
        let d = idn_common::testing::TempDir::new("idn-sm-app-data-http");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let a = rt.block_on(Endpoint::start(d.join("a"), "key-of-a"));
        let (mut stream, mut ann) = (a.reader(), a.person());

        let n = ask(&mut ann, &mut stream, "r-1");
        let code = |(status, v): (u16, Value)| {
            assert_eq!(v["ok"], false, "{v}");
            (status, v["code"].as_str().unwrap_or_default().to_owned())
        };
        let ok = json!({"status": "ok", "payload": "taken"});
        assert_eq!(code(a.answer(n + 1, &ok)), (404, "not_found".into()));
        // Refused for what is in it: it still waits.
        let bad = json!({"status": "Not OK"});
        assert_eq!(code(a.answer(n, &bad)), (400, "bad_request".into()));
        let long = json!({"status": "ok", "payload": "x".repeat(16_385)});
        assert_eq!(code(a.answer(n, &long)), (413, "too_large".into()));
        assert_eq!(a.answer(n, &ok), (204, Value::Null));
        let got = next(&mut ann, "t", "data_answer");
        assert_eq!(
            got,
            json!({"t": "data_answer", "id": "r-1", "status": "ok", "payload": "taken"})
        );
        assert_eq!(code(a.answer(n, &ok)), (404, "not_found".into()), "once");

        let (status, list) = a.call("GET", "/api/voice/sessions", &Value::Null);
        assert_eq!((status, list.as_array().map(Vec::len)), (200, Some(1)));
        assert_eq!(list[0]["key"], "person:U17");
        assert_eq!(list[0]["name"], "Ann");
        assert_eq!(list[0]["connected"], true);
        assert!(list[0]["session"].is_u64(), "{list}");

        let push = |key: &str, topic: &str| {
            let body = json!({"keys": [key], "topic": topic, "payload": "now"});
            a.call("POST", "/api/voice/data", &body)
        };
        let (status, sent) = push("person:U17", "due");
        assert_eq!((status, &sent["sessions"]), (200, &json!(1)), "{sent}");
        assert_eq!(sent["kept"], 0);
        let got = next(&mut ann, "t", "data");
        assert_eq!(got, json!({"t": "data", "topic": "due", "payload": "now"}));
        // This client doesn't acknowledge: told so at once, and as long as it is asked for.
        let became = json!({"push": sent["push"], "key": "person:U17",
            "session": list[0]["session"], "state": "no_ack"});
        assert_eq!(
            next(&mut stream, "type", "voice.data_delivered")["body"],
            became
        );
        let of = |push: &Value| a.call("GET", &format!("/api/voice/push/{push}"), &Value::Null);
        assert_eq!(of(&sent["push"]), (200, json!([became])));
        assert_eq!(code(of(&json!(7))), (404, "not_found".into()));
        let (status, none) = push("person:U18", "due");
        assert_eq!((status, &none["sessions"]), (200, &json!(0)));
        assert_eq!(of(&none["push"]), (200, json!([])));
        let e = code(push("person:U17", "no spaces"));
        assert_eq!(e, (400, "bad_request".into()));

        // Speaking as the site's program is an administrator's: an operator's token isn't
        // enough, and no token at all is nobody.
        let engine = crate::tokens::SITE_API;
        let scope = idn_open_protocol::trust::token::Scope::Control;
        let (operator, _) =
            a.sm.authority()
                .issue_token("app:x", "app:x", engine, "*", scope, 600)
                .unwrap();
        let path = "/api/voice/sessions";
        let refused = a.call_as(&operator, "GET", path, &Value::Null);
        assert_eq!(code(refused), (403, "not_allowed".into()));
        let refused = a.call_as("", "GET", path, &Value::Null);
        assert_eq!(code(refused), (401, "not_signed_in".into()));

        a.sm.set_voice_features(None, None, Some(false), "test")
            .unwrap();
        let e = code(push("person:U17", "due"));
        assert_eq!(e, (403, "turned_off".into()));
        drop((stream, ann));
        rt.block_on(a.stop());
    }

    /// Two tenants, the same person's key and the same request number at both: each
    /// application reaches its own people alone, and its key opens the other's nowhere.
    #[test]
    fn a_tenants_key_answers_no_other_tenants_request() {
        let d = idn_common::testing::TempDir::new("idn-sm-app-data-tenants");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let a = rt.block_on(Endpoint::start(d.join("a"), "key-of-a"));
        let b = rt.block_on(Endpoint::start(d.join("b"), "key-of-b"));
        let (mut stream_a, mut ann_a) = (a.reader(), a.person());
        let (mut stream_b, mut ann_b) = (b.reader(), b.person());

        let n = ask(&mut ann_b, &mut stream_b, "of-b");
        let path = format!("/api/voice/data/{n}/answer");
        let from_a = json!({"status": "from_a"});
        // A's key at B's door is nobody's; at its own the number isn't waiting.
        assert_eq!(b.call_as(a.key, "POST", &path, &from_a).0, 401);
        let push = json!({"keys": ["person:U17"], "topic": "t", "payload": "from a"});
        assert_eq!(b.call_as(a.key, "POST", "/api/voice/data", &push).0, 401);
        let sessions = "/api/voice/sessions";
        assert_eq!(b.call_as(a.key, "GET", sessions, &Value::Null).0, 401);
        assert_eq!(a.answer(n, &from_a).0, 404);
        // The same number waiting at both: A's answer goes to A's person.
        assert_eq!(ask(&mut ann_a, &mut stream_a, "of-a"), n);
        assert_eq!(a.answer(n, &from_a).0, 204);
        assert_eq!(next(&mut ann_a, "t", "data_answer")["status"], "from_a");
        let (status, pushed) = a.call("POST", "/api/voice/data", &push);
        assert_eq!((status, &pushed["sessions"]), (200, &json!(1)));
        assert_eq!(next(&mut ann_a, "t", "data")["payload"], "from a");
        // B's still waited, and gets B's alone.
        assert_eq!(b.answer(n, &json!({"status": "from_b"})).0, 204);
        assert_eq!(next(&mut ann_b, "t", "data_answer")["status"], "from_b");
        let push = json!({"keys": ["person:U17"], "topic": "t", "payload": "from b"});
        assert_eq!(b.call("POST", "/api/voice/data", &push).0, 200);
        assert_eq!(next(&mut ann_b, "t", "data")["payload"], "from b");
        drop((stream_a, ann_a, stream_b, ann_b));
        rt.block_on(async {
            a.stop().await;
            b.stop().await;
        });
    }

    /// With Voice in a program of its own an application goes on as before at the endpoint's
    /// address and with its key: it makes its talkback channel and writes the list of who may
    /// use it, its phones and people connect, app data goes both ways, the switches and the
    /// sessions are there. With that program gone each says `not_reached`; with the endpoint
    /// gone the key is good at the address on this machine.
    #[test]
    fn voice_in_a_program_of_its_own_is_at_the_endpoint_s_address() {
        let d = idn_common::testing::TempDir::new("idn-sm-endpoint-voice-elsewhere");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let start = || {
            let dir = d.path().to_owned();
            rt.block_on(Endpoint::start_as(dir, "key-of-a", true, None))
        };
        let a = start();
        let (none, channels) = (Value::Null, "/voice/api/channels");
        let gone = |(status, v): (u16, Value)| {
            assert_eq!(
                (status, v["code"].as_str()),
                (503, Some("not_reached")),
                "{v}"
            );
        };
        gone(a.call("GET", channels, &none));

        // An HTTPS port that another program has: Voice runs without it, and the endpoint
        // hears of it.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = idn_voice_server::Config::new(d.path());
        cfg.https = Some(held.local_addr().unwrap());
        (cfg.link, cfg.local_port) = (None, Some(0));
        cfg.site.refresh = Duration::from_millis(200);
        let server = idn_voice_server::run(cfg.clone()).unwrap();
        assert!(server.voice().is_some(), "{:?}", server.error());

        // The channel made, and its list written.
        let mut talkback = json!({"name": "Talkback", "kind": "walkie", "access": "auth",
            "talkback": true, "allow": []});
        let (status, made) = a.call("POST", channels, &talkback);
        assert_eq!(status, 200, "{made}");
        talkback["id"] = made["id"].clone();
        talkback["allow"] = json!([{"user": "phone:7"}, {"user": "phone:8"}]);
        let (status, changed) = a.call("POST", channels, &talkback);
        assert_eq!(status, 200, "{changed}");
        assert_eq!(
            changed["allow"].as_array().map(Vec::len),
            Some(2),
            "{changed}"
        );
        assert_eq!(a.call_as("another key", "GET", channels, &none).0, 401);
        let bad = a.call(
            "POST",
            channels,
            &json!({"name": "x", "kind": "y", "access": "z"}),
        );
        assert_eq!(bad.0, 400, "its own refusals go through: {}", bad.1);

        // A phone of the application's, and a person with app data.
        let (voice, scope) = (
            crate::tokens::VOICE_APP,
            idn_open_protocol::trust::token::Scope::Control,
        );
        let (token, _) =
            a.sm.authority()
                .issue_token("phone:7", "phone:7", voice, "*", scope, 600)
                .unwrap();
        let mut phone = a.socket("/voice/ws", &token);
        next(&mut phone, "t", "hello");
        let (mut stream, mut ann) = (a.reader(), a.person());
        let n = ask(&mut ann, &mut stream, "r-1");
        let ok = json!({"status": "ok", "payload": "taken"});
        assert_eq!(a.answer(n, &ok), (204, Value::Null));
        let got = next(&mut ann, "t", "data_answer");
        assert_eq!(
            (&got["id"], &got["payload"]),
            (&json!("r-1"), &json!("taken"))
        );
        let push = json!({"keys": ["person:U17"], "topic": "due", "payload": "now"});
        let (status, pushed) = a.call("POST", "/api/voice/data", &push);
        assert_eq!((status, &pushed["sessions"]), (200, &json!(1)));
        assert_eq!(next(&mut ann, "t", "data")["payload"], "now");
        let became = next(&mut stream, "type", "voice.data_delivered");
        assert_eq!(became["body"]["push"], pushed["push"]);
        assert_eq!(became["body"]["state"], "no_ack");
        let path = format!("/api/voice/push/{}", pushed["push"]);
        let (status, all) = a.call("GET", &path, &none);
        assert_eq!((status, &all[0]), (200, &became["body"]));
        let sessions = "/api/voice/sessions";
        let (status, list) = a.call("GET", sessions, &none);
        assert_eq!(
            (status, list.as_array().map(Vec::len)),
            (200, Some(2)),
            "{list}"
        );

        // The switches, the health, and what is told of Voice.
        let on = a.sm.set_voice_features(None, None, Some(false), "test");
        assert!(!on.unwrap().data);
        a.sm.set_voice_origins(&["https://app.example.com".to_owned()], "test")
            .unwrap();
        let within = Duration::from_secs(30);
        let health = || a.call("GET", "/api/health", &none).1;
        idn_common::testing::wait_for("the switch in the health", within, || {
            health()["voice"]["features"]["data"] == false
        });
        let now = health();
        assert_eq!(now["voice_elsewhere"]["reached"], true, "{now}");
        assert_eq!(now["voice_error"], "https_off", "{now}");
        let told = || {
            let all = a.sm.journal_log().after(0, 1000).unwrap();
            let mut failed = all
                .iter()
                .filter(|e| e["event"] == idn_voice_server::FAILED);
            failed.any(|e| e["part"] == "https")
        };
        idn_common::testing::wait_for("its event", within, told);
        let (_, info) = a.call("GET", "/api/voice", &none);
        assert_eq!(
            (&info["enabled"], &info["elsewhere"]),
            (&json!(true), &json!(true))
        );
        let local = info["local"].as_str().unwrap().to_owned();

        // A backup's copy of its open store: its own, whole.
        let vdir = d.join("voice");
        let copy = crate::backups::voice_store(&vdir).unwrap();
        let crate::backups::VoiceStore::Copy(bytes) = copy else {
            panic!("no copy of the store");
        };
        let copied = d.join("copied");
        std::fs::create_dir_all(&copied).unwrap();
        std::fs::write(copied.join("voice.redb"), bytes).unwrap();
        let copied = idn_voice::store::Store::open(&copied, None).unwrap();
        assert!(
            copied
                .channels()
                .unwrap()
                .iter()
                .any(|c| c.name == "Talkback")
        );
        drop((copied, phone, stream, ann));

        // The endpoint gone: the address on this machine takes the key as before. One the
        // endpoint said is nobody's (asked again here: that is remembered for a minute after its
        // last use) is still nobody's; one it was never asked about can't be told now.
        assert_eq!(a.call_as("another key", "GET", channels, &none).0, 401);
        a.stop_whole(&rt);
        let at_home = |key: &str| {
            let (status, _) = idn_web::httpc::request(
                "GET",
                &format!("{local}/api/channels"),
                &[("Authorization".into(), format!("Bearer {key}"))],
                None,
                false,
                Duration::from_secs(10),
            )
            .unwrap();
            status
        };
        assert_eq!(at_home("key-of-a"), 200);
        idn_common::testing::wait_for("the endpoint missed", within, || {
            server.health()["site"]["reached"] == false
        });
        assert_eq!((at_home("key-of-a"), at_home("another key")), (200, 401));
        assert_eq!(at_home("a-key-never-used-before"), 503);
        assert_eq!(at_home("idn1.bad.token"), 401);

        // Back, and then that program gone.
        let a = start();
        let (status, list) = a.call("GET", channels, &none);
        assert_eq!(status, 200, "{list}");
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == "Talkback")
        );
        server.stop();
        gone(a.call("GET", channels, &none));
        gone(a.call("POST", channels, &talkback));
        gone(a.call("GET", sessions, &none));
        gone(a.call("POST", "/api/voice/data", &push));
        let e = a.sm.set_voice_features(Some(false), None, None, "test");
        assert_eq!(e.unwrap_err().code, Code::NotReached);

        // And there again, with what it kept.
        let server = idn_voice_server::run(cfg).unwrap();
        idn_common::testing::wait_for("Voice running again", within, || {
            a.call("GET", channels, &none).0 == 200
        });
        assert_eq!(a.call("POST", channels, &talkback).0, 200);
        server.stop();
        rt.block_on(a.stop());
        drop(held);
    }

    /// The endpoint's `messaging` option is the Voice server's, taken when either starts, and by
    /// the rule it has in process: it counts where it differs from the last start's, so a switch
    /// changed since outlives a restart with the same option.
    #[test]
    fn the_endpoint_s_options_are_the_voice_server_s() {
        let d = idn_common::testing::TempDir::new("idn-sm-endpoint-voice-options");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let start = |messaging: Option<bool>| {
            let dir = d.path().to_owned();
            rt.block_on(Endpoint::start_as(dir, "key-of-a", true, messaging))
        };
        // Whether messaging is on, once this endpoint has heard how Voice is: told after its
        // options were taken. (Voice is on throughout.)
        let messaging = |a: &Endpoint| {
            let voice = || a.call("GET", "/api/health", &Value::Null).1["voice"].clone();
            idn_common::testing::wait_for("Voice's health", Duration::from_secs(30), || {
                !voice().is_null()
            });
            let on = voice()["features"].clone();
            assert_eq!(on["voice"], true, "{on}");
            on["messaging"] == true
        };
        let a = start(Some(false));
        let mut cfg = idn_voice_server::Config::new(d.path());
        (cfg.https, cfg.link, cfg.local_port) = (None, None, Some(0));
        cfg.site.refresh = Duration::from_millis(200);
        let server = idn_voice_server::run(cfg.clone()).unwrap();
        let on = server.voice().unwrap().hub.settings();
        assert_eq!((on.voice_on, on.messaging_on), (true, false));
        assert!(!messaging(&a));

        // Switched on by hand: the same option again leaves it.
        let on = a.sm.set_voice_features(None, Some(true), None, "test");
        assert!(on.unwrap().messaging);
        a.stop_whole(&rt);
        let a = start(Some(false));
        assert!(messaging(&a));
        a.stop_whole(&rt);
        // Another one counts, the Voice server running on.
        let a = start(None);
        assert!(messaging(&a));
        a.stop_whole(&rt);
        let a = start(Some(false));
        assert!(!messaging(&a));
        a.stop_whole(&rt);
        // A change asked for at once comes after the option, whichever got there first.
        let a = start(None);
        let on = a.sm.set_voice_features(None, Some(false), None, "test");
        assert!(!on.unwrap().messaging);
        idn_common::testing::wait_for("messaging off", Duration::from_secs(30), || !messaging(&a));
        assert!(!server.voice().unwrap().hub.settings().messaging_on);

        // Another option while the Voice server is stopped: taken as that one starts.
        server.stop();
        a.stop_whole(&rt);
        let a = start(Some(false));
        let server = idn_voice_server::run(cfg.clone()).unwrap();
        assert!(!messaging(&a));
        server.stop();
        a.stop_whole(&rt);
        let a = start(None);
        let server = idn_voice_server::run(cfg).unwrap();
        assert!(messaging(&a));
        server.stop();
        a.stop_whole(&rt);
    }

    /// An endpoint whose Voice couldn't start has it once what was in the way is gone, on the
    /// same routes: the health says so meanwhile, with when the next try is, and what needs
    /// Voice answers `not_running`.
    #[test]
    fn a_voice_that_starts_late_is_served_like_any() {
        let d = idn_common::testing::TempDir::new("idn-sm-endpoint-voice-late");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // (A folder where its database is to be.)
        let in_the_way = d.join("voice").join("voice.redb");
        std::fs::create_dir_all(&in_the_way).unwrap();
        let a = rt.block_on(Endpoint::start(d.path().to_owned(), "key-of-a"));
        let get = |path: &str| a.call("GET", path, &Value::Null);
        let (_, health) = get("/api/health");
        assert_eq!(health["voice_error"], "not_started", "{health}");
        assert!(health["voice_retry_at_ms"].is_u64(), "{health}");
        assert_eq!(get("/api/voice").1["enabled"], false);
        for path in ["/api/voice/sessions", "/voice/api/channels"] {
            assert_eq!(get(path).1["code"], "not_running", "{path}");
        }
        std::fs::remove_dir(&in_the_way).unwrap();
        idn_common::testing::wait_for("Voice running", Duration::from_secs(60), || {
            get("/api/voice").1["enabled"] == true
        });
        idn_common::testing::wait_for("its routes", Duration::from_secs(10), || {
            get("/voice/api/channels").0 == 200
        });
        let (_, health) = get("/api/health");
        assert!(health["voice_error"].is_null(), "{health}");
        assert!(health["voice_retry_at_ms"].is_null(), "{health}");
        rt.block_on(a.stop());
    }
}
