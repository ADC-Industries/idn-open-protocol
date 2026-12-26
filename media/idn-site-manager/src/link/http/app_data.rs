//! App data on Voice's connection over HTTP, for an application that reads the event
//! stream there (`GET /api/stream`): a `voice.data` request answered, a push, and the
//! sessions there are. The checks and the work are
//! [`SiteManager::answer_data`], [`SiteManager::send_data`] and
//! [`SiteManager::voice_sessions`], as an embedding program calls them. An administrator's
//! (the API key is one): they speak as the site's program. Not audited, and a payload is
//! shown nowhere.

use super::*;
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
        Code::NotRunning => StatusCode::SERVICE_UNAVAILABLE,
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

/// `POST /api/voice/data {"keys": […], "topic", "payload"}`: `{"sessions"}`, how many it
/// was handed to.
pub(super) async fn push(State(app): State<App>, c: Caller, Json(b): Json<PushBody>) -> Response {
    done(&app, &c, link_needs("POST", "voice_data"), move |sm| {
        let sessions = sm.send_data(&b.keys, &b.topic, &b.payload)?;
        Ok(Json(serde_json::json!({ "sessions": sessions })).into_response())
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
            let sm = SiteManager::start(Config {
                data_dir: dir,
                endpoint: Some(SidecarOptions {
                    revocations_first: false,
                    voice: true,
                    messaging: None,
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
        assert_eq!(push("person:U17", "due"), (200, json!({"sessions": 1})));
        let got = next(&mut ann, "t", "data");
        assert_eq!(got, json!({"t": "data", "topic": "due", "payload": "now"}));
        assert_eq!(push("person:U18", "due"), (200, json!({"sessions": 0})));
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
        let pushed = a.call("POST", "/api/voice/data", &push);
        assert_eq!(pushed, (200, json!({"sessions": 1})));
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
