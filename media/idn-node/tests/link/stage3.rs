//! Stage 3 (idn-site-manager.md §SM.10, idn-site-manager.md §SM.15): remote support's testable core without a real display or
//! FFmpeg — the synthetic capture backend and the recording input backend stand in for
//! the platform ones. A Site Manager and a Node: users and roles; a screen session whose
//! pictures reach the relay; input injected and the clipboard read back; chat shown on
//! the station; and the append-only audit.

use crate::common;
use common::{dir, free_tcp, free_udp, link_config, wait};

use idn_node::link::client::{LinkClient, LinkConfig};
use idn_node::link::modules::Supervisor;
use idn_site_manager::link::server::{Config, Door, Listen, OffSite, Role, SiteManager};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

struct Hub {
    rt: tokio::runtime::Runtime,
    sm: SiteManager,
}

fn hub(d: &Path) -> Hub {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let udp = free_udp();
    let sm = rt
        .block_on(SiteManager::start(Config {
            data_dir: d.join("hub"),
            door: Door::Own(format!("127.0.0.1:{udp}").parse().unwrap()),
            listen: Listen {
                public_urls: vec![format!("idn://127.0.0.1:{udp}")],
                ..Listen::default()
            },
            off_site: OffSite {
                stun: Vec::new(),
                ..OffSite::default()
            },
            ..Config::default()
        }))
        .unwrap();
    Hub { rt, sm }
}

fn node(d: &Path, h: &Hub, name: &str) -> LinkClient {
    // Input recorded here (no uinput device to send it to on a test machine; without one
    // a real machine answers that input can't reach its screen).
    // SAFETY: set before the Node or its helper starts, no other thread reads it yet.
    unsafe { std::env::set_var("IDN_INPUT_RECORD", "1") };
    // Remote support is a module, off until turned on (§N.47).
    std::fs::create_dir_all(d.join("node")).unwrap();
    std::fs::write(d.join("node/node.toml"), "[remote]\nenabled = true\n").unwrap();
    let n = LinkClient::start(link_config(d.join("node"), name)).unwrap();
    n.enrol(
        &h.sm
            .mint_token(None, BTreeMap::new(), Duration::from_secs(60))
            .unwrap()
            .0,
    )
    .unwrap();
    wait("online", 20, || n.status().connected);
    n
}

#[test]
fn users_have_roles() {
    let d = dir("users");
    let h = hub(&d);
    h.sm.set_user("sam", "password1", Some(Role::Operator))
        .unwrap();
    h.sm.set_user("viv", "password2", Some(Role::Viewer))
        .unwrap();
    assert_eq!(h.sm.verify_user("sam", "password1"), Some(Role::Operator));
    assert_eq!(h.sm.verify_user("viv", "password2"), Some(Role::Viewer));
    assert_eq!(h.sm.verify_user("sam", "wrong"), None);
    assert_eq!(h.sm.verify_user("nobody", "password1"), None);
    // A short password is refused.
    assert!(h.sm.set_user("tim", "short", Some(Role::Viewer)).is_err());
    let names: Vec<_> = h.sm.users().unwrap().into_iter().map(|(n, _)| n).collect();
    assert!(names.contains(&"sam".to_owned()) && names.contains(&"viv".to_owned()));
    assert!(h.sm.remove_user("sam").unwrap());
    assert_eq!(h.sm.verify_user("sam", "password1"), None);
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn a_screen_session_streams_input_flows_and_chat_shows() {
    let d = dir("screen");
    let h = hub(&d);
    let n = node(&d, &h, "Station1");
    // The supervisor handles remote.* commands (and keeps the chat queue).
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let _cmds = idn_node::link::modules::dispatch(&n, sup.clone());
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    // The site's unattended support on (§N.48.3): nobody is asked first.
    sup.remote().set_unattended(true);

    // Start a controlling, silent session.
    let (session, w, hgt) =
        h.rt.block_on(h.sm.start_screen(
            &fp,
            serde_json::json!({ "control": true, "notify": false, "fps": 10 }),
            "sam",
        ))
        .expect("start screen");
    assert_eq!((w, hgt), (1280, 720), "synthetic backend size");

    // Pictures reach the relay; the first a browser sees is a keyframe.
    let (mut rx, keyframe, control, got_fp) = h.sm.screen_watch(&session).expect("session");
    assert!(control && got_fp == fp);
    let rec = keyframe.or_else(|| {
        h.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .ok()
                .and_then(Result::ok)
        })
    });
    let rec = rec.expect("a picture reached the relay");
    assert_eq!(rec[0], 1, "the first picture is a keyframe");

    // Input: set then read the clipboard, round-tripped through the recording injector.
    let ans =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([
                { "t": "move", "x": 100, "y": 200 },
                { "t": "key", "code": "KeyA", "down": true },
                { "t": "clipboardset", "text": "from the viewer" },
                { "t": "clipboardget" },
            ]),
        ))
        .expect("send input");
    assert_eq!(
        ans.get("clipboard").and_then(|c| c.as_str()),
        Some("from the viewer")
    );

    // Chat: shown on the station (queued for the helper by the time the command is
    // answered), and audited.
    h.rt.block_on(h.sm.send_chat(&fp, "sam", "are you there?"))
        .expect("chat");
    let pending = sup.pending_chat();
    assert!(
        pending.iter().any(|m| m.text == "are you there?"),
        "chat reached the station's queue: {pending:?}"
    );

    // The audit has the session start, the chat, and the machine's own records.
    let log = h.sm.audit_log(0, 100).unwrap();
    let kinds: Vec<String> = log
        .iter()
        .map(|(_, r)| {
            r.get("action")
                .and_then(|k| k.as_str())
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    assert!(kinds.iter().any(|k| k == "session.start"), "{kinds:?}");
    assert!(kinds.iter().any(|k| k == "chat"), "{kinds:?}");

    // Watching, then leaving, ends the session on its own (idn-site-manager.md §SM.10.3): a screen is
    // captured only while someone watches. Two viewers: it ends when the last leaves.
    h.sm.viewer_joined(&session);
    h.sm.viewer_joined(&session);
    h.rt.block_on(h.sm.viewer_left(&session));
    assert!(!h.sm.screens().is_empty(), "one viewer still watching");
    h.rt.block_on(h.sm.viewer_left(&session));
    assert!(
        h.sm.screens().is_empty(),
        "the last viewer left, so it ended"
    );

    // Stopping an already-ended session is harmless.
    h.rt.block_on(h.sm.stop_screen(&session, "sam")).unwrap();

    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn screen_and_input_go_through_the_session_helper() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let d = dir("worker");
    let h = hub(&d);
    let n = node(&d, &h, "Station2");
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let cmds = idn_node::link::modules::dispatch(&n, sup.clone());
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    // The site's unattended support on (§N.48.3): nobody is asked first.
    sup.remote().set_unattended(true);

    // The Node's local API, which the helper connects to as the worker.
    let token = idn_node::link::local_api::token(&d.join("node")).unwrap();
    let port = free_tcp();
    let router =
        idn_node::link::local_api::router_with(n.clone(), token.clone(), cmds, Some(sup.clone()));
    // Bound before anything may connect: a listener bound inside the task can come
    // after the first caller.
    let l =
        h.rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", port)))
            .unwrap();
    h.rt.spawn(async move {
        let _ = idn_node::link::local_api::serve(l, router, std::future::pending()).await;
    });

    // The helper's worker loop (synthetic capture, recording injector on Linux).
    let stop = Arc::new(AtomicBool::new(false));
    let (base, tok, st) = (
        format!("http://127.0.0.1:{port}"),
        token.clone(),
        stop.clone(),
    );
    h.rt.spawn(async move { idn_node::link::worker::run_worker(&base, &tok, st).await });
    wait("helper connected", 10, || sup.remote().has_worker());

    // A session now goes through the helper, not the Node directly.
    let (session, w, hgt) =
        h.rt.block_on(h.sm.start_screen(
            &fp,
            serde_json::json!({ "control": true, "notify": false, "fps": 10 }),
            "sam",
        ))
        .expect("start via helper");
    assert_eq!((w, hgt), (1280, 720));

    let (mut rx, keyframe, _c, _fp) = h.sm.screen_watch(&session).expect("session");
    let rec = keyframe.or_else(|| {
        h.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .ok()
                .and_then(Result::ok)
        })
    });
    assert_eq!(
        rec.expect("a picture via the helper")[0],
        1,
        "keyframe first"
    );

    // Input is injected by the helper (in-session); the clipboard round-trips.
    let ans =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([
                { "t": "clipboardset", "text": "via helper" },
                { "t": "clipboardget" },
            ]),
        ))
        .expect("input via helper");
    assert_eq!(
        ans.get("clipboard").and_then(|c| c.as_str()),
        Some("via helper")
    );

    h.rt.block_on(h.sm.stop_screen(&session, "sam")).unwrap();
    stop.store(true, Ordering::Relaxed);
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn without_unattended_support_a_session_nobody_can_allow_is_refused() {
    let d = dir("ask");
    let h = hub(&d);
    let n = node(&d, &h, "Station3");
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let _cmds = idn_node::link::modules::dispatch(&n, sup.clone());
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    // Unattended support is off by default: the person at the machine would be asked,
    // and with no desktop worker there is nobody to ask.
    assert!(!sup.remote().unattended());
    let e =
        h.rt.block_on(h.sm.start_screen(
            &fp,
            serde_json::json!({ "control": false, "fps": 10 }),
            "sam",
        ))
        .expect_err("refused");
    assert!(e.to_string().contains("nobody to ask"), "{e}");
    // A refusal, not a failure: the API answers it 403 (N19, Beta36).
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    // The refusal is audited, with its reason.
    wait("refusal audited", 10, || {
        h.sm.audit_log(0, 100).unwrap().iter().any(|(_, r)| {
            r.to_string().contains("refused") && r.to_string().contains("nobody to ask")
        })
    });
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

// ---- A machine that joined on the LAN, with no link (idn-site-manager.md §SM.10.7):
// remote support over its trust connection, the same session logic and picture records.

/// A machine on the hub's trust connection only: its membership issued by the hub's
/// authority (as a join approved on the LAN gives), its Node's remote support answering
/// the requests that come over the trust connection (what the Node's site loop does with
/// them, idn-node.md §N.11.2), and a link client that never links.
struct LanMachine {
    e: std::sync::Arc<idn_open_protocol::trust::Enrollment>,
    sup: std::sync::Arc<Supervisor>,
    n: LinkClient,
    fp: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _ds: idn_open_protocol::discovery::DiscoveryServer,
}

impl Drop for LanMachine {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.n.stop();
        self.e.close();
    }
}

/// A device enrolled at the hub's authority by `name`, on its trust connection (its key in
/// `d/node/trust`), and the site's Discovery Server it reaches the authority through.
fn trust_device(
    d: &Path,
    h: &Hub,
    name: &str,
) -> (
    std::sync::Arc<idn_open_protocol::trust::Enrollment>,
    idn_open_protocol::discovery::DiscoveryServer,
) {
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig, TrustState};
    // The site's Discovery Server with the hub's authority: its trust connections.
    let a = h.sm.authority().clone();
    let ds = a.discovery_server(0).unwrap();
    let state = d.join("node/trust");
    std::fs::create_dir_all(&state).unwrap();
    let key =
        idn_open_protocol::trust::pki::KeyFile::load_or_create(&state.join("device.key")).unwrap();
    let (cert, _) = a.enrol_approved(&key.spki(), name, "app").unwrap();
    idn_open_protocol::trust::install_issued(&state, &a.ca_der(), &cert).unwrap();
    let e = Enrollment::start(EnrollmentConfig {
        discovery_server: format!("127.0.0.1:{}", ds.port()),
        state_dir: state,
        name: name.into(),
        role: DeviceRole::App,
        passphrase: None,
    })
    .unwrap();
    wait("on the trust connection", 20, || {
        matches!(e.state(), TrustState::Enrolled { connected: true })
    });
    (e, ds)
}

fn lan_machine(d: &Path, h: &Hub, name: &str) -> LanMachine {
    // SAFETY: set before the Node or its helper starts, no other thread reads it yet.
    unsafe { std::env::set_var("IDN_INPUT_RECORD", "1") };
    std::fs::create_dir_all(d.join("node")).unwrap();
    std::fs::write(d.join("node/node.toml"), "[remote]\nenabled = true\n").unwrap();
    let (e, ds) = trust_device(d, h, name);
    let fp = e.fingerprint();
    // A Node's report: the site counts it an IDN Node on the trust connection.
    e.send_to_authority(
        &idn_open_protocol::xml::Element::new("idn_node_report")
            .with_attr("v", "1")
            .with_attr("name", name),
    );
    wait("reached over the LAN", 10, || {
        h.sm.remote_via(&fp) == Some("lan")
    });
    let n = LinkClient::start(link_config(d.join("node"), name)).unwrap();
    let sup = Supervisor::start(n.clone(), d.join("node"));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (e2, sup2, stop2) = (e.clone(), sup.clone(), stop.clone());
    std::thread::spawn(move || {
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(m) = e2.next_node_set(Duration::from_millis(200))
                && m.child("remote").is_some()
            {
                sup2.remote().serve_trust(&m, e2.clone());
            }
        }
    });
    LanMachine {
        e,
        sup,
        n,
        fp,
        stop,
        _ds: ds,
    }
}

/// The site audit's records of `action`.
fn audited(h: &Hub, action: &str) -> Vec<serde_json::Value> {
    h.sm.audit_log(0, 500)
        .unwrap()
        .into_iter()
        .map(|(_, r)| r)
        .filter(|r| r.get("action").and_then(|a| a.as_str()) == Some(action))
        .collect()
}

/// The first picture a browser would see for `session`.
fn first_picture(h: &Hub, session: &str) -> Vec<u8> {
    let (mut rx, keyframe, _control, _fp) = h.sm.screen_watch(session).expect("session");
    let rec = keyframe.or_else(|| {
        h.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .ok()
                .and_then(Result::ok)
        })
    });
    rec.expect("a picture reached the relay").to_vec()
}

/// A machine on the trust connection only, reporting as a Node, whose `site_settings`
/// pushes (idn-node.md §N.45) are kept as they come and answered taken, or refused with the
/// code `no` while that is set.
struct LanSettings {
    e: std::sync::Arc<idn_open_protocol::trust::Enrollment>,
    fp: String,
    got: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    no: std::sync::Arc<std::sync::Mutex<Option<&'static str>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _ds: idn_open_protocol::discovery::DiscoveryServer,
}

impl Drop for LanSettings {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.e.close();
    }
}

impl LanSettings {
    /// The newest settings it was pushed (null before any).
    fn last(&self) -> serde_json::Value {
        self.got.lock().unwrap().last().cloned().unwrap_or_default()
    }

    /// How many pushes came.
    fn pushes(&self) -> usize {
        self.got.lock().unwrap().len()
    }
}

fn lan_settings_machine(d: &Path, h: &Hub, name: &str) -> LanSettings {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (e, ds) = trust_device(d, h, name);
    let fp = e.fingerprint();
    e.send_to_authority(
        &idn_open_protocol::xml::Element::new(idn_open_protocol::node::report::ELEMENT)
            .with_attr("v", "1")
            .with_attr("name", name),
    );
    wait("reporting on the LAN", 10, || {
        h.sm.authority().node_online(&fp)
    });
    let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let no = std::sync::Arc::new(std::sync::Mutex::new(None::<&'static str>));
    let (e2, got2, no2, stop2) = (e.clone(), got.clone(), no.clone(), stop.clone());
    std::thread::spawn(move || {
        while !stop2.load(Ordering::Relaxed) {
            let Some(m) = e2.next_node_set(Duration::from_millis(200)) else {
                continue;
            };
            // (Held until the push is counted: the count then says how each was answered.)
            let refused = no2.lock().unwrap();
            if let Some(v) = m.attr("site_settings")
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(v)
            {
                got2.lock().unwrap().push(v);
            }
            let reply = idn_open_protocol::xml::Element::new("idn_node_set_result")
                .with_attr("id", m.attr("id").unwrap_or("0"));
            e2.send_to_authority(&match *refused {
                Some(code) => reply
                    .with_attr("ok", "false")
                    .with_attr("error", "not now")
                    .with_attr("code", code),
                None => reply.with_attr("ok", "true"),
            });
        }
    });
    LanSettings {
        e,
        fp,
        got,
        no,
        stop,
        _ds: ds,
    }
}

/// Settings a LAN machine answers with `not_running` (its modules not started yet) are sent
/// again until it takes them; refused for another reason, or taken, they aren't.
#[test]
fn settings_refused_on_the_lan_while_modules_start_are_sent_again() {
    // (Before anything else runs in this test.)
    unsafe { std::env::set_var("IDN_SETTINGS_RETRY_S", "1") };
    let d = dir("lan-settings-no");
    let h = hub(&d);
    let lan = lan_settings_machine(&d.join("lan"), &h, "Lan");
    let put = |name: &str| {
        let text =
            format!("[[modbus]]\nenabled = false\nname = \"{name}\"\naddress = \"127.0.0.1:1\"\n");
        h.rt.block_on(h.sm.put_module("site", name, &text)).unwrap();
    };
    // Nothing more comes over more than two rounds of the retry.
    let quiet = |what: &str| {
        let n = lan.pushes();
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(lan.pushes(), n, "{what}");
    };

    *lan.no.lock().unwrap() = Some("not_running");
    put("one");
    let n = lan.pushes();
    assert!(n >= 1, "sent at once");
    wait("sent again while its modules start", 10, || {
        lan.pushes() > n
    });
    let n = {
        let mut no = lan.no.lock().unwrap();
        *no = None;
        lan.pushes()
    };
    wait("sent once more, and taken", 10, || lan.pushes() > n);
    assert!(lan.last()["modules"]["one"].is_string());
    quiet("taken: not sent again");

    *lan.no.lock().unwrap() = Some("conflict");
    put("two");
    quiet("refused: not sent again");
    drop(lan);
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// One settings store (E6, idn-site-manager.md §SM.5.4): one write (a site option, then
/// module files) is what the site authority holds, what the store keeps, what `config_of`
/// gives, what a LAN machine is pushed on its trust connection and what a linked machine
/// is pushed over its link; a machine's own file wins over its tag's, which wins over the
/// site's.
#[test]
fn one_settings_write_reaches_every_reader() {
    let d = dir("one-settings");
    let h = hub(&d);
    let linked = node(&d.join("linked"), &h, "Linked");
    let fp =
        h.sm.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == "Linked")
            .unwrap()
            .fingerprint;
    let tags = BTreeMap::from([("plant".to_owned(), "PD".to_owned())]);
    h.rt.block_on(h.sm.set_tags(&fp, tags.clone())).unwrap();
    let lan = lan_settings_machine(&d.join("lan"), &h, "Lan");

    // A site option, through the authority.
    h.rt.block_on(h.sm.set_remote_unattended(true)).unwrap();
    let a = h.sm.authority();
    assert_eq!(
        a.options().for_device(&fp).bool("remote.unattended"),
        Some(true)
    );
    let kept = h.sm.settings().options().unwrap();
    assert_eq!(
        kept.version,
        a.options().version,
        "the store holds the authority's"
    );
    assert_eq!(
        kept.for_device(&lan.fp).bool("remote.unattended"),
        Some(true)
    );
    assert_eq!(
        h.sm.config_of(&lan.fp, &BTreeMap::new())["remote_unattended"],
        true
    );
    wait("the LAN machine's push", 10, || {
        lan.last()["remote_unattended"] == true
    });
    wait("the LAN machine's options/1", 10, || {
        lan.e
            .options()
            .for_device(&lan.fp)
            .bool("remote.unattended")
            == Some(true)
    });
    wait("the linked machine's push", 10, || {
        linked.site_config()["remote_unattended"] == true
    });

    // Module files at three scopes.
    let file = |who: &str| {
        format!("[[modbus]]\nenabled = false\nname = \"{who}\"\naddress = \"127.0.0.1:1\"\n")
    };
    let put = |scope: &str, text: &str| {
        h.rt.block_on(h.sm.put_module(scope, "silo", text)).unwrap();
    };
    put("site", &file("site"));
    wait("the site's file on the LAN", 10, || {
        lan.last()["modules"]["silo"] == file("site").as_str()
    });
    wait("the site's file on the link", 10, || {
        linked.site_config()["modules"]["silo"] == file("site").as_str()
    });
    put("tag:plant=PD", &file("tag"));
    put(&format!("machine:{fp}"), &file("machine"));
    assert_eq!(
        h.sm.config_of(&fp, &tags)["modules"]["silo"],
        file("machine").as_str()
    );
    assert_eq!(
        h.sm.config_of(&lan.fp, &BTreeMap::new())["modules"]["silo"],
        file("site").as_str(),
        "no tag, not its machine: the site's"
    );
    wait("the machine's own file on the link", 10, || {
        linked.site_config()["modules"]["silo"] == file("machine").as_str()
    });
    assert!(
        h.rt.block_on(h.sm.remove_module(&format!("machine:{fp}"), "silo"))
            .unwrap()
    );
    wait("the tag's file once its own is gone", 10, || {
        linked.site_config()["modules"]["silo"] == file("tag").as_str()
    });
    assert_eq!(lan.last()["modules"]["silo"], file("site").as_str());
    // The listing, by scope.
    let scopes: Vec<String> =
        h.sm.module_files()
            .unwrap()
            .into_iter()
            .map(|(scope, ..)| scope)
            .collect();
    assert_eq!(scopes, ["site", "tag:plant=PD"]);
    drop(lan);
    linked.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

#[test]
fn a_lan_machine_with_no_link_gets_remote_support_over_its_trust_connection() {
    let d = dir("lan-screen");
    let h = hub(&d);
    let m = lan_machine(&d, &h, "Station4");
    // The site's unattended support on (§SM.10.2), as the LAN's machines get it: the site's
    // options.
    h.rt.block_on(h.sm.set_remote_unattended(true)).unwrap();
    wait("the site's option on the machine", 10, || {
        m.e.options().for_device(&m.fp).bool("remote.unattended") == Some(true)
    });

    let (session, w, hgt) =
        h.rt.block_on(h.sm.start_screen(
            &m.fp,
            serde_json::json!({ "control": true, "notify": false, "fps": 10 }),
            "sam",
        ))
        .expect("start screen over the trust connection");
    assert_eq!((w, hgt), (1280, 720), "synthetic backend size");
    let listed = h.sm.screens();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["via"], "lan", "{listed:?}");

    // The machine's pictures come up its dedicated trust stream to the same relay; the
    // first a browser sees is a keyframe.
    assert_eq!(
        first_picture(&h, &session)[0],
        1,
        "the first picture is a keyframe"
    );

    // Input and the clipboard, over the trust connection's requests.
    let ans =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([
                { "t": "move", "x": 10, "y": 20 },
                { "t": "clipboardset", "text": "over the LAN" },
                { "t": "clipboardget" },
            ]),
        ))
        .expect("send input");
    assert_eq!(
        ans.get("clipboard").and_then(|c| c.as_str()),
        Some("over the LAN")
    );

    // Chat reaches the station.
    h.rt.block_on(h.sm.send_chat(&m.fp, "sam", "hello over the LAN"))
        .expect("chat");
    assert!(
        m.sup
            .pending_chat()
            .iter()
            .any(|c| c.text == "hello over the LAN")
    );

    // Audited: the Site Manager's start (unattended, by the LAN) and chat, and the
    // machine's own record of the start, sent up its trust connection.
    let starts = audited(&h, "session.start");
    assert!(
        starts.iter().any(|r| r["detail"]["via"] == "lan"
            && r["detail"]["unattended"] == true
            && r["detail"]["session"] == session.as_str()),
        "{starts:?}"
    );
    assert!(!audited(&h, "chat").is_empty());
    wait("the machine's own record of the start", 10, || {
        audited(&h, "remote")
            .iter()
            .any(|r| r["detail"]["event"] == "start" && r["detail"]["session"] == session.as_str())
    });

    // A stop ends it at both ends; the machine records the end.
    h.rt.block_on(h.sm.stop_screen(&session, "sam")).unwrap();
    assert!(h.sm.screens().is_empty());
    wait("the machine's own record of the end", 10, || {
        audited(&h, "remote")
            .iter()
            .any(|r| r["detail"]["event"] == "end" && r["detail"]["session"] == session.as_str())
    });
    assert!(!audited(&h, "session.end").is_empty());
    drop(m);
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// A stand-in for the desktop worker (idn-node.md §N.48.2): the person at the machine
/// answers `allow`; each session started gets a synthetic picture every 100 ms (every
/// fifth a keyframe: the first may come before the Node has the session) until it stops.
async fn fake_worker(
    url: String,
    token: String,
    allow: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use futures::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let (mut sink, mut stream) = ws.split();
    let (out, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    let mut running: std::collections::HashMap<String, std::sync::Arc<AtomicBool>> =
        Default::default();
    while let Some(Ok(msg)) = stream.next().await {
        let Message::Text(t) = msg else { continue };
        let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
        let session = v["session"].as_str().unwrap_or("").to_owned();
        let text = |v: serde_json::Value| Message::Text(v.to_string().into());
        match v["op"].as_str() {
            Some("ask") => {
                let _ = out.send(text(serde_json::json!({
                    "op": "answer", "session": session,
                    "allow": allow.load(Ordering::Relaxed),
                })));
            }
            Some("start") => {
                let _ = out.send(text(serde_json::json!({
                    "op": "size", "session": session, "width": 1280, "height": 720,
                })));
                let done = std::sync::Arc::new(AtomicBool::new(false));
                running.insert(session.clone(), done.clone());
                let out = out.clone();
                tokio::spawn(async move {
                    for i in 0..200i64 {
                        if done.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut b = vec![session.len() as u8];
                        b.extend_from_slice(session.as_bytes());
                        b.push(u8::from(i % 5 == 0));
                        b.extend_from_slice(&(i * 100).to_le_bytes());
                        b.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]);
                        if out.send(Message::Binary(b.into())).is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                });
            }
            Some("stop") => {
                if let Some(d) = running.remove(&session) {
                    d.store(true, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
}

#[test]
fn a_lan_machine_asks_first_refused_then_allowed() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let d = dir("lan-ask");
    let h = hub(&d);
    let m = lan_machine(&d, &h, "Station5");
    let start = |control: bool| {
        h.rt.block_on(h.sm.start_screen(
            &m.fp,
            serde_json::json!({ "control": control, "notify": false, "fps": 10 }),
            "sam",
        ))
    };
    // Unattended support off (the default): the person at the machine is asked first; with
    // no desktop worker nobody can be, so it is refused, and audited with the reason at
    // the Site Manager and by the machine.
    assert_eq!(
        m.e.options().for_device(&m.fp).bool("remote.unattended"),
        None
    );
    let e = start(false).expect_err("nobody to ask");
    assert!(e.to_string().contains("nobody to ask"), "{e}");
    assert!(h.sm.screens().is_empty());
    assert!(
        audited(&h, "session.refused")
            .iter()
            .any(|r| r["detail"]["unattended"] == false
                && r["detail"]["refused"] == true
                && r["detail"]["reason"]
                    .as_str()
                    .is_some_and(|w| w.contains("nobody to ask"))),
        "{:?}",
        audited(&h, "session.refused")
    );
    wait("the machine's own record of the refusal", 10, || {
        audited(&h, "remote")
            .iter()
            .any(|r| r["detail"]["event"] == "refused")
    });

    // The desktop worker, connected to the Node's local API: it asks the person.
    let cmds = idn_node::link::modules::dispatch(&m.n, m.sup.clone());
    let token = idn_node::link::local_api::token(&d.join("node")).unwrap();
    let port = free_tcp();
    let router = idn_node::link::local_api::router_with(
        m.n.clone(),
        token.clone(),
        cmds,
        Some(m.sup.clone()),
    );
    // Bound before the worker connects (else, on a busy machine, it may come first).
    let l =
        h.rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", port)))
            .unwrap();
    h.rt.spawn(async move {
        let _ = idn_node::link::local_api::serve(l, router, std::future::pending()).await;
    });
    let allow = Arc::new(AtomicBool::new(false));
    h.rt.spawn(fake_worker(
        format!("ws://127.0.0.1:{port}/remote/worker"),
        token,
        allow.clone(),
    ));
    wait("the desktop worker connected", 10, || {
        m.sup.remote().has_worker()
    });

    // The person says no.
    let e = start(true).expect_err("refused by the person");
    assert!(e.to_string().contains("refused by the person"), "{e}");
    assert!(h.sm.screens().is_empty());

    // The person says yes: the session starts, its pictures reach the relay over the
    // trust stream, and the start is audited as asked first.
    allow.store(true, Ordering::Relaxed);
    let (session, w, hgt) = start(true).expect("allowed");
    assert_eq!((w, hgt), (1280, 720));
    wait("a keyframe relayed over the trust stream", 10, || {
        h.sm.screen_watch(&session).is_some_and(|w| w.1.is_some())
    });
    assert_eq!(first_picture(&h, &session)[0], 1, "keyframe first");
    assert!(
        audited(&h, "session.start")
            .iter()
            .any(|r| r["detail"]["session"] == session.as_str()
                && r["detail"]["unattended"] == false
                && r["detail"]["via"] == "lan"),
        "{:?}",
        audited(&h, "session.start")
    );
    // Asked first, the notice is always shown, whatever the Site Manager asked.
    wait("the machine's record: started with its notice", 10, || {
        audited(&h, "remote").iter().any(|r| {
            r["detail"]["event"] == "start"
                && r["detail"]["session"] == session.as_str()
                && r["detail"]["notify"] == true
        })
    });
    // A viewer ends only their own session (§SM.10.7).
    let e =
        h.rt.block_on(h.sm.stop_screen_as(&session, "viv", false))
            .expect_err("another user's session");
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(h.sm.screens().len(), 1);
    h.rt.block_on(h.sm.stop_screen_as(&session, "sam", false))
        .unwrap();
    assert!(h.sm.screens().is_empty());
    drop(m);
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// Unattended support on for `m` (the site's option, as the LAN's machines read it) and a
/// control session started by "sam" over its trust connection.
fn lan_session(h: &Hub, m: &LanMachine) -> String {
    h.rt.block_on(h.sm.set_remote_unattended(true)).unwrap();
    wait("the site's option on the machine", 10, || {
        m.e.options().for_device(&m.fp).bool("remote.unattended") == Some(true)
    });
    let (session, _, _) =
        h.rt.block_on(h.sm.start_screen(
            &m.fp,
            serde_json::json!({ "control": true, "notify": false, "fps": 10 }),
            "sam",
        ))
        .expect("start screen over the trust connection");
    session
}

/// A clipboard or chat text over the cap is refused with an error at either end (§SM.10.7,
/// Sizes), and the machine's trust connection stays up: smaller ones still go through.
#[test]
fn an_oversize_clipboard_or_chat_is_refused_and_the_trust_session_stays() {
    use idn_open_protocol::trust::{MAX_REMOTE_TEXT, TrustState};
    let d = dir("lan-oversize");
    let h = hub(&d);
    let m = lan_machine(&d, &h, "Station6");
    let session = lan_session(&h, &m);
    let big = "x".repeat(MAX_REMOTE_TEXT + 1);

    // At the Site Manager: a viewer's clipboard, and chat.
    let e =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([{ "t": "clipboardset", "text": big }]),
        ))
        .expect_err("an oversize clipboard");
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
    assert!(e.to_string().contains("too large"), "{e}");
    let e =
        h.rt.block_on(h.sm.send_chat(&m.fp, "sam", &big))
            .expect_err("an oversize chat");
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{e}");
    // Quotes count as they travel (`\&quot;`): fewer of them fit.
    let quotes = "\"".repeat(MAX_REMOTE_TEXT / 7 + 1);
    assert!(
        h.rt.block_on(h.sm.send_chat(&m.fp, "sam", &quotes))
            .is_err()
    );

    // At the machine, whichever way a request came: refused with the reason.
    let refused = |kind: &str, payload: serde_json::Value| {
        h.rt.block_on(m.sup.remote().handle_request(
            kind,
            payload.to_string().as_bytes(),
            idn_node::link::remote::Uplink::Trust(m.e.clone()),
        ))
        .expect("a remote-support request")
    };
    let (st, why) = refused(
        "remote.input",
        serde_json::json!({ "session": session, "events": [{ "t": "clipboardset", "text": big }] }),
    );
    assert_ne!(st, 0);
    assert!(String::from_utf8_lossy(&why).contains("too large"));
    let (st, why) = refused(
        "remote.chat",
        serde_json::json!({ "from": "sam", "text": big }),
    );
    assert_ne!(st, 0);
    assert!(String::from_utf8_lossy(&why).contains("too large"));
    // The station's reply alike.
    assert!(m.sup.remote().chat_reply(&big).is_err());

    // The trust session is still up: the same session's input, and chat, go through.
    assert!(matches!(
        m.e.state(),
        TrustState::Enrolled { connected: true }
    ));
    assert_eq!(h.sm.remote_via(&m.fp), Some("lan"));
    let ans =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([
                { "t": "clipboardset", "text": "still here" },
                { "t": "clipboardget" },
            ]),
        ))
        .expect("send input after the refusals");
    assert_eq!(ans["clipboard"], "still here");
    h.rt.block_on(h.sm.send_chat(&m.fp, "sam", "small"))
        .expect("chat after the refusals");
    assert_eq!(h.sm.screens().len(), 1);
    h.rt.block_on(h.sm.stop_screen(&session, "sam")).unwrap();
    drop(m);
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// A session keeps the way it started (§SM.10.7): one started on the LAN goes on over the
/// trust connection when the machine's link comes up (the link's commands go unanswered
/// here: nothing on this machine takes them), and ends, saying why, when its trust
/// connection goes, rather than moving to the link.
#[test]
fn a_lan_session_keeps_its_way_when_a_link_comes_up() {
    let d = dir("lan-keeps-way");
    let h = hub(&d);
    // One key for the trust connection and the link (as the Node has): one machine.
    std::fs::create_dir_all(d.join("node/trust")).unwrap();
    idn_open_protocol::trust::pki::KeyFile::load_or_create(&d.join("node/trust/device.key"))
        .unwrap();
    std::fs::copy(d.join("node/trust/device.key"), d.join("node/device.key")).unwrap();
    let m = lan_machine(&d, &h, "Station7");
    let session = lan_session(&h, &m);
    assert_eq!(h.sm.screens()[0]["via"], "lan");

    // The link comes up: the machine is now reached by the link, the session isn't moved.
    m.n.enrol(
        &h.sm
            .mint_token(None, BTreeMap::new(), Duration::from_secs(60))
            .unwrap()
            .0,
    )
    .unwrap();
    wait("linked", 20, || m.n.status().connected);
    wait("reached by the link", 10, || {
        h.sm.remote_via(&m.fp) == Some("link")
    });
    let ans =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([
                { "t": "clipboardset", "text": "still the LAN" },
                { "t": "clipboardget" },
            ]),
        ))
        .expect("input over the trust connection with a link up");
    assert_eq!(ans["clipboard"], "still the LAN");
    h.rt.block_on(h.sm.send_chat(&m.fp, "sam", "chat the session's way"))
        .expect("chat the session's way");
    assert!(
        m.sup
            .pending_chat()
            .iter()
            .any(|c| c.text == "chat the session's way")
    );
    assert_eq!(h.sm.screens()[0]["via"], "lan");

    // The trust connection goes: the session ends, with its reason, not moved to the link.
    m.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    m.e.close();
    wait("off the trust connection", 20, || {
        !h.sm.authority().node_online(&m.fp)
    });
    assert_eq!(h.sm.remote_via(&m.fp), Some("link"));
    let e =
        h.rt.block_on(h.sm.send_input(
            &session,
            serde_json::json!([{ "t": "move", "x": 1, "y": 1 }]),
        ))
        .expect_err("the session's way is gone");
    assert!(
        matches!(
            e.kind(),
            std::io::ErrorKind::NotConnected | std::io::ErrorKind::NotFound
        ),
        "{e}"
    );
    assert!(h.sm.screens().is_empty());
    assert!(
        audited(&h, "session.end")
            .iter()
            .any(|r| r["detail"]["session"] == session.as_str()),
        "{:?}",
        audited(&h, "session.end")
    );
    drop(m);
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// `idn_node_message` is taken only from a Node's trust session (one that sent an
/// `idn_node_report`): another enrolled device's lands nowhere (§SM.10.7).
#[test]
fn a_node_message_from_a_device_that_is_not_a_node_is_dropped() {
    let d = dir("node-message-not-node");
    let h = hub(&d);
    let (e, _ds) = trust_device(&d, &h, "NotANode");
    let chat = |text: &str| {
        serde_json::json!({ "user": "station", "text": text, "to_station": false }).to_string()
    };
    e.send_node_message("audit.chat", &chat("from no Node"));
    // Then it reports as a Node: its messages are taken from now on, in order.
    e.send_to_authority(
        &idn_open_protocol::xml::Element::new("idn_node_report")
            .with_attr("v", "1")
            .with_attr("name", "NotANode"),
    );
    e.send_node_message("audit.chat", &chat("from a Node"));
    wait("the Node's message audited", 10, || {
        audited(&h, "chat")
            .iter()
            .any(|r| r["detail"]["text"] == "from a Node")
    });
    assert!(
        !audited(&h, "chat")
            .iter()
            .any(|r| r["detail"]["text"] == "from no Node"),
        "{:?}",
        audited(&h, "chat")
    );
    e.close();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// An alert of a machine on the link alone is in the site's journal once, as the machine's
/// whose link it came on, however often it is sent; it is no message for the application,
/// and what is no alert is refused.
#[test]
fn an_alert_over_the_link_is_journalled_once() {
    use idn_link::wire;
    use idn_open_protocol::xml::Element;
    let d = dir("link-alert");
    let h = hub(&d);
    let n = node(&d, &h, "Booth");
    let slot = n.site_slot().unwrap();
    let ask = |slot: &str, payload: String| {
        n.ask_site(
            slot,
            idn_link::alert::KIND,
            payload.into_bytes(),
            Duration::from_secs(10),
        )
    };
    let alert = |id: &str| {
        Element::new("idn_node_alert")
            .with_attr("id", id)
            .with_attr("app", "idn-switcher")
            .with_attr("level", "warning")
            .with_attr("fingerprint", &"0".repeat(64))
            .with_text("Cam 3 lost")
            .to_xml()
    };
    for id in ["a1", "a1", "a2"] {
        assert_eq!(ask(&slot, alert(id)).unwrap().0, wire::ST_OK);
    }
    let notes: Vec<_> =
        h.sm.journal_after(0, 1000)
            .unwrap()
            .into_iter()
            .filter(|e| e["event"] == "note")
            .collect();
    assert_eq!(notes.len(), 2, "{notes:?}");
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    for e in &notes {
        assert_eq!(e["fingerprint"], fp.as_str());
        assert_eq!(e["text"], "Cam 3 lost");
        assert_eq!(e["level"], "warning");
        assert_eq!(e["app"], "idn-switcher");
        assert_eq!(e["name"], "Booth");
    }
    let inbox = h.sm.inbox(0, 100).unwrap();
    assert!(inbox.iter().all(|i| i.3.kind != idn_link::alert::KIND));
    let other = Element::new("idn_node_report").to_xml();
    assert_eq!(ask(&slot, other).unwrap().0, wire::ST_REFUSED);
    // Not over another site's link.
    let e = ask("site-99", alert("a3")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotConnected);
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// A crash report of a machine on the link alone is listed once, as that machine's; what is
/// none, or has a name that is no report's, is refused.
#[test]
fn a_crash_report_over_the_link_is_kept_once() {
    use idn_link::wire;
    use idn_open_protocol::xml::Element;
    let d = dir("link-crash");
    let h = hub(&d);
    let n = node(&d, &h, "Booth");
    let slot = n.site_slot().unwrap();
    let ask = |m: Element| {
        let payload = m.to_xml().into_bytes();
        n.ask_site(
            &slot,
            idn_link::crash::KIND,
            payload,
            Duration::from_secs(10),
        )
        .unwrap()
        .0
    };
    let report = |name: &str, text: &str| {
        Element::new("idn_node_crash")
            .with_attr("name", name)
            .with_attr("app", "idn-switcher")
            .with_text(text)
    };
    let long = "a line <&> of it\n".repeat(16 << 10);
    let name = "crash-idn-switcher-20260102-101010-1.txt";
    assert_eq!(ask(report(name, &long)), wire::ST_OK);
    assert_eq!(ask(report(name, "again")), wire::ST_OK);
    assert_eq!(ask(report("../x.txt", "t")), wire::ST_REFUSED);
    assert_eq!(ask(Element::new("idn_node_alert")), wire::ST_REFUSED);
    let fp = h.sm.machines().unwrap()[0].fingerprint.clone();
    assert_eq!(h.sm.authority().crash_reports().len(), 1);
    let kept = h.sm.authority().crash_report(&fp, name).unwrap();
    assert_eq!(kept.trim_end(), long.trim_end());
    n.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}

/// A machine on the link alone (no trust connection): the Site Manager reads its Node's
/// report there, the one its settings are read from, as it sets them there; a machine
/// not on the link is offline; a link store with no Node says so.
#[test]
fn a_machine_on_the_link_alone_has_its_report_read_there() {
    use idn_node::link::sites::{Joined, LinkSite, SiteStore, Standalone};
    use idn_open_protocol::xml::Element;
    struct Reporting(Standalone, bool);
    impl SiteStore for Reporting {
        fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
            self.0.key()
        }
        fn active(&self) -> Option<LinkSite> {
            self.0.active()
        }
        fn join(&self, j: &Joined) -> std::io::Result<String> {
            self.0.join(j)
        }
        fn keep_crl(&self, slot: &str, der: &[u8]) {
            self.0.keep_crl(slot, der)
        }
        fn revoked(&self, site: &LinkSite) {
            self.0.revoked(site)
        }
        fn leave(&self) -> std::io::Result<()> {
            self.0.leave()
        }
        fn node_report(&self) -> Option<Element> {
            self.1.then(|| {
                Element::new(idn_open_protocol::node::report::ELEMENT)
                    .with_attr("name", "Booth")
                    .with_attr("lan_panel", "false")
            })
        }
    }
    let d = dir("link-report");
    let h = hub(&d);
    let start = |name: &str, node: bool| {
        let state = d.join(name);
        let n = LinkClient::start(LinkConfig {
            state_dir: state.clone(),
            name: name.into(),
            version: "test".into(),
            sites: Some(std::sync::Arc::new(Reporting(
                Standalone::open(&state).unwrap(),
                node,
            ))),
            settings: None,
            carrier: None,
        })
        .unwrap();
        n.enrol(
            &h.sm
                .mint_token(None, BTreeMap::new(), Duration::from_secs(60))
                .unwrap()
                .0,
        )
        .unwrap();
        wait("online", 20, || n.status().connected);
        let sup = Supervisor::start(n.clone(), state);
        let cmds = idn_node::link::modules::dispatch(&n, sup);
        (n, cmds)
    };
    let (booth, _booth_cmds) = start("Booth", true);
    let (bare, _bare_cmds) = start("Bare", false);
    let fp = |name: &str| {
        h.sm.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.name == name)
            .unwrap()
            .fingerprint
    };
    let a = h.sm.authority();
    assert!(!a.node_online(&fp("Booth")), "no trust connection");
    // (From this thread, outside the link's runtime, as the Site Manager's API asks.)
    let r = a
        .node_report_now(&fp("Booth"), Duration::from_secs(5))
        .expect("its report over the link");
    assert_eq!(r.fingerprint, fp("Booth"));
    assert_eq!(r.report.attr("name"), Some("Booth"));
    assert_eq!(r.address, None);
    // Not on the link (nor on the LAN): offline, at once.
    let at = std::time::Instant::now();
    let e = a
        .node_report_now(&"0".repeat(64), Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotConnected, "{e}");
    assert!(at.elapsed() < Duration::from_secs(2));
    // A link with no Node around it: refused with why.
    let e = a
        .node_report_now(&fp("Bare"), Duration::from_secs(5))
        .unwrap_err();
    assert!(e.to_string().contains("needs the IDN Node"), "{e}");
    booth.stop();
    bare.stop();
    h.rt.shutdown_timeout(Duration::from_secs(2));
}
