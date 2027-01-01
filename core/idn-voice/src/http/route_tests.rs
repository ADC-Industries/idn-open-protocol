//! The routes as they are asked: every one behind its group's checks, and a store that
//! fails answered as the failure it is.

use super::router;
use crate::{Host, LoginRefused, User, Voice, VoiceConfig};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_common::testing::TempDir;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tower::ServiceExt as _;

/// Signs a request in by its `x-test-user` (`admin`, or anyone else; whether `untold` is
/// somebody can't be told, nor whose the key of that name is), and keeps the audit.
#[derive(Default)]
struct ByHeader {
    audit: Mutex<Vec<(String, Value)>>,
}

impl Host for ByHeader {
    fn session_user(&self, headers: &HeaderMap) -> Option<User> {
        let name = headers.get("x-test-user")?.to_str().ok()?.to_owned();
        (name != "untold").then(|| User {
            admin: name == "admin",
            roles: Vec::new(),
            name,
        })
    }
    fn unanswered(&self, headers: &HeaderMap) -> Option<Refusal> {
        let named = headers.get("x-test-user").is_some_and(|u| u == "untold");
        let untold = named || idn_web::bearer(headers) == Some("untold");
        untold.then(|| Code::Busy.why("later"))
    }
    fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
        Err(LoginRefused::Wrong)
    }
    fn users(&self) -> Vec<User> {
        Vec::new()
    }
    fn audit(&self, _: &str, action: &str, detail: Value) {
        self.audit.lock_ok().push((action.to_owned(), detail));
    }
}

impl ByHeader {
    /// The audit's lines since the last call, by action.
    fn audited(&self, action: &str) -> Vec<Value> {
        let all = std::mem::take(&mut *self.audit.lock_ok());
        (all.into_iter().filter(|(a, _)| a == action))
            .map(|(_, d)| d)
            .collect()
    }
}

struct Site {
    v: Voice,
    host: Arc<ByHeader>,
    _dir: TempDir,
}

impl Site {
    fn new(name: &str) -> Site {
        let dir = TempDir::new(name);
        let host = Arc::new(ByHeader::default());
        let mut cfg = VoiceConfig::new(dir.path().to_path_buf());
        cfg.cert_sha256 = None;
        cfg.urls = vec![];
        let v = Voice::start(cfg, host.clone()).unwrap();
        Site { v, host, _dir: dir }
    }

    /// What `method path` answers: its status and JSON. `here`: with the page's header;
    /// `user`: signed in as them.
    async fn ask(
        &self,
        method: &Method,
        path: &str,
        here: bool,
        user: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "voice.example.com")
            .header(header::CONTENT_TYPE, "application/json");
        if here {
            req = req.header("x-idn-voice", "1");
        }
        if let Some(u) = user {
            req = req.header("x-test-user", u);
        }
        let mut req = req.body(Body::empty()).unwrap();
        let peer: SocketAddr = "192.0.2.7:40000".parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        let r = router(self.v.clone()).oneshot(req).await.unwrap();
        let status = r.status();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&b).unwrap_or_default())
    }

    async fn as_admin(&self, method: Method, path: &str) -> (StatusCode, Value) {
        self.ask(&method, path, true, Some("admin")).await
    }
}

/// Every path given to `.route(` in the routes' own sources: a new one is walked without
/// being written here.
fn paths() -> Vec<String> {
    let mut all = Vec::new();
    for source in [
        include_str!("../http.rs"),
        include_str!("handsets.rs"),
        include_str!("people.rs"),
    ] {
        let code = source.split("#[cfg(test)]").next().unwrap();
        for at in code.split(".route(").skip(1) {
            let path = at.trim_start().strip_prefix('"').expect("a path");
            let path = path.split('"').next().unwrap();
            // (Each `{name}` as one part of a path.)
            let parts: Vec<&str> = path
                .split('/')
                .map(|p| if p.starts_with('{') { "1" } else { p })
                .collect();
            all.push(parts.join("/"));
        }
    }
    all
}

/// The routes with a rule of their own for who asks. One more is a decision: it is put here
/// and in `open_routes`.
const OPEN: [&str; 6] = [
    "/ws",
    "/api/login",
    "/api/logout",
    "/api/me",
    "/api/link/1",
    "/api/enrol",
];

/// Each route but the open ones refuses a change without the page's header, anyone not
/// signed in, and anyone who is no administrator, whatever the method. A sign-in and a
/// sign-out need the header too; an enrolment has its code instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_route_is_behind_its_checks() {
    let s = Site::new("voice-routes");
    let paths = paths();
    assert!(paths.len() > 35, "{paths:?}");
    for p in OPEN {
        assert!(paths.iter().any(|x| x == p), "{p}: no such route");
    }
    let changes = [Method::POST, Method::PUT, Method::DELETE];
    let admins = paths.iter().filter(|p| !OPEN.contains(&p.as_str()));
    for p in admins {
        for m in &changes {
            let at = format!("{m} {p}");
            // (Before who asks: an administrator's page that doesn't send it, too.)
            for user in [None, Some("ann"), Some("admin")] {
                let (st, v) = s.ask(m, p, false, user).await;
                if st == StatusCode::METHOD_NOT_ALLOWED {
                    continue; // (no such change)
                }
                assert_eq!(st, StatusCode::FORBIDDEN, "{at}: {v}");
                assert!(v["error"].as_str().unwrap().contains("X-IDN-Voice"), "{at}");
            }
        }
        for m in changes.iter().chain([&Method::GET]) {
            let at = format!("{m} {p}");
            let (st, v) = s.ask(m, p, true, None).await;
            if st == StatusCode::METHOD_NOT_ALLOWED {
                continue;
            }
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{at}: {v}");
            assert_eq!(v["code"], "not_signed_in", "{at}");
            let (st, v) = s.ask(m, p, true, Some("ann")).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{at}: {v}");
            assert_eq!(v["error"], "administrators only", "{at}");
        }
    }
    for p in ["/api/login", "/api/logout"] {
        let (st, v) = s.ask(&Method::POST, p, false, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{p}: {v}");
        assert!(v["error"].as_str().unwrap().contains("X-IDN-Voice"), "{p}");
    }
    let (_, v) = s.ask(&Method::POST, "/api/enrol", false, None).await;
    assert!(!v.to_string().contains("X-IDN-Voice"), "{v}");
}

/// Whoever can't be told now is asked to come again, never told that the credential is no
/// good; one that is known to be nobody's is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_not_told_is_not_refused_for_good() {
    let s = Site::new("voice-untold");
    let get = &Method::GET;
    let (st, v) = s.ask(get, "/api/handsets", true, Some("untold")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["code"], "busy");
    for (key, code) in [("untold", Code::Busy), ("nobody's", Code::NotSignedIn)] {
        let auth = json!({"t": "auth", "credential": key});
        let refused = super::people::sign_in(&s.v, &auth, true).await.err();
        assert_eq!(refused.map(|e| e.code), Some(code), "{key}");
    }
}

/// A store that doesn't take a handset's revoke or removal: 500 and the audit's line, never
/// "no such handset"; the handset is as listed, and the same request again does it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoke_the_store_refuses_is_a_failure_not_a_missing_handset() {
    let s = Site::new("voice-revoke-fails");
    let hub = &s.v.hub;
    let h = hub.handset_add("Truck 1").unwrap();
    let (_, credential) = hub.handset_issue(&h.id).unwrap();
    let list = || hub.handset_list()[0].clone();
    for (method, path, failed, done) in [
        (
            Method::POST,
            format!("/api/handsets/{}/revoke", h.id),
            "voice.handset.revoke_failed",
            "voice.handset.revoke",
        ),
        (
            Method::DELETE,
            format!("/api/handsets/{}", h.id),
            "voice.handset.remove_failed",
            "voice.handset.remove",
        ),
    ] {
        let before = list();
        hub.store.fail_record(1);
        s.host.audited("");
        let (st, v) = s.as_admin(method.clone(), &path).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{path}: {v}");
        assert_eq!(v["code"], "internal", "{path}");
        // As before, here and in the store.
        assert_eq!(list(), before, "{path}");
        assert_eq!(hub.store.handsets().unwrap().len(), 1, "{path}");
        let lines = s.host.audited(failed);
        assert_eq!(lines.len(), 1, "{path}");
        assert_eq!(lines[0]["handset"], h.id, "{path}");
        assert!(!lines[0].to_string().contains(&credential));
        if failed == "voice.handset.revoke_failed" {
            assert!(hub.handset_by_credential(&credential).is_some());
        }
        // The store well again.
        let (st, v) = s.as_admin(method, &path).await;
        assert_eq!(st, StatusCode::OK, "{path}: {v}");
        assert_eq!(s.host.audited(done).len(), 1, "{path}");
        assert!(hub.handset_by_credential(&credential).is_none(), "{path}");
    }
    // One that isn't there is still that, and nothing is audited.
    for (method, path) in [
        (Method::POST, "/api/handsets/nowhere/revoke"),
        (Method::DELETE, "/api/handsets/nowhere"),
    ] {
        let (st, v) = s.as_admin(method, path).await;
        assert_eq!(
            (st, &v["code"]),
            (StatusCode::NOT_FOUND, &json!("not_found"))
        );
    }
    assert!(s.host.audit.lock_ok().is_empty());
}

/// The same for a person: their credential works on, and the caller is told so (it was told
/// its request was wrong).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_the_store_wont_remove_is_a_failure() {
    let s = Site::new("voice-person-fails");
    let hub = &s.v.hub;
    let kim = serde_json::from_value(json!({"id": "K1", "name": "Kim"})).unwrap();
    let given = hub.person_put(kim, false, None, false, "test").unwrap();
    let credential = given["credential"].as_str().unwrap();
    hub.store.fail_record(1);
    let (st, v) = s.as_admin(Method::DELETE, "/api/person/K1").await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    assert_eq!(v["code"], "internal");
    assert!(hub.person_by_credential(credential).is_some());
    assert_eq!(hub.store.people().unwrap().len(), 1);
    assert_eq!(s.host.audited("voice.person.remove_failed").len(), 1);
    let (st, v) = s.as_admin(Method::DELETE, "/api/person/K1").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(hub.person_by_credential(credential).is_none());
    assert!(hub.store.people().unwrap().is_empty());
}
