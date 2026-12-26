//! The control and file channel (`channel/1`, spec/extensions/idn-extensions.md §E.12)
//! between devices enrolled with a real authority and Discovery Server.

use crate::common::{Site, device, site};
use idn_common::sync::LockOk;
use idn_common::testing::{wait_for, wait_until};
use idn_open_protocol::channel::{
    Channel, ChannelConfig, FileInfo, FileSink, Handler, PathSink, Peer, Reply, Served,
};
use idn_open_protocol::fetch::is_final_answer;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Waited this long for a message, a file or a change in the directory.
const WAIT: Duration = Duration::from_secs(10);

/// Records what arrives, serves `files`, accepts pushes of names ending in `.ok`.
#[derive(Default)]
struct App {
    seen: Mutex<Vec<String>>,
    files: Mutex<Vec<(String, PathBuf)>>,
    inbox: PathBuf,
}

impl Handler for App {
    fn on_message(&self, from: &Peer, kind: &str, payload: Vec<u8>) {
        self.seen.lock_ok().push(format!(
            "{} {kind} {}",
            from.name,
            String::from_utf8_lossy(&payload)
        ));
    }
    fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
        match kind {
            "test.echo" => Reply::Ok([from.kind.as_bytes(), b":", &payload].concat()),
            "test.fail" => Reply::Error("it broke".into()),
            "test.deny" => Reply::Refused,
            // (Of the protocol's own prefix, the application's to answer.)
            "idn.desk.offline" | "idn.library.test" | "idn.other" => Reply::Ok(b"app".to_vec()),
            "test.slow" => {
                std::thread::sleep(Duration::from_millis(1500));
                Reply::Ok(Vec::new())
            }
            _ => Reply::Unknown,
        }
    }
    fn file(&self, _: &Peer, id: &str, _: Option<&str>) -> Result<Option<PathBuf>, String> {
        let f = self.files.lock_ok();
        Ok(f.iter().find(|(i, _)| i == id).map(|(_, p)| p.clone()))
    }
    fn on_push(&self, _: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        offer
            .name
            .ends_with(".ok")
            .then(|| Box::new(PathSink::new(self.inbox.join(&offer.name))) as Box<dyn FileSink>)
    }
    fn on_received(&self, _: &Peer, offer: &FileInfo, result: io::Result<()>) {
        self.seen
            .lock_ok()
            .push(format!("received {} {}", offer.name, result.is_ok()));
    }
    fn on_served(&self, to: &Peer, id: &str, served: Served) {
        let what = match served {
            Served::Progress { .. } => return,
            Served::Done { size } => format!("done {size}"),
            Served::Failed(e) => format!("failed {e}"),
        };
        self.seen
            .lock_ok()
            .push(format!("served {id} to {} {what}", to.name));
    }
}

/// An app whose pushes land in `{tag}-inbox` in the site's folder.
fn app(site: &Site, tag: &str) -> Arc<App> {
    Arc::new(App {
        inbox: site.dir.join(format!("{tag}-inbox")),
        ..Default::default()
    })
}

/// Waits until `ch` lists the device `fp` in its directory.
fn sees(ch: &Channel, fp: &str) {
    let ok = wait_until(WAIT, || ch.devices().iter().any(|d| d.fingerprint == fp));
    assert!(ok, "{fp} not in the directory: {:?}", ch.devices());
}

/// [`sees`], with its TCP listener announced (it may come a moment after the endpoint):
/// for a channel that is TCP only.
fn sees_tcp(ch: &Channel, fp: &str) {
    let ok = wait_until(WAIT, || {
        ch.devices().iter().any(|d| d.fingerprint == fp && d.tcp)
    });
    assert!(ok, "{fp}'s TCP not in the directory: {:?}", ch.devices());
}

#[test]
fn messages_requests_and_status_between_enrolled_devices() {
    let site = site("chan-m", Some("hall passphrase"));
    let (ea, eb) = (site.member("ma (App)"), site.member("mb (App)"));
    let (aa, ab) = (app(&site, "ma"), app(&site, "mb"));
    let a = Channel::start(ChannelConfig::new(ea.clone()), aa.clone()).unwrap();
    let b = Channel::start(ChannelConfig::new(eb.clone()), ab.clone()).unwrap();
    sees(&a, &eb.fingerprint());
    sees(&b, &ea.fingerprint());
    let d = a
        .devices()
        .into_iter()
        .find(|d| d.fingerprint == eb.fingerprint())
        .unwrap();
    assert_eq!((d.name.as_str(), d.kind.as_str()), ("mb (App)", "app"));

    // A one-way message, with the sender's identity.
    a.send(&eb.fingerprint(), "stage.message", b"Hello")
        .unwrap();
    wait_for("B's app hears A's message", WAIT, || {
        ab.seen
            .lock_ok()
            .iter()
            .any(|s| s == "ma (App) stage.message Hello")
    });

    // Requests and each status.
    let t = Duration::from_secs(5);
    let fp = eb.fingerprint();
    assert_eq!(
        a.request(&fp, "test.echo", b"x", t).unwrap(),
        Reply::Ok(b"app:x".to_vec())
    );
    assert_eq!(
        a.request(&fp, "test.fail", b"", t).unwrap(),
        Reply::Error("it broke".into())
    );
    assert_eq!(a.request(&fp, "test.deny", b"", t).unwrap(), Reply::Refused);
    assert_eq!(
        a.request(&fp, "test.other", b"", t).unwrap(),
        Reply::Unknown
    );
    // The protocol's own prefix: the library's and the offline desk's types reach the
    // application, any other of it is unknown whatever the application would say.
    for kind in ["idn.desk.offline", "idn.library.test"] {
        assert_eq!(
            a.request(&fp, kind, b"", t).unwrap(),
            Reply::Ok(b"app".to_vec()),
            "{kind}"
        );
    }
    assert_eq!(a.request(&fp, "idn.other", b"", t).unwrap(), Reply::Unknown);
    assert!(
        a.request(&fp, "Bad Type", b"", t).is_err(),
        "checked before sending"
    );

    // Status, asked over the channel.
    b.set_status(
        "Example Player",
        "Playing (Welcome10-21-26.mp4)",
        &[("slide", "3")],
    );
    let Reply::Ok(s) = a.request(&fp, "idn.status", b"", t).unwrap() else {
        panic!()
    };
    let s = String::from_utf8(s).unwrap();
    assert!(
        s.contains(r#"app="Example Player""#) && s.contains("Welcome10-21-26.mp4"),
        "{s}"
    );
    assert!(s.contains(r#"name="slide" value="3""#), "{s}");

    // And on the site's monitoring panel (§E.12.6).
    let monitor = idn_open_protocol::discovery::Monitor::start(&site.server).unwrap();
    assert!(
        wait_until(WAIT, || monitor.devices().iter().any(|d| d.name
            == "mb (App)"
            && d.get("x-idn-app") == Some("Example Player")
            && d.get("x-idn-activity")
                == Some("Playing (Welcome10-21-26.mp4)")
            && d.get("x-idn-status-slide") == Some("3"))),
        "{:#?}",
        monitor.devices()
    );
}

/// A sink that fails after `limit` bytes, like a transfer cut off midway.
struct CutAfter {
    inner: PathSink,
    left: usize,
}

impl FileSink for CutAfter {
    fn held(&mut self) -> io::Result<Option<(u64, String)>> {
        self.inner.held()
    }
    fn restart(&mut self) -> io::Result<()> {
        self.inner.restart()
    }
    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        self.inner.begin(info)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let n = data.len().min(self.left);
        self.inner.write(&data[..n])?;
        self.left -= n;
        if self.left == 0 {
            return Err(io::Error::other("cut"));
        }
        Ok(())
    }
    fn finish(&mut self, info: &FileInfo) -> io::Result<()> {
        self.inner.finish(info)
    }
}

#[test]
fn files_resume_after_an_interruption_and_restart_when_changed() {
    let site = site("chan-f", Some("hall passphrase"));
    let (ea, eb) = (site.member("fa (App)"), site.member("fb (App)"));
    let (aa, ab) = (app(&site, "fa"), app(&site, "fb"));
    let a = Channel::start(ChannelConfig::new(ea.clone()), aa).unwrap();
    let _b = Channel::start(ChannelConfig::new(eb.clone()), ab.clone()).unwrap();
    sees(&a, &eb.fingerprint());

    let src_dir = site.dir.join("f-src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src = src_dir.join("service.mp4");
    let data: Vec<u8> = (0..20_000_000u32)
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    std::fs::write(&src, &data).unwrap();
    ab.files.lock_ok().push(("video-1".into(), src.clone()));
    let dest = site.dir.join("f-dest").join("service.mp4");

    // Cut off after 5 MB...
    let mut cut = CutAfter {
        inner: PathSink::new(&dest),
        left: 5_000_000,
    };
    assert!(
        a.fetch(&eb.fingerprint(), "video-1", &mut cut, &mut |_, _| {})
            .is_err()
    );
    let mut sink = PathSink::new(&dest);
    assert_eq!(sink.held().unwrap().map(|(n, _)| n), Some(5_000_000));
    // ...then resumed from there: only the rest travels.
    let mut first = None;
    let info = a
        .fetch(&eb.fingerprint(), "video-1", &mut sink, &mut |have, _| {
            first.get_or_insert(have);
        })
        .unwrap();
    assert!(first.unwrap() > 5_000_000, "resumed, not restarted");
    assert_eq!(info.size, data.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), data);

    // A partial copy of a file that then changes: the transfer starts over (status 4).
    let dest2 = site.dir.join("f-dest2").join("service.mp4");
    let mut cut = CutAfter {
        inner: PathSink::new(&dest2),
        left: 1_000_000,
    };
    assert!(
        a.fetch(&eb.fingerprint(), "video-1", &mut cut, &mut |_, _| {})
            .is_err()
    );
    let changed: Vec<u8> = data.iter().map(|b| b ^ 0x5a).collect();
    std::fs::write(&src, &changed).unwrap();
    a.fetch(
        &eb.fingerprint(),
        "video-1",
        &mut PathSink::new(&dest2),
        &mut |_, _| {},
    )
    .unwrap();
    assert_eq!(std::fs::read(&dest2).unwrap(), changed);

    // No such file.
    let e = a
        .fetch(
            &eb.fingerprint(),
            "nothing",
            &mut PathSink::new(site.dir.join("f-none").join("x")),
            &mut |_, _| {},
        )
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    assert!(is_final_answer(&e), "the holder's last word: {e}");

    // One that can't be served now: worth another try.
    std::fs::remove_file(&src).unwrap();
    let e = a
        .fetch(
            &eb.fingerprint(),
            "video-1",
            &mut PathSink::new(site.dir.join("f-none").join("y")),
            &mut |_, _| {},
        )
        .unwrap_err();
    assert!(!is_final_answer(&e), "{e}");
}

#[test]
fn pushes_are_accepted_or_refused_by_the_receiving_app() {
    let site = site("chan-p", Some("hall passphrase"));
    let (ea, eb) = (site.member("pa (App)"), site.member("pb (App)"));
    let (aa, ab) = (app(&site, "pa"), app(&site, "pb"));
    let a = Channel::start(ChannelConfig::new(ea.clone()), aa.clone()).unwrap();
    let _b = Channel::start(ChannelConfig::new(eb.clone()), ab.clone()).unwrap();
    sees(&a, &eb.fingerprint());
    let dir = site.dir.join("p-src");
    std::fs::create_dir_all(&dir).unwrap();
    let (ok, no) = (dir.join("slides.ok"), dir.join("slides.no"));
    std::fs::write(&ok, b"the slides").unwrap();
    std::fs::write(&no, b"other").unwrap();
    let t = Duration::from_secs(5);
    assert_eq!(
        a.push(&eb.fingerprint(), "s1", &ok, t).unwrap(),
        Reply::Ok(Vec::new())
    );
    assert_eq!(
        a.push(&eb.fingerprint(), "s2", &no, t).unwrap(),
        Reply::Refused
    );
    wait_for("the pushed slides received", WAIT, || {
        ab.seen
            .lock_ok()
            .iter()
            .any(|s| s == "received slides.ok true")
    });
    assert_eq!(
        std::fs::read(ab.inbox.join("slides.ok")).unwrap(),
        b"the slides"
    );
    // The offering side hears the whole file was taken (read to its end, acknowledged;
    // a sender's "sent", 2026-11-26).
    assert!(
        wait_until(WAIT, || aa
            .seen
            .lock_ok()
            .iter()
            .any(|s| s.starts_with("served s1 to ") && s.ends_with(" done 10"))),
        "{:?}",
        aa.seen.lock_ok()
    );
    assert!(!aa.seen.lock_ok().iter().any(|s| s.contains("failed")));
}

#[test]
fn no_channel_without_site_trust_and_revocation_cuts_off() {
    let site = site("chan-r", Some("hall passphrase"));
    // Not enrolled (no passphrase, no approval): no channel.
    let outsider = device(&site.server, &site.dir.join("rx"), "rx (App)", None);
    let e = Channel::start(ChannelConfig::new(outsider), app(&site, "rx"))
        .err()
        .unwrap();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);

    let (ea, eb) = (site.member("ra (App)"), site.member("rb (App)"));
    let a = Channel::start(ChannelConfig::new(ea.clone()), app(&site, "ra")).unwrap();
    let b = Channel::start(ChannelConfig::new(eb.clone()), app(&site, "rb")).unwrap();
    sees(&a, &eb.fingerprint());
    let t = Duration::from_secs(3);
    assert_eq!(
        a.request(&eb.fingerprint(), "test.echo", b"", t).unwrap(),
        Reply::Ok(b"app:".to_vec())
    );
    // Revoke B: it leaves the directory, and A can't reach it any more.
    site.authority.revoke(&eb.fingerprint()).unwrap();
    wait_for("B gone from A's directory", WAIT, || {
        !a.devices()
            .iter()
            .any(|d| d.fingerprint == eb.fingerprint())
    });
    assert!(a.request(&eb.fingerprint(), "test.echo", b"", t).is_err());

    // Let in again: B's channel, never started anew, uses its new certificate, both ways
    // (it kept the revoked one, refused by everyone). By approval: the revocation ended the
    // joins by passphrase.
    site.authority.clear_denied(&eb.fingerprint()).unwrap();
    site.authority.open_pairing(Duration::from_secs(60));
    eb.retry_now();
    let ok = wait_until(Duration::from_secs(30), || {
        for r in site.authority.pending() {
            let _ = site.authority.approve(r.id, None);
        }
        a.request(&eb.fingerprint(), "test.echo", b"", t).is_ok()
    });
    assert!(ok, "A reaches B again: {:?}", eb.state());
    a.close_connections(&eb.fingerprint());
    sees(&b, &ea.fingerprint());
    let ok = wait_until(WAIT, || {
        b.request(&ea.fingerprint(), "test.echo", b"", t).is_ok()
    });
    assert!(ok, "and B reaches A");
}

#[test]
fn a_speed_cap_set_while_running_applies() {
    use idn_open_protocol::channel::TroubleResponse;
    let site = site("chan-c", Some("hall passphrase"));
    let (ea, eb) = (site.member("ca (App)"), site.member("cb (App)"));
    let (aa, ab) = (app(&site, "ca"), app(&site, "cb"));
    let a = Channel::start(ChannelConfig::new(ea.clone()), aa).unwrap();
    let b = Channel::start(ChannelConfig::new(eb.clone()), ab.clone()).unwrap();
    sees(&a, &eb.fingerprint());
    assert_eq!(
        b.trouble_response(),
        TroubleResponse::PerDevice,
        "the default"
    );
    b.set_trouble_response(TroubleResponse::Off);
    assert_eq!(b.trouble_response(), TroubleResponse::Off);

    let dir = site.dir.join("c-src");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("clip.mp4");
    std::fs::write(&src, vec![7u8; 6_000_000]).unwrap();
    ab.files.lock_ok().push(("clip".into(), src));
    let fetch = |n: u32| {
        let t = Instant::now();
        let dest = site.dir.join(format!("c-dest{n}")).join("clip.mp4");
        a.fetch(
            &eb.fingerprint(),
            "clip",
            &mut PathSink::new(dest),
            &mut |_, _| {},
        )
        .unwrap();
        t.elapsed().as_secs_f64()
    };
    // The holder caps what it sends: 6 MB at 3 MB/s takes about 2 s...
    b.set_max_rate(Some(3_000_000));
    assert_eq!(b.max_rate(), Some(3_000_000));
    let capped = fetch(1);
    assert!((1.6..3.0).contains(&capped), "{capped} s with a 3 MB/s cap");
    // ...and much less without the cap.
    b.set_max_rate(None);
    let free = fetch(2);
    assert!(
        free < capped / 2.0,
        "{free} s without the cap, {capped} s with it"
    );
}

/// Answers only `test.main`: a machine's announced endpoint (its IDN Node's).
struct MainOnly;
impl Handler for MainOnly {
    fn on_request(&self, _: &Peer, kind: &str, _: Vec<u8>) -> Reply {
        match kind {
            "test.main" => Reply::Ok(b"main".to_vec()),
            _ => Reply::Unknown,
        }
    }
}

/// A device with two endpoints (its announced one and a program's that only reaches
/// out, §E.12.3): the other device keeps a connection to each,
/// so one connecting never cuts the other's transfer; a request to the device reaches
/// whichever endpoint knows its type; a push's file is fetched back from the endpoint
/// that offered it.
#[test]
fn a_device_with_two_endpoints() {
    let site = site("chan-two", Some("hall passphrase"));
    let (ea, eb) = (site.member("twa (App)"), site.member("twb (App)"));
    let aa = app(&site, "twa");
    let a = Channel::start(ChannelConfig::new(ea.clone()), aa.clone()).unwrap();
    let main = Channel::start(ChannelConfig::new(eb.clone()), Arc::new(MainOnly)).unwrap();
    let pb = app(&site, "twb");
    let prog = Channel::start(
        ChannelConfig {
            client_only: true,
            ..ChannelConfig::new(eb.clone())
        },
        pb.clone(),
    )
    .unwrap();
    let (fa, fb) = (ea.fingerprint(), eb.fingerprint());
    sees(&a, &fb);
    sees(&prog, &fa);
    sees(&main, &fa);
    let t = Duration::from_secs(5);

    // A slow transfer A → the program (8 MB at 4 MB/s), while B's announced endpoint
    // connects to A: the program's connection stays (it was replaced, and the transfer
    // cut, before).
    let big = site.dir.join("two-big");
    std::fs::create_dir_all(&big).unwrap();
    let file = big.join("song.wav");
    std::fs::write(&file, vec![7u8; 8 << 20]).unwrap();
    aa.files.lock_ok().push(("song".into(), file.clone()));
    a.set_max_rate(Some(4_000_000));
    let (prog2, fa2, to) = (prog.clone(), fa.clone(), site.dir.join("two-got"));
    let got = to.join("song.wav");
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = started.clone();
    let fetch = std::thread::spawn(move || {
        let mut sink = PathSink::new(&got);
        prog2.fetch(&fa2, "song", &mut sink, &mut |done, _| {
            if done > 0 {
                s2.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        })
    });
    wait_for("the slow transfer's start", WAIT, || {
        started.load(std::sync::atomic::Ordering::Relaxed)
    });
    assert_eq!(
        main.request(&fa, "test.echo", b"m", t).unwrap(),
        Reply::Ok(b"app:m".to_vec())
    );
    let info = fetch
        .join()
        .unwrap()
        .expect("not cut by the other endpoint");
    assert_eq!(info.size, 8 << 20);
    a.set_max_rate(None);

    // A's requests to B: the announced endpoint answers its own type, the program
    // its; neither knows it: unknown.
    assert_eq!(
        a.request(&fb, "test.main", b"", t).unwrap(),
        Reply::Ok(b"main".to_vec())
    );
    assert_eq!(
        a.request(&fb, "test.echo", b"p", t).unwrap(),
        Reply::Ok(b"app:p".to_vec())
    );
    assert_eq!(a.request(&fb, "test.none", b"", t).unwrap(), Reply::Unknown);
    // A message reaches the program too.
    a.send(&fb, "stage.message", b"hi").unwrap();
    wait_for("the program hears A's message", WAIT, || {
        pb.seen
            .lock_ok()
            .iter()
            .any(|s| s == "twa (App) stage.message hi")
    });

    // The program pushes a file only it offers: A fetches it back from the program.
    let note = big.join("note.ok");
    std::fs::write(&note, b"from the program").unwrap();
    assert_eq!(
        prog.push(&fa, "note", &note, t).unwrap(),
        Reply::Ok(Vec::new())
    );
    wait_for("the program's note received", WAIT, || {
        aa.seen
            .lock_ok()
            .iter()
            .any(|s| s == "received note.ok true")
    });
    assert_eq!(
        std::fs::read(aa.inbox.join("note.ok")).unwrap(),
        b"from the program"
    );
}

/// Where UDP is blocked (§E.12.8): a device that can only reach out over TCP talks to the
/// other over TCP (TLS 1.3 and yamux) with the same messages, answers and files, and the
/// other answers over the same connection.
#[test]
fn over_tcp_where_udp_is_blocked() {
    let site = site("chan-tcp", Some("hall passphrase"));
    let (ea, eb) = (site.member("ta (App)"), site.member("tb (App)"));
    let (aa, ab) = (app(&site, "ta"), app(&site, "tb"));
    let a = Channel::start(
        ChannelConfig {
            tcp_only: true,
            ..ChannelConfig::new(ea.clone())
        },
        aa.clone(),
    )
    .unwrap();
    let b = Channel::start(ChannelConfig::new(eb.clone()), ab.clone()).unwrap();
    assert_eq!(b.tcp_port(), Some(b.port()), "TCP on the UDP port's number");
    let (fa, fb) = (ea.fingerprint(), eb.fingerprint());
    sees_tcp(&a, &fb);
    sees(&b, &fa);
    // The directory says B listens on TCP too (`tcp="1"`).
    let d = a
        .devices()
        .into_iter()
        .find(|d| d.fingerprint == fb)
        .unwrap();
    assert!(d.tcp, "{d:?}");

    // A message.
    a.send(&fb, "stage.message", b"over tcp").unwrap();
    wait_for("B's app hears A's message over TCP", WAIT, || {
        ab.seen
            .lock_ok()
            .iter()
            .any(|s| s == "ta (App) stage.message over tcp")
    });
    assert_eq!(a.transports(&fb), ["tcp"]);

    // Requests and each status.
    let t = Duration::from_secs(5);
    assert_eq!(
        a.request(&fb, "test.echo", b"x", t).unwrap(),
        Reply::Ok(b"app:x".to_vec())
    );
    assert_eq!(
        a.request(&fb, "test.fail", b"", t).unwrap(),
        Reply::Error("it broke".into())
    );
    assert_eq!(a.request(&fb, "test.deny", b"", t).unwrap(), Reply::Refused);
    assert_eq!(
        a.request(&fb, "test.other", b"", t).unwrap(),
        Reply::Unknown
    );
    // B answers back over the same connection: it tells A's endpoint by its port, as
    // over QUIC (the duplicate rule across both transports).
    assert_eq!(
        b.request(&fa, "test.echo", b"back", t).unwrap(),
        Reply::Ok(b"app:back".to_vec())
    );
    assert_eq!(b.transports(&fa), ["tcp"]);

    // A file cut off midway, then resumed from there.
    let src_dir = site.dir.join("tcp-src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src = src_dir.join("service.mp4");
    let data: Vec<u8> = (0..4_000_000u32)
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    std::fs::write(&src, &data).unwrap();
    ab.files.lock_ok().push(("video-1".into(), src.clone()));
    let dest = site.dir.join("tcp-dest").join("service.mp4");
    let mut cut = CutAfter {
        inner: PathSink::new(&dest),
        left: 1_000_000,
    };
    assert!(a.fetch(&fb, "video-1", &mut cut, &mut |_, _| {}).is_err());
    let mut sink = PathSink::new(&dest);
    assert_eq!(sink.held().unwrap().map(|(n, _)| n), Some(1_000_000));
    let mut first = None;
    let info = a
        .fetch(&fb, "video-1", &mut sink, &mut |have, _| {
            first.get_or_insert(have);
        })
        .unwrap();
    assert!(first.unwrap() > 1_000_000, "resumed, not restarted");
    assert_eq!(info.size, data.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    // The holder hears the whole file was taken (yamux has no acknowledgement of a
    // stream's end: the fetcher's byte and end say it).
    let whole = format!("served video-1 to ta (App) done {}", data.len());
    assert!(
        wait_until(WAIT, || ab.seen.lock_ok().contains(&whole)),
        "{:?}",
        ab.seen.lock_ok()
    );

    // A push: B fetches the file back over the connection the offer came on.
    let dir = site.dir.join("tcp-push");
    std::fs::create_dir_all(&dir).unwrap();
    let ok = dir.join("slides.ok");
    std::fs::write(&ok, b"over tcp").unwrap();
    assert_eq!(a.push(&fb, "s1", &ok, t).unwrap(), Reply::Ok(Vec::new()));
    wait_for("the pushed slides received over TCP", WAIT, || {
        ab.seen
            .lock_ok()
            .iter()
            .any(|s| s == "received slides.ok true")
    });
    assert_eq!(
        std::fs::read(ab.inbox.join("slides.ok")).unwrap(),
        b"over tcp"
    );
    assert!(
        wait_until(WAIT, || aa
            .seen
            .lock_ok()
            .iter()
            .any(|s| s == "served s1 to tb (App) done 8")),
        "{:?}",
        aa.seen.lock_ok()
    );
    assert_eq!(a.transports(&fb), ["tcp"], "still the one connection");
}

/// A request with no answer in time on a live connection (a slow application): the
/// connection stays (only a dead one is closed), over QUIC and over TCP.
#[test]
fn a_slow_answer_keeps_a_live_connection() {
    let site = site("chan-slow", Some("hall passphrase"));
    let (ea, eb) = (site.member("sa (App)"), site.member("sb (App)"));
    let b = Channel::start(ChannelConfig::new(eb.clone()), app(&site, "sb")).unwrap();
    let fb = eb.fingerprint();
    for tcp_only in [false, true] {
        let a = Channel::start(
            ChannelConfig {
                tcp_only,
                ..ChannelConfig::new(ea.clone())
            },
            app(&site, "sa"),
        )
        .unwrap();
        sees(&a, &fb);
        let t = Duration::from_secs(5);
        let first = a.request(&fb, "test.echo", b"", t);
        assert!(
            matches!(first, Ok(Reply::Ok(_))),
            "tcp_only {tcp_only}: {first:?} over {:?}",
            a.transports(&fb)
        );
        let before = a.transports(&fb);
        let e = a
            .request(&fb, "test.slow", b"", Duration::from_millis(300))
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(
            a.transports(&fb),
            before,
            "tcp_only {tcp_only}: still connected"
        );
        let after = a.request(&fb, "test.echo", b"", t);
        assert!(
            matches!(after, Ok(Reply::Ok(_))),
            "tcp_only {tcp_only}: {after:?}"
        );
        drop(a);
    }
    drop(b);
}

/// A sink whose end takes `takes`, then keeps the file or (its check failed, its disk is
/// full) doesn't.
struct Ending {
    inner: PathSink,
    takes: Duration,
    keeps: bool,
}

impl FileSink for Ending {
    fn held(&mut self) -> io::Result<Option<(u64, String)>> {
        self.inner.held()
    }
    fn restart(&mut self) -> io::Result<()> {
        self.inner.restart()
    }
    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        self.inner.begin(info)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.inner.write(data)
    }
    fn finish(&mut self, info: &FileInfo) -> io::Result<()> {
        std::thread::sleep(self.takes);
        if !self.keeps {
            self.inner.restart()?;
            return Err(io::Error::other("not kept"));
        }
        self.inner.finish(info)
    }
}

/// The holder hears that a file was taken only once the fetcher has checked and kept it,
/// over QUIC and over TCP: not when every byte came and the file was then dropped, and still
/// when the check takes longer than a stall.
#[test]
fn a_file_is_taken_only_once_it_is_kept() {
    let site = site("chan-kept", Some("hall passphrase"));
    let (ea, eb) = (site.member("ka (App)"), site.member("kb (App)"));
    let ab = app(&site, "kb");
    let stall = Duration::from_secs(2);
    let _b = Channel::start(
        ChannelConfig {
            stall,
            ..ChannelConfig::new(eb.clone())
        },
        ab.clone(),
    )
    .unwrap();
    let fb = eb.fingerprint();
    let src = site.dir.join("kept-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("clip.mp4"), vec![7u8; 200_000]).unwrap();
    ab.files
        .lock_ok()
        .push(("clip".into(), src.join("clip.mp4")));
    let told = || -> Vec<String> {
        let seen = ab.seen.lock_ok();
        seen.iter()
            .filter_map(|s| s.strip_prefix("served clip to ka (App) "))
            .map(str::to_owned)
            .collect()
    };
    for tcp_only in [false, true] {
        ab.seen.lock_ok().clear();
        let a = Channel::start(
            ChannelConfig {
                tcp_only,
                ..ChannelConfig::new(ea.clone())
            },
            app(&site, "ka"),
        )
        .unwrap();
        sees_tcp(&a, &fb);
        let dest = site.dir.join(format!("kept-dest-{tcp_only}")).join("clip");
        let mut sink = Ending {
            inner: PathSink::new(&dest),
            takes: Duration::ZERO,
            keeps: false,
        };
        let e = a.fetch(&fb, "clip", &mut sink, &mut |_, _| {}).unwrap_err();
        assert_eq!(e.to_string(), "not kept");
        let over = if tcp_only { "tcp" } else { "quic" };
        assert_eq!(a.transports(&fb), [over]);
        wait_for("the holder hears of the file not kept", WAIT, || {
            !told().is_empty()
        });
        assert_eq!(told(), ["failed ka (App) stopped the transfer"], "{over}");

        let mut sink = Ending {
            takes: stall + Duration::from_secs(1),
            keeps: true,
            ..sink
        };
        a.fetch(&fb, "clip", &mut sink, &mut |_, _| {}).unwrap();
        // (The word isn't lost when the program closes its channel right after.)
        if !tcp_only {
            drop(a);
        }
        wait_for("the holder hears of the file kept", WAIT, || {
            told().len() == 2
        });
        assert_eq!(told()[1], "done 200000", "{over}");
        assert_eq!(std::fs::read(&dest).unwrap(), vec![7u8; 200_000]);
    }
}

/// An empty file, fetched and pushed, over QUIC and over TCP: there, empty, and taken.
#[test]
fn an_empty_file_arrives_empty() {
    let site = site("chan-empty", Some("hall passphrase"));
    let (ea, eb) = (site.member("ea (App)"), site.member("eb (App)"));
    let ab = app(&site, "eb");
    let _b = Channel::start(ChannelConfig::new(eb.clone()), ab.clone()).unwrap();
    let fb = eb.fingerprint();
    let src = site.dir.join("empty-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("none.txt"), b"").unwrap();
    ab.files
        .lock_ok()
        .push(("none".into(), src.join("none.txt")));
    for tcp_only in [false, true] {
        let aa = app(&site, "ea");
        let a = Channel::start(
            ChannelConfig {
                tcp_only,
                ..ChannelConfig::new(ea.clone())
            },
            aa.clone(),
        )
        .unwrap();
        sees_tcp(&a, &fb);
        let dest = site.dir.join(format!("empty-dest-{tcp_only}")).join("none");
        let info = a
            .fetch(&fb, "none", &mut PathSink::new(&dest), &mut |_, _| {})
            .unwrap();
        assert_eq!(info.size, 0);
        assert_eq!(std::fs::read(&dest).unwrap(), b"", "tcp_only {tcp_only}");

        let name = format!("empty-{tcp_only}.ok");
        let pushed = src.join(&name);
        std::fs::write(&pushed, b"").unwrap();
        assert_eq!(
            a.push(&fb, &name, &pushed, Duration::from_secs(5)).unwrap(),
            Reply::Ok(Vec::new())
        );
        wait_for("the empty file received", WAIT, || {
            ab.seen.lock_ok().contains(&format!("received {name} true"))
        });
        assert_eq!(std::fs::read(ab.inbox.join(&name)).unwrap(), b"");
        wait_for("the empty file told as taken", WAIT, || {
            aa.seen
                .lock_ok()
                .contains(&format!("served {name} to eb (App) done 0"))
        });
        drop(a);
    }
}

/// Back to QUIC once it answers (§E.12.8): a TCP connection in use is checked over QUIC
/// every `tcp_retry`; QUIC takes over, and a fetch running over TCP meanwhile finishes.
#[test]
fn back_to_quic_once_it_answers() {
    let site = site("chan-back", Some("hall passphrase"));
    let (ea, eb) = (site.member("qa (App)"), site.member("qb (App)"));
    let (aa, ab) = (app(&site, "qa"), app(&site, "qb"));
    let a = Channel::start(
        ChannelConfig {
            tcp_only: true,
            tcp_retry: Duration::from_secs(1),
            ..ChannelConfig::new(ea.clone())
        },
        aa,
    )
    .unwrap();
    // (Files sent at 4 MB/s: the fetch below runs for 2 s.)
    let b = Channel::start(
        ChannelConfig {
            max_rate: Some(4_000_000),
            ..ChannelConfig::new(eb.clone())
        },
        ab.clone(),
    )
    .unwrap();
    let (fa, fb) = (ea.fingerprint(), eb.fingerprint());
    sees(&a, &fb);
    sees(&b, &fa);
    sees_tcp(&a, &fb);
    let t = Duration::from_secs(5);
    assert_eq!(
        a.request(&fb, "test.echo", b"x", t).unwrap(),
        Reply::Ok(b"app:x".to_vec())
    );
    assert_eq!(a.transports(&fb), ["tcp"]);

    // UDP gets through again while a fetch runs over TCP.
    let src_dir = site.dir.join("back-src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src = src_dir.join("big.bin");
    let data: Vec<u8> = (0..8_000_000u32)
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    std::fs::write(&src, &data).unwrap();
    ab.files.lock_ok().push(("big-1".into(), src));
    let dest = site.dir.join("back-dest").join("big.bin");
    let mut sink = PathSink::new(&dest);
    let a = std::sync::Arc::new(a);
    let mut switched = false;
    let info = a
        .fetch(&fb, "big-1", &mut sink, &mut |_, _| {
            if !switched {
                switched = true;
                a.set_tcp_only(false);
                // (After `tcp_retry`, a call tries QUIC beside the TCP connection.)
                let (a, fb) = (a.clone(), fb.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1200));
                    let _ = a.request(&fb, "test.echo", b"y", Duration::from_secs(5));
                });
            }
        })
        .unwrap();
    assert_eq!(info.size, data.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), data, "not cut by the move");
    wait_for("A over QUIC only", WAIT, || {
        let _ = a.request(&fb, "test.echo", b"z", t);
        a.transports(&fb) == ["quic"]
    });
    wait_for("B over QUIC only", WAIT, || b.transports(&fa) == ["quic"]);
    assert_eq!(
        a.request(&fb, "test.echo", b"q", t).unwrap(),
        Reply::Ok(b"app:q".to_vec())
    );
}

/// Over TCP both ways at once: A serves a file B fetches while A makes calls of
/// its own to B; the two connections opened at once are one again (E.12.3), and what ran
/// on the one closed ends at once and goes on over the other: the fetch finishes.
#[test]
fn over_tcp_both_ways_at_once() {
    let site = site("chan-tcp2", Some("hall passphrase"));
    let (ea, eb) = (site.member("wa (App)"), site.member("wb (App)"));
    let (aa, ab) = (app(&site, "wa"), app(&site, "wb"));
    let tcp = |e| ChannelConfig {
        tcp_only: true,
        ..ChannelConfig::new(e)
    };
    // (A serves at 10 MB/s, as in the lab.)
    let a = Arc::new(
        Channel::start(
            ChannelConfig {
                max_rate: Some(10_000_000),
                ..tcp(ea.clone())
            },
            aa.clone(),
        )
        .unwrap(),
    );
    let b = Arc::new(Channel::start(tcp(eb.clone()), ab).unwrap());
    let (fa, fb) = (ea.fingerprint(), eb.fingerprint());
    sees_tcp(&a, &fb);
    sees_tcp(&b, &fa);
    let src = site.dir.join("tcp2-src");
    std::fs::create_dir_all(&src).unwrap();
    let data: Vec<u8> = (0..6_000_000u32)
        .map(|i| i.wrapping_mul(2_654_435_761) as u8)
        .collect();
    std::fs::write(src.join("big.bin"), &data).unwrap();
    aa.files.lock_ok().push(("big".into(), src.join("big.bin")));
    for round in 0..5 {
        let dest = site.dir.join(format!("tcp2-dest-{round}")).join("big.bin");
        let t = Duration::from_secs(5);
        let (a2, fb2) = (a.clone(), fb.clone());
        let calls = std::thread::spawn(move || {
            // Each answered: one caught by the duplicate close before it went out is sent
            // again over the other connection.
            for i in 0..6 {
                let kind = if i % 2 == 0 { "test.echo" } else { "test.slow" };
                if let Err(e) = a2.request(&fb2, kind, b"a", t) {
                    return Err(format!("{kind}: {e}"));
                }
            }
            Ok(())
        });
        let (b2, fa2) = (b.clone(), fa.clone());
        let fetch = std::thread::spawn(move || {
            let _ = b2.request(&fa2, "test.echo", b"w0", t);
            let mut sink = PathSink::new(&dest);
            b2.fetch(&fa2, "big", &mut sink, &mut |_, _| {})
                .map(|i| (i.size, std::fs::read(&dest).unwrap()))
        });
        let end = std::time::Instant::now() + Duration::from_secs(60);
        while !fetch.is_finished() {
            assert!(
                std::time::Instant::now() < end,
                "round {round}: the fetch hangs"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Err(e) = calls.join().unwrap() {
            panic!("round {round}: a call failed: {e}");
        }
        let (size, got) = fetch
            .join()
            .unwrap()
            .unwrap_or_else(|e| panic!("round {round}: not fetched: {e}"));
        assert_eq!(size, data.len() as u64);
        assert!(got == data, "round {round}: whole");
        // The next round starts from no connection, both opening at once again.
        a.close_connections(&fb);
        b.close_connections(&fa);
    }
}

/// `tcp = false` (§E.12.8): no TCP listener, not announced, and no TCP fallback.
#[test]
fn tcp_off_means_no_listener_and_no_fallback() {
    let site = site("chan-notcp", Some("hall passphrase"));
    let (ea, eb) = (site.member("na (App)"), site.member("nb (App)"));
    let a = Channel::start(
        ChannelConfig {
            tcp_only: true,
            ..ChannelConfig::new(ea.clone())
        },
        app(&site, "na"),
    )
    .unwrap();
    let b = Channel::start(
        ChannelConfig {
            tcp: false,
            ..ChannelConfig::new(eb.clone())
        },
        app(&site, "nb"),
    )
    .unwrap();
    // No listener of B's own. (Not looked for by connecting to B's UDP port number over
    // TCP: another program on this machine may listen on that number by chance.)
    assert_eq!(b.tcp_port(), None);
    let (fa, fb) = (ea.fingerprint(), eb.fingerprint());
    sees(&a, &fb);
    sees(&b, &fa);
    let d = a
        .devices()
        .into_iter()
        .find(|d| d.fingerprint == fb)
        .unwrap();
    assert!(!d.tcp, "not announced: {d:?}");
    let d = b
        .devices()
        .into_iter()
        .find(|d| d.fingerprint == fa)
        .unwrap();
    assert!(d.tcp, "A's is: {d:?}");
    let t = Duration::from_secs(5);
    // A reaches out over TCP only: B can't be reached.
    assert!(a.request(&fb, "test.echo", b"", t).is_err());
    assert!(a.transports(&fb).is_empty());
    // B (TCP off) reaches A over QUIC, never over TCP.
    assert_eq!(
        b.request(&fa, "test.echo", b"", t).unwrap(),
        Reply::Ok(b"app:".to_vec())
    );
    assert_eq!(b.transports(&fa), ["quic"]);
}
