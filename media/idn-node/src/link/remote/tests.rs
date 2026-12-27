//! Remote support's tests.

use super::start::capture_size;
use super::viewer_input::clipboard_answer;
use super::*;
use crate::link::input::Event;

/// While a capture opens, the runtime's one thread goes on with its other work; one that
/// doesn't open in time, or whose thread ended, is refused.
#[test]
fn a_capture_is_waited_for_off_the_runtimes_thread() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (tx, rx) = tokio::sync::oneshot::channel();
        // (Sent by a task on the same thread: a wait that held it would never end.)
        tokio::spawn(async move {
            let _ = tx.send((1920, 1080));
        });
        let size = capture_size(rx, Duration::from_secs(20)).await;
        assert_eq!(size.unwrap(), (1920, 1080));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let e = capture_size(rx, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("in time"), "{e}");
        assert!(tx.send((1, 1)).is_err(), "nobody waits any more");
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(tx);
        assert!(capture_size(rx, Duration::from_secs(20)).await.is_err());
    });
}
use crate::link::worker::{CaptureParams, WorkerConn};
use idn_open_protocol::trust::MAX_REMOTE_TEXT;

/// A desktop switch: the old helper leaves before the service launches the new one.
/// The worker's session waits for it (no input meanwhile), and its capture is asked of
/// the new helper.
#[test]
fn a_worker_session_is_resumed_on_the_helper_that_connects_after_the_old_one_left() {
    let d = idn_common::testing::TempDir::new("remote-worker");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    let (old, _old_rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(old.clone(), false));
    let (tx, _frames) = tokio::sync::mpsc::channel(4);
    let p = CaptureParams {
        monitor: None,
        fps: 15,
        bitrate: 1_000_000,
        pointer: true,
    };
    let stop = Arc::new(AtomicBool::new(false));
    r.sessions.lock_ok().insert(
        "s1".into(),
        SessionHandle {
            stop: stop.clone(),
            want_key: Arc::new(AtomicBool::new(false)),
            user: "op".into(),
            controlling: true,
            notify: true,
            unasked: None,
            frame_tx: Some(Pictures::new(tx)),
            params: Some(p),
        },
    );
    r.detach_worker(&old);
    assert!(!stop.load(Ordering::Relaxed), "not ended at once");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let e = rt
        .block_on(r.input(br#"{"session":"s1","events":[]}"#))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
    let (new, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(new, true));
    let sent = WorkerConn::sent(&mut rx);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["op"], "start");
    assert_eq!(sent[0]["session"], "s1");
    assert_eq!(sent[0]["user"], "op");
    node.stop();
}

/// A worker session stopped while its helper is away (its pump still closing) takes no
/// more input: none reaches the Node's own injector.
#[test]
fn an_ended_session_takes_no_input_from_the_node() {
    let d = idn_common::testing::TempDir::new("remote-ended-input");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    let (old, _old_rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(old.clone(), false));
    let (tx, _frames) = tokio::sync::mpsc::channel(4);
    r.sessions.lock_ok().insert(
        "s1".into(),
        SessionHandle {
            stop: Arc::new(AtomicBool::new(false)),
            want_key: Arc::new(AtomicBool::new(false)),
            user: "op".into(),
            controlling: true,
            notify: true,
            unasked: None,
            frame_tx: Some(Pictures::new(tx)),
            params: Some(CaptureParams {
                monitor: None,
                fps: 15,
                bitrate: 1_000_000,
                pointer: true,
            }),
        },
    );
    r.detach_worker(&old);
    r.stop(br#"{"session":"s1"}"#).unwrap();
    // (Still listed until its pump closes.)
    assert!(r.sessions.lock_ok().contains_key("s1"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let e = rt
        .block_on(r.input(br#"{"session":"s1","events":[]}"#))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    node.stop();
}

/// A view-only session presses nothing on this machine, nor through the desktop helper;
/// neither does a session that isn't there. One that controls does.
#[test]
fn a_view_only_session_presses_nothing() {
    let d = idn_common::testing::TempDir::new("remote-view-only");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    let recording = input::Recording::default();
    let pressed = recording.events.clone();
    *r.injector.lock_ok() = Box::new(recording);
    for (id, controlling) in [("view", false), ("control", true)] {
        r.sessions.lock_ok().insert(
            id.into(),
            SessionHandle {
                stop: Arc::new(AtomicBool::new(false)),
                want_key: Arc::new(AtomicBool::new(false)),
                user: "op".into(),
                controlling,
                notify: true,
                unasked: None,
                frame_tx: None,
                params: None,
            },
        );
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let press = |session: &str| {
        let b = serde_json::json!({
            "session": session,
            "events": [{ "t": "key", "code": "KeyA", "down": true }],
        });
        rt.block_on(r.input(b.to_string().as_bytes()))
    };
    let refused = |session: &str, why: &str| {
        let e = press(session).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        assert!(e.to_string().contains(why), "{e}");
    };
    refused("view", "view-only");
    refused("nobody", "no such screen session");
    assert!(pressed.lock_ok().is_empty());
    press("control").unwrap();
    let key = Event::Key {
        code: "KeyA".into(),
        down: true,
    };
    assert_eq!(*pressed.lock_ok(), [key]);
    // With a desktop helper connected: nothing is sent to it.
    let (worker, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(worker, false));
    let _ = WorkerConn::sent(&mut rx);
    refused("view", "view-only");
    refused("nobody", "no such screen session");
    assert!(WorkerConn::sent(&mut rx).is_empty());
    assert_eq!(pressed.lock_ok().len(), 1);
    node.stop();
}

/// A picture's record byte for byte (idn-node.md §N.48.1): keyframe flag, timestamp (8,
/// LE), length (4, LE), the picture.
#[test]
fn a_picture_record_is_laid_out_as_specified() {
    assert_eq!(
        picture_record(true, 0x0102_0304_0506_0708, b"abc"),
        [1, 8, 7, 6, 5, 4, 3, 2, 1, 3, 0, 0, 0, b'a', b'b', b'c']
    );
    assert_eq!(
        picture_record(false, 1, b""),
        [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    );
}

/// A stop that comes while the person at the machine is asked ends the start refused,
/// the question taken off the screen (it went on, and opened the session for a viewer
/// already gone).
#[test]
fn a_stop_while_the_person_is_asked_ends_the_start() {
    let d = idn_common::testing::TempDir::new("remote-stop-asking");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    let (w, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(w, false));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let start = r.handle_request(
        "remote.screen.start",
        br#"{"session":"s1","user":"op"}"#,
        Uplink::Link(node.clone()),
    );
    let stop = async {
        // (The question on screen by then.)
        tokio::time::sleep(Duration::from_millis(200)).await;
        r.handle_request(
            "remote.screen.stop",
            br#"{"session":"s1"}"#,
            Uplink::Link(node.clone()),
        )
        .await
    };
    let (started, stopped) = rt.block_on(async {
        tokio::join!(tokio::time::timeout(Duration::from_secs(5), start), stop)
    });
    let (status, why) = started.expect("the start ended at the stop").unwrap();
    assert_eq!(status, wire::ST_REFUSED);
    assert!(String::from_utf8_lossy(&why).contains("stopped"));
    assert_eq!(stopped.unwrap().0, wire::ST_OK);
    assert!(r.sessions.lock_ok().is_empty());
    let ops: Vec<String> = WorkerConn::sent(&mut rx)
        .iter()
        .map(|v| v["op"].as_str().unwrap_or("").to_owned())
        .collect();
    assert!(
        ops.iter().any(|o| o == "ask") && ops.iter().any(|o| o == "ask_end"),
        "{ops:?}"
    );
    node.stop();
}

/// Another site, or none, while the person at the machine is asked and another session
/// runs: both end, the question off the screen, the helper told to stop the capture.
#[test]
fn every_session_ends_at_once_with_the_one_being_asked_for() {
    let d = idn_common::testing::TempDir::new("remote-stop-all");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    let (w, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(w, false));
    let running = r.session_for_tests("s0");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let start = r.handle_request(
        "remote.screen.start",
        br#"{"session":"s1","user":"op"}"#,
        Uplink::Link(node.clone()),
    );
    let left = async {
        // (The question on screen by then.)
        tokio::time::sleep(Duration::from_millis(200)).await;
        r.stop_all();
    };
    let (started, ()) = rt.block_on(async {
        tokio::join!(tokio::time::timeout(Duration::from_secs(5), start), left)
    });
    let (status, why) = started.expect("the start ended").unwrap();
    assert_eq!(status, wire::ST_REFUSED);
    assert!(String::from_utf8_lossy(&why).contains("stopped"));
    assert!(running.load(Ordering::Relaxed));
    let ops: Vec<(String, String)> = WorkerConn::sent(&mut rx)
        .iter()
        .map(|v| {
            let of = |k: &str| v[k].as_str().unwrap_or("").to_owned();
            (of("op"), of("session"))
        })
        .collect();
    let has = |op: &str, s: &str| ops.iter().any(|(o, x)| o == op && x == s);
    assert!(has("ask_end", "s1") && has("stop", "s0"), "{ops:?}");
    assert!(!has("start", "s1"), "{ops:?}");
    node.stop();
}

/// While the person at the machine is asked to allow a session, one that controls the
/// screen presses nothing (it could answer for them), and what it held is let go; once
/// they answered it controls again.
#[test]
fn no_input_is_taken_while_the_person_is_asked() {
    let d = idn_common::testing::TempDir::new("remote-asking-input");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    let recording = input::Recording::default();
    let pressed = recording.events.clone();
    *r.injector.lock_ok() = Box::new(recording);
    let _running = r.session_for_tests("s0");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let press = br#"{"session":"s0","events":[{"t":"key","code":"KeyA","down":true}]}"#;
    rt.block_on(r.input(press)).unwrap();
    assert_eq!(pressed.lock_ok().len(), 1);
    let (w, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(w.clone(), false));
    let _ = WorkerConn::sent(&mut rx);
    rt.block_on(async {
        let during = async {
            // (The question on screen by then.)
            tokio::time::sleep(Duration::from_millis(200)).await;
            let e = r.input(press).await.unwrap_err();
            assert!(e.to_string().contains("being asked"), "{e}");
            w.cancel_ask("s1");
        };
        let (allowed, ()) = tokio::join!(r.ask("s1", "op", false), during);
        assert!(allowed.is_err());
    });
    let ops: Vec<String> = WorkerConn::sent(&mut rx)
        .iter()
        .map(|v| v["op"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(ops, ["ask", "ask_end"], "no input");
    // What was held is let go of.
    assert_eq!(pressed.lock_ok().len(), 2);
    assert!(r.not_asking().is_ok());
    node.stop();
}

/// Remote support turned off while a session's capture opens, with nobody asked (the
/// site's unattended support on): the session is refused and its capture closed, not
/// run on.
#[test]
fn turned_off_while_the_capture_opens_ends_the_start() {
    let d = idn_common::testing::TempDir::new("remote-off-opening");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    r.set_unattended(true);
    let (w, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(w.clone(), false));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let start = r.handle_request(
        "remote.screen.start",
        br#"{"session":"s1","user":"op"}"#,
        Uplink::Link(node.clone()),
    );
    let off = async {
        // (The helper asked for its capture by then; it answers once remote support is
        // off.)
        tokio::time::sleep(Duration::from_millis(200)).await;
        r.set_enabled(false);
        w.answer_size("s1", (640, 480));
    };
    let (started, ()) = rt
        .block_on(async { tokio::join!(tokio::time::timeout(Duration::from_secs(5), start), off) });
    let (status, why) = started.expect("the start ended").unwrap();
    assert_eq!(status, wire::ST_REFUSED);
    assert!(String::from_utf8_lossy(&why).contains("remote support is off"));
    assert!(r.sessions.lock_ok().is_empty());
    let ops: Vec<String> = WorkerConn::sent(&mut rx)
        .iter()
        .map(|v| v["op"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(ops, ["start", "stop"], "its capture closed");
    node.stop();
}

/// The site's unattended support turned off ends the session that began without asking,
/// its capture too; one the person at the machine allowed goes on.
#[test]
fn unattended_support_off_ends_what_began_without_asking() {
    let d = idn_common::testing::TempDir::new("remote-unattended-off");
    let node = LinkClient::start(crate::link::client::LinkConfig {
        state_dir: d.to_path_buf(),
        name: "remote".into(),
        version: "test".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let r = Remote::new(node.clone(), true, Arc::new(LogStation::default()));
    r.set_unattended(true);
    let (w, mut rx) = WorkerConn::for_tests();
    assert!(r.attach_worker(w.clone(), false));
    let allowed = r.session_for_tests("asked");
    let unasked = r.session_for_tests("unasked");
    r.sessions.lock_ok().get_mut("unasked").unwrap().unasked = Some(Uplink::Link(node.clone()));
    r.set_unattended(true);
    r.end_not_allowed();
    assert!(!unasked.load(Ordering::Relaxed), "still allowed");
    r.set_unattended(false);
    assert!(unasked.load(Ordering::Relaxed));
    assert!(!allowed.load(Ordering::Relaxed), "the person allowed it");
    let ops: Vec<(String, String)> = WorkerConn::sent(&mut rx)
        .iter()
        .map(|v| {
            let of = |k: &str| v[k].as_str().unwrap_or("").to_owned();
            (of("op"), of("session"))
        })
        .collect();
    assert_eq!(ops, [("stop".to_owned(), "unasked".to_owned())]);
    node.stop();
}

/// The station's clipboard goes up only within the cap; over it, an error, never an
/// answer the trust connection can't carry.
#[test]
fn a_clipboard_over_the_cap_is_answered_with_an_error() {
    assert_eq!(clipboard_answer(None).unwrap(), serde_json::json!({}));
    let fits = "x".repeat(MAX_REMOTE_TEXT);
    assert_eq!(
        clipboard_answer(Some(fits.clone())).unwrap()["clipboard"],
        fits.as_str()
    );
    let e = clipboard_answer(Some("x".repeat(MAX_REMOTE_TEXT + 1))).unwrap_err();
    assert!(e.to_string().contains("clipboard is too large"), "{e}");
    // Counted as it travels: escaped characters weigh more.
    assert!(clipboard_answer(Some("<".repeat(MAX_REMOTE_TEXT / 4 + 1))).is_err());
}

/// After a picture that found no room at the pump, none is handed on until a keyframe:
/// the ones between build on the one dropped.
#[test]
fn after_a_dropped_picture_the_next_handed_on_is_a_keyframe() {
    let pic = |keyframe, pts_ms| crate::link::worker::ScreenFrame {
        keyframe,
        pts_ms,
        data: Vec::new(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let p = Pictures::new(tx);
    p.hand(pic(true, 1));
    // No room: dropped.
    p.hand(pic(false, 2));
    assert_eq!(rx.try_recv().unwrap().pts_ms, 1);
    // Room again, but it builds on the one dropped.
    p.hand(pic(false, 3));
    assert!(rx.try_recv().is_err());
    p.hand(pic(true, 4));
    assert_eq!(rx.try_recv().unwrap().pts_ms, 4);
    p.hand(pic(false, 5));
    assert_eq!(rx.try_recv().unwrap().pts_ms, 5);
}
