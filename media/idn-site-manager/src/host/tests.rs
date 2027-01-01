//! The hosted Site Manager's tests.

use super::*;

mod apis;
mod cloud;
mod cloud_restore;
mod hosted;
mod hosted_events;
mod machines;
mod restore;
mod start_stop;
mod tokens;

/// One HTTP/1.1 request to the link component's HTTP port: its status and JSON body.
fn link_http(
    at: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &str,
) -> (u16, serde_json::Value) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(at).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer.map_or(String::new(), |b| format!("Authorization: Bearer {b}\r\n"));
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: {at}\r\n{auth}Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out);
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (status, serde_json::from_str(body).unwrap_or_default())
}

/// A TLS connection to the API on `port` (its self-signed certificate taken).
fn tls(port: u16) -> rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream> {
    let cfg = Arc::new(idn_web::httpc::client_config(true).unwrap());
    let conn = rustls::ClientConnection::new(cfg, "localhost".try_into().unwrap()).unwrap();
    let s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    rustls::StreamOwned::new(conn, s)
}

/// A Site Manager with the link component and the LAN API, for the tests below.
fn with_link(name: &str) -> (idn_common::testing::TempDir, Handle) {
    let dir = idn_common::testing::TempDir::new(name);
    let site = start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(0),
            announce: false,
            link: Some(LinkComponent {
                http: "127.0.0.1:0".parse().unwrap(),
                api_key: "test-key-0123456789abcdef0123456789".into(),
                server: crate::link::server::Config::default(),
            }),
            ..Config::new(dir.to_path_buf())
        },
        |_| {},
    )
    .expect("it starts");
    (dir, site)
}

/// A Voice server in a program of its own runs on the Site Manager's folder `dir`, for all that
/// others can see, until this is dropped.
fn voice_server_on(dir: &std::path::Path) -> std::fs::File {
    let voice = dir.join("voice");
    std::fs::create_dir_all(&voice).unwrap();
    let f = std::fs::File::create(voice.join(idn_voice_server::one::FILE)).unwrap();
    f.lock().unwrap();
    f
}

/// A Site Manager's settings on the folder `dir`, with its link component's store named by
/// `at`.
fn on_folder(dir: &std::path::Path, at: Option<idn_store::Backend>) -> Config {
    Config {
        discovery_port: idn_common::testing::test_port(),
        announce: false,
        link: Some(LinkComponent {
            http: "127.0.0.1:0".parse().unwrap(),
            api_key: "test-key-0123456789abcdef0123456789".into(),
            server: crate::link::server::Config {
                store: crate::link::server::StoreAt {
                    at,
                    ..Default::default()
                },
                ..Default::default()
            },
        }),
        ..Config::new(dir.to_path_buf())
    }
}

/// One request to the LAN API (`/api/v1/…`, a query after `?`) in this process, as
/// `user` with a session: its status number and JSON body.
fn lan_api(
    site: &Handle,
    method: &str,
    path: &str,
    user: &str,
    body: &str,
) -> (u16, serde_json::Value) {
    let (status, out) = lan_bytes(site, method, path, user, body);
    (status, serde_json::from_slice(&out).unwrap_or_default())
}

/// [`lan_api`], the body as it came.
fn lan_bytes(site: &Handle, method: &str, path: &str, user: &str, body: &str) -> (u16, Vec<u8>) {
    let st = &site.api.as_ref().expect("the LAN API").state;
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let sid = st.sessions.create_for(user);
    let headers: std::collections::HashMap<String, String> = [
        ("cookie".to_owned(), format!("idn_site={sid}")),
        ("x-idn-node".to_owned(), "1".to_owned()),
    ]
    .into();
    let resp = st.serve(idn_web::Request {
        method: method.into(),
        path: path.into(),
        query: query.into(),
        headers,
        body: body.as_bytes().to_vec(),
        peer: std::net::IpAddr::from([127, 0, 0, 1]),
        tls: true,
    });
    let status = resp
        .status
        .split(' ')
        .next()
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, resp.body)
}

/// A machine of the site as the cloud backup sees it on the link: what it was sent, and
/// an answer listing its library's copy once it was sent a plan.
#[derive(Default)]
struct CloudMachine {
    /// It holds a library with files.
    library: bool,
    sent: std::sync::Mutex<Vec<serde_json::Value>>,
}

impl CloudMachine {
    fn sent(&self) -> Vec<serde_json::Value> {
        self.sent.lock_ok().clone()
    }
}

impl crate::machine_ops::LinkSide for CloudMachine {
    fn online(&self, _fp: &str) -> bool {
        true
    }

    fn request(
        &self,
        _fp: &str,
        kind: &str,
        payload: Vec<u8>,
        _timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        if kind == idn_storage::LINK_STORAGE {
            return Ok((idn_link::wire::ST_OK, b"{}".to_vec()));
        }
        assert_eq!(kind, idn_cloud::LINK_CLOUD);
        let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let mut sent = self.sent.lock_ok();
        sent.push(body);
        let copy = sent.iter().find(|b| b["plan"].is_object()).map(|b| {
            let p = &b["plan"];
            let folder = format!(
                "{}/library/{}",
                p["folder"].as_str().unwrap(),
                p["machine"].as_str().unwrap()
            );
            serde_json::json!({"location": p["location"], "machine": p["machine"], "jobs": [
                {"name": "library", "folder": folder, "running": false, "last_ok": 5,
                    "last_error": "", "location_failed": false, "failed_at": 0, "retry_at": 0}]})
        });
        let answer = serde_json::json!({"backup": copy,
            "has": {"library": self.library, "recordings": false},
            "restore": {"running": null, "last": null}});
        Ok((idn_link::wire::ST_OK, answer.to_string().into_bytes()))
    }
}

/// The site kept in `dir`, started.
fn cloud_site(dir: &std::path::Path) -> Handle {
    start(
        Config {
            discovery_port: idn_common::testing::test_port(),
            api_port: Some(idn_common::testing::test_port()),
            announce: false,
            ..Config::new(dir.join("site"))
        },
        |_| {},
    )
    .expect("it starts")
}

/// A site whose cloud backup is on, with one machine, `machine`: the site's folders, the
/// site and the machine's fingerprint. Copies go to `remote`, or to a folder of the
/// machine's own disk (then it alone copies, not the Site Manager).
fn with_cloud_backup(
    name: &str,
    machine: Arc<CloudMachine>,
    remote: Option<serde_json::Value>,
) -> (idn_common::testing::TempDir, Handle, String) {
    let dir = idn_common::testing::TempDir::new(name);
    let copies = dir.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let site = cloud_site(&dir);
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    site.authority()
        .enrol_approved(&key.spki(), "Stage PC", "app")
        .unwrap();
    let fp = site
        .authority()
        .devices()
        .into_iter()
        .find(|d| d.name == "Stage PC")
        .expect("the machine joined")
        .fingerprint;
    let state = &site.api.as_ref().expect("its API serves").state;
    *state.link_side.lock_ok() = Some(machine);
    let location = match remote {
        Some(r) => serde_json::json!({"id": "loc-copies", "name": "Copies", "remote": r}),
        None => serde_json::json!({"id": "loc-copies", "name": "Copies", "machine": fp,
            "remote": {"kind": "folder", "path": copies}}),
    };
    state
        .storage_command("storage.location_add", &location)
        .unwrap();
    // (The hours far from now: nothing is copied by itself.)
    let hour = u64::from(idn_open_protocol::localtime::now().hour);
    state
        .cloud_backup(&serde_json::json!({"on": true, "folder": "Church",
            "location": "loc-copies", "from_hour": (hour + 12) % 24,
            "to_hour": (hour + 13) % 24}))
        .unwrap();
    (dir, site, fp)
}

/// The site's cloud backup looked at again and again until `done`.
fn cloud_until(site: &Handle, what: &str, done: &dyn Fn() -> bool) {
    let state = &site.api.as_ref().expect("its API serves").state;
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < end, "{what}");
        state.cloud_poll();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A Site Manager alone, on ports of its own.
fn alone(dir: &std::path::Path) -> Config {
    Config {
        discovery_port: idn_common::testing::test_port(),
        announce: false,
        ..Config::new(dir)
    }
}
