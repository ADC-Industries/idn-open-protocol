//! A Site Manager and this machine's Node hosted together in one process, as a product
//! that embeds both does: the example `hosted_site`, its own code run here.

// (Its `main` and what only that uses aren't used here.)
#[allow(dead_code)]
#[path = "../../examples/hosted_site.rs"]
mod example;

use example::{BOTH_STOPPED, BOTH_UP, Options, Say, run};
use idn_common::sync::LockOk as _;
use idn_common::testing::TempDir;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The lines said so far.
type Lines = Arc<Mutex<Vec<String>>>;

/// A place for lines, with `then` called at each one (the lines so far, it among them).
fn lines(then: impl Fn(&[String]) + Send + Sync + 'static) -> (Lines, Say) {
    let lines = Lines::default();
    let kept = lines.clone();
    let say: Say = Arc::new(move |l: &str| {
        let mut all = kept.lock_ok();
        all.push(l.to_owned());
        then(&all);
    });
    (lines, say)
}

/// How many of `lines` start with `what`.
fn count(lines: &[String], what: &str) -> usize {
    lines.iter().filter(|l| l.starts_with(what)).count()
}

/// [`run`] with nothing typed.
fn runs(o: &Options, stop: &Receiver<()>, say: &Say) -> std::io::Result<()> {
    run(o, stop, &channel().1, say)
}

/// On ports the system picks, a status line often, nothing on the network.
fn options(dir: &TempDir) -> Options {
    Options {
        discovery_port: 0,
        api_port: 0,
        up_for: Duration::from_millis(500),
        status_every: Duration::from_millis(200),
        ..Options::new(dir.join("state"))
    }
}

/// Both start in one process, the Node in the site with no code or approval; both stop,
/// start again in the same process as the same site and the same machine, and stop when
/// asked.
#[test]
fn both_come_up_stop_and_start_again_in_one_process() {
    let dir = TempDir::new("hosted-site");
    let (tx, stop) = channel();
    // Asked to stop once both are up the second time.
    let (lines, say) = lines(move |all| {
        if all.last().is_some_and(|l| l.starts_with(BOTH_UP)) && count(all, BOTH_UP) == 2 {
            let _ = tx.send(());
        }
    });
    let o = Options {
        restarts: 1,
        ..options(&dir)
    };
    let r = runs(&o, &stop, &say);
    let lines = lines.lock_ok().clone();
    let all = lines.join("\n");
    r.unwrap_or_else(|e| panic!("{e}\n{all}"));
    assert_eq!(count(&lines, BOTH_UP), 2, "{all}");
    assert_eq!(count(&lines, BOTH_STOPPED), 2, "{all}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("status: site enrolled, connected, Node online, 1 machine(s)")),
        "{all}"
    );
    // The same site both times, and the machine let in once.
    let ca: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("CA fingerprint"))
        .collect();
    assert!(ca.len() == 2 && ca[0] == ca[1], "{all}");
    assert_eq!(
        count(&lines, "site manager: this machine's certificate"),
        1,
        "{all}"
    );
    // Nothing of either is left: the Site Manager's database opens, the endpoint is gone.
    idn_store::Store::open_redb(&o.state.join("site-manager").join("site.redb"))
        .expect("its database let go of");
    #[cfg(unix)]
    assert!(!Path::new(&o.endpoint).exists());
}

/// A site's backup staged in a new Site Manager takes its place at the restart, also when
/// a service of the host joined the new site after the staging: this machine's own
/// members don't stop a restore.
#[test]
fn a_staged_site_takes_its_place_though_an_own_service_joined_since() {
    let dir = TempDir::new("hosted-site-restore");
    let ca_lines = |lines: &[String]| -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.contains("CA fingerprint"))
            .cloned()
            .collect()
    };
    // The lost site: its backup.
    let file = dir.join("site.idnsite");
    let lost = {
        let (_tx, stop) = channel();
        let (lines, say) = lines(|_| {});
        let o = Options {
            then_exit: true,
            backup_to: Some(file.clone()),
            backup_passphrase: "a passphrase for the test".into(),
            ..Options::new(dir.join("lost"))
        };
        let o = Options {
            discovery_port: 0,
            api_port: 0,
            up_for: Duration::from_millis(500),
            status_every: Duration::from_millis(200),
            ..o
        };
        let r = runs(&o, &stop, &say);
        let lines = lines.lock_ok().clone();
        r.unwrap_or_else(|e| panic!("{e}\n{}", lines.join("\n")));
        ca_lines(&lines)
    };
    assert_eq!(lost.len(), 1);
    // A new one: the backup staged, a service of its host joined after, a restart.
    let (_tx, stop) = channel();
    let (lines, say) = lines(|_| {});
    let o = Options {
        discovery_port: 0,
        api_port: 0,
        up_for: Duration::from_millis(500),
        status_every: Duration::from_millis(200),
        restarts: 1,
        then_exit: true,
        restore_from: Some(file),
        join_service: Some("desk".into()),
        backup_passphrase: "a passphrase for the test".into(),
        ..Options::new(dir.join("new"))
    };
    let r = runs(&o, &stop, &say);
    let lines = lines.lock_ok().clone();
    let all = lines.join("\n");
    r.unwrap_or_else(|e| panic!("{e}\n{all}"));
    assert_eq!(count(&lines, "service desk joined the site"), 1, "{all}");
    assert_eq!(count(&lines, BOTH_UP), 2, "{all}");
    let ca = ca_lines(&lines);
    assert_eq!(ca.len(), 2, "{all}");
    assert_ne!(ca[0], lost[0], "a new site at first\n{all}");
    assert_eq!(ca[1], lost[0], "the lost site after the restart\n{all}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("restored the backup the panel staged")),
        "{all}"
    );
    let sm = o.state.join("site-manager");
    assert!(idn_open_protocol::backup::staged_unused(&sm).is_none());
    assert!(
        !std::fs::read_dir(&sm).unwrap().flatten().any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with("restore-pending")),
        "nothing of the staging left"
    );
}

/// A Site Manager without the API it was to have is a failed start: said, and stopped,
/// the Node never started.
#[test]
fn a_port_in_use_fails_the_start_and_leaves_nothing_running() {
    let dir = TempDir::new("hosted-site-port");
    let busy = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let (_tx, stop) = channel();
    let (lines, say) = lines(|_| {});
    let o = Options {
        api_port: busy.local_addr().unwrap().port(),
        ..options(&dir)
    };
    let e = runs(&o, &stop, &say).expect_err("the API's port is taken");
    assert!(e.to_string().contains("the Site Manager's API"), "{e}");
    assert_eq!(count(&lines.lock_ok(), BOTH_UP), 0);
    idn_store::Store::open_redb(&o.state.join("site-manager").join("site.redb"))
        .expect("the Site Manager stopped");
}

/// What is typed is done as a host does it, a line for each: tokens for a name on no user list,
/// and those withdrawn. No more to read ends nothing.
#[test]
fn tokens_are_issued_and_withdrawn_as_typed() {
    let dir = TempDir::new("hosted-site-typed");
    let (tx, stop) = channel();
    let (typed, commands) = channel();
    for line in [
        "token phone:7",
        "",
        "token phone:7",
        "token key:7",
        "withdraw phone:7",
        "withdraw phone:7",
        "tokens",
    ] {
        typed.send(line.to_owned()).unwrap();
    }
    drop(typed);
    let (lines, say) = lines(move |all| {
        if all.last().is_some_and(|l| l.starts_with(BOTH_UP)) {
            let _ = tx.send(());
        }
    });
    let o = Options {
        voice_elsewhere: true,
        ..options(&dir)
    };
    let r = run(&o, &stop, &commands, &say);
    let lines = lines.lock_ok().clone();
    let all = lines.join("\n");
    r.unwrap_or_else(|e| panic!("{e}\n{all}"));
    let answers: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|l| {
            ["token ", "withdraw ", "commands: "]
                .iter()
                .any(|w| l.starts_with(w))
        })
        .collect();
    assert_eq!(answers.len(), 6, "{all}");
    assert!(
        answers[..2]
            .iter()
            .all(|l| l.starts_with("token phone:7 idn1."))
    );
    assert_ne!(answers[0], answers[1]);
    assert!(answers[2].starts_with("token key:7: refused: "), "{all}");
    assert!(
        answers[3].starts_with("withdraw phone:7: 2 token(s)"),
        "{all}"
    );
    assert!(
        answers[4].starts_with("withdraw phone:7: 0 token(s)"),
        "{all}"
    );
    assert_eq!(count(&lines, BOTH_STOPPED), 1, "{all}");
}

/// A signed release of `product` for this system: what the Site Manager offers with it, and
/// its package.
fn release(dir: &Path, key: &Path, product: &str, version: &str) -> (serde_json::Value, PathBuf) {
    use idn_common::text::base64;
    use idn_open_protocol::release;
    let package = dir.join(format!("package-{version}"));
    std::fs::write(&package, b"the application").unwrap();
    let out = dir.join(format!("{version}.idnrelease"));
    let of = [(release::platform(), package.clone())];
    release::make(key, None, product, version, "", &of, &out).unwrap();
    let public = release::key_file_info(key).unwrap().1;
    let r = release::Release::open(&out, &[public]).unwrap();
    let proof = serde_json::json!({
        "manifest": base64(&r.manifest_bytes), "signature": base64(&r.signature)});
    (proof, package)
}

/// A Node stopped takes with it what this process had from it (its machine rate, its video
/// settings, its direct links, the host as its carrier); one started again in the process
/// has its own, and the installer the host gave for it.
#[test]
fn a_node_started_again_has_its_own_state_in_the_process() {
    use idn_node::{host, link::direct, update};
    use idn_open_protocol::node::{rate, video};
    let dir = TempDir::new("hosted-node-again");
    let state = dir.join("node");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join(idn_node::server::SETTINGS_FILE),
        "auto_site = false\naudio_rate = 44100\n\n[clock]\non = false\n\n[video]\nthreads = 3\n",
    )
    .unwrap();
    let key = dir.join("release.key");
    let public = idn_open_protocol::release::keygen(&key, None).unwrap();
    let installed = Lines::default();
    for (round, product) in ["first-app", "second-app"].into_iter().enumerate() {
        let kept = installed.clone();
        host::on_host_release(move |m, _| {
            kept.lock_ok()
                .push(format!("{product} installs {} {}", m.product, m.version));
            Ok(())
        });
        let node = host::start(host::Config {
            product: Some(product.into()),
            release_key: Some(public),
            product_version: Some("0.1.0".into()),
            link: false,
            ..host::Config::hosted(host::Place {
                state: state.clone(),
                endpoint: format!("{}-again", Options::new(state.clone()).endpoint),
                system: false,
            })
        })
        .expect("the Node starts");
        assert_eq!(update::managed_by(&state).unwrap().product, product);
        assert!(direct::get().is_some());
        // (The Node tells the process its settings within a second or two.)
        let end = Instant::now() + Duration::from_secs(20);
        while (rate::machine(), video::machine().threads) != (44_100, Some(3)) {
            assert!(Instant::now() < end, "its rate and video settings");
            std::thread::sleep(Duration::from_millis(50));
        }
        let version = format!("{}.0.0", round + 1);
        let (proof, package) = release(&dir, &key, product, &version);
        let (m, _) = update::check_proof(&state, &proof, None).unwrap();
        update::install(&state, &m, &package, &proof, false, false).unwrap();
        assert_eq!(
            installed.lock_ok().last().unwrap(),
            &format!("{product} installs {product} {version}")
        );
        node.stop().unwrap();
        assert_eq!(rate::machine(), rate::DEFAULT);
        assert_eq!(video::machine(), video::VideoSettings::default());
        assert!(direct::get().is_none());
        assert_eq!(update::managed_by(&state), None);
    }
}

/// The command line: one state folder, numbers in range, no unknown option.
#[test]
fn the_command_line_is_checked() {
    let read = |line: &str| Options::read(line.split_whitespace().map(str::to_owned));
    let o = read("/s --api-port 0 --restart 3 --then-exit --programs /p --voice-elsewhere")
        .unwrap()
        .expect("options");
    assert_eq!(o.state, Path::new("/s"));
    assert_eq!((o.api_port, o.restarts, o.then_exit), (0, 3, true));
    assert!(o.voice_elsewhere && !o.voice);
    assert_eq!(o.programs_dir.as_deref(), Some(Path::new("/p")));
    assert!(read("--help").unwrap().is_none());
    for wrong in [
        "",
        "/s /t",
        "/s --api-port",
        "/s --programs",
        "/s --api-port 65536",
        "/s --no-such",
    ] {
        assert!(read(wrong).is_err(), "{wrong:?}");
    }
}
