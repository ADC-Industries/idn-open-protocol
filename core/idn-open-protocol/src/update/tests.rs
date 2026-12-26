use super::*;
use idn_common::testing::TempDir;

/// An install in a unit of its own is waited for, its exit status and output its own,
/// the wait out of the Node's control group.
#[test]
fn an_install_in_a_unit_is_waited_for_with_its_output() {
    let c = in_unit(
        "idn-carrier-update-1-2-3",
        "/opt/app/install",
        &["a b".into()],
    );
    assert_eq!(c.get_program(), "systemd-run");
    let args: Vec<String> = c
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "--scope",
            "--quiet",
            "--collect",
            "--unit=idn-carrier-update-1-2-3",
            "systemd-run",
            "--wait",
            "--pipe",
            "--collect",
            "--unit=idn-carrier-update-1-2-3",
            "/opt/app/install",
            "a b",
        ]
    );
}

/// The carrier's command gets none of IDN's secrets; other variables it does.
#[cfg(unix)]
#[test]
fn an_install_isnt_given_idns_secrets() {
    // SAFETY: test-only; these names are read by no other test of this library.
    unsafe {
        std::env::set_var("IDN_DDNS_TOKEN", "secret");
        std::env::set_var("IDN_DDNS_USER", "ann");
    }
    let state = TempDir::new("update-secrets");
    let script = "echo \"[$IDN_DDNS_TOKEN|$IDN_DDNS_USER]\"";
    let mut c = spawn_detached(&state, "sh", &["-c".into(), script.into()], false).unwrap();
    assert!(c.wait().unwrap().success());
    let said = std::fs::read_to_string(dir(&state).join("carrier.log")).unwrap();
    assert_eq!(said.trim(), "[|ann]");
}

#[test]
fn where_an_update_is_and_how_an_install_went() {
    let state = TempDir::new("update");
    let d = dir(&state);
    std::fs::create_dir_all(&d).unwrap();
    assert_eq!(from_files(&state), None);
    // Staged for the next start, there until its install begins.
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"one").unwrap();
    stage(&state, "1.0.0", &pkg, &json!({"manifest": "m1"})).unwrap();
    assert_eq!(from_files(&state).unwrap().state, "staged");
    let s = take_staged(&state).unwrap();
    assert_eq!(
        (s.version.as_str(), s.package.as_path()),
        ("1.0.0", pkg.as_path())
    );
    assert_eq!(from_files(&state).unwrap().state, "staged");
    // Installing: the package kept; the carrier changed by the next start, done.
    let at = begin_install(&state, "1.0.0", &pkg, &s.proof, "app 0.9", false).unwrap();
    assert!(at.is_file() && at.starts_with(d.join("kept").join("1.0.0")));
    assert_eq!(take_staged(&state), None);
    assert_eq!(from_files(&state).unwrap().state, "installing");
    let p = finish_install(&state, "app 1.0").unwrap();
    assert_eq!((p.state.as_str(), p.version.as_str()), ("done", "1.0.0"));
    assert_eq!(from_files(&state).unwrap().state, "done");
    assert_eq!(finish_install(&state, "app 1.0"), None, "decided once");
    assert_eq!(previous(&state), None, "nothing before it");
    // A second release: the first is then the way back.
    std::thread::sleep(Duration::from_millis(5));
    let pkg2 = state.join("pkg2.tar.gz");
    std::fs::write(&pkg2, b"two").unwrap();
    begin_install(
        &state,
        "2.0.0",
        &pkg2,
        &json!({"manifest": "m2"}),
        "app 1.0",
        false,
    )
    .unwrap();
    assert_eq!(finish_install(&state, "app 2.0").unwrap().state, "done");
    let back = previous(&state).unwrap();
    assert_eq!(back.version, "1.0.0");
    assert_eq!(std::fs::read(&back.package).unwrap(), b"one");
    assert_eq!(back.proof["manifest"], "m1");
    // A third that doesn't change the carrier: failed, its package dropped, the way
    // back unchanged.
    std::thread::sleep(Duration::from_millis(5));
    let pkg3 = state.join("pkg3.tar.gz");
    std::fs::write(&pkg3, b"three").unwrap();
    begin_install(&state, "3.0.0", &pkg3, &Value::Null, "app 2.0", false).unwrap();
    let p = finish_install(&state, "app 2.0").unwrap();
    assert_eq!(p.state, "failed");
    assert!(p.error.contains("didn't change"), "{}", p.error);
    assert!(!d.join("kept").join("3.0.0").exists());
    assert_eq!(previous(&state).unwrap().version, "1.0.0");
    // The rollback: the earlier package installed again, said as rolled back; the
    // two then swap.
    std::thread::sleep(Duration::from_millis(5));
    begin_install(
        &state,
        &back.version,
        &back.package,
        &back.proof,
        "app 2.0",
        true,
    )
    .unwrap();
    assert_eq!(
        finish_install(&state, "app 1.0").unwrap().state,
        "rolled_back"
    );
    assert_eq!(previous(&state).unwrap().version, "2.0.0");
    // Couldn't start: failed with why.
    install_failed(&state, "4.0.0", "no such program").unwrap();
    let p = from_files(&state).unwrap();
    assert_eq!(
        (p.state.as_str(), p.error.as_str()),
        ("failed", "no such program")
    );
}

/// A package named as the kept record (`release.json`) is kept under another name:
/// the install gets the package, not the record written over it.
#[test]
fn a_package_named_as_the_record_is_kept_apart_from_it() {
    let state = TempDir::new("update-record-name");
    let pkg = state.join("release.json");
    std::fs::write(&pkg, b"the package").unwrap();
    let at = begin_install(&state, "1.0.0", &pkg, &Value::Null, "app 0.9", false).unwrap();
    assert_eq!(std::fs::read(&at).unwrap(), b"the package");
    let record = at.with_file_name("release.json");
    assert_ne!(at, record);
    assert_eq!(load(&record).unwrap()["version"], "1.0.0");
}

/// The installed version offered again and not going in: its kept package (the one
/// installed) stays, and a rollback still has its way back.
#[test]
fn a_failed_reinstall_keeps_the_installed_package() {
    let state = TempDir::new("update-reinstall");
    let d = dir(&state);
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"one").unwrap();
    begin_install(
        &state,
        "1.0.0",
        &pkg,
        &json!({"manifest": "m1"}),
        "app 0.9",
        false,
    )
    .unwrap();
    assert_eq!(finish_install(&state, "app 1.0").unwrap().state, "done");
    assert_eq!(installed_version(&state).as_deref(), Some("1.0.0"));
    let kept = d.join("kept").join("1.0.0");
    let again = kept.join("pkg.tar.gz");
    begin_install(
        &state,
        "1.0.0",
        &again,
        &json!({"manifest": "m1"}),
        "app 1.0",
        false,
    )
    .unwrap();
    assert_eq!(finish_install(&state, "app 1.0").unwrap().state, "failed");
    assert!(again.is_file(), "the installed release's package kept");
    // Failed to start, the same.
    begin_install(
        &state,
        "1.0.0",
        &again,
        &json!({"manifest": "m1"}),
        "app 1.0",
        false,
    )
    .unwrap();
    install_failed(&state, "1.0.0", "no such program").unwrap();
    assert!(again.is_file());
}

/// An install that stays `installing` past the limit is recorded failed; a command
/// that exits non-zero fails the install it started, not a later one.
#[test]
fn an_install_times_out_or_fails_with_its_command() {
    let state = TempDir::new("update-timeout");
    let d = dir(&state);
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"one").unwrap();
    begin_install(&state, "2.0.0", &pkg, &Value::Null, "app 1.0", false).unwrap();
    assert!(!expire_install(&state), "not yet");
    // Started two hours ago (the default limit is an hour).
    let f = d.join("installing.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
    v["at"] = json!(idn_common::epoch::secs() - 7200);
    std::fs::write(&f, v.to_string()).unwrap();
    let p = from_files(&state).unwrap();
    assert_eq!(p.state, "failed");
    assert!(p.error.contains("didn't finish"), "{}", p.error);
    assert!(!f.exists() && !d.join("kept").join("2.0.0").exists());
    // The command's exit: only the install it started.
    let pkg = state.join("pkg3.tar.gz");
    std::fs::write(&pkg, b"three").unwrap();
    begin_install(&state, "3.0.0", &pkg, &Value::Null, "app 1.0", false).unwrap();
    let at = installing_since(&state).unwrap();
    assert!(!command_failed(&state, "3.0.0", at + 1, Some(1)));
    assert!(!command_failed(&state, "2.0.0", at, Some(1)));
    assert_eq!(from_files(&state).unwrap().state, "installing");
    assert!(command_failed(&state, "3.0.0", at, Some(2)));
    let p = from_files(&state).unwrap();
    assert!(
        p.state == "failed" && p.error.contains("exited with 2"),
        "{p:?}"
    );
}

/// A staged update whose start is cut off, or fails for something that may pass, is there
/// for the next start; the third is the last, recorded as failed with why.
#[test]
fn a_staged_update_is_tried_at_three_starts() {
    let state = TempDir::new("update-tries");
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"one").unwrap();
    let staged = dir(&state).join("staged.json");
    stage(&state, "1.0.0", &pkg, &Value::Null).unwrap();
    // Cut off three times: the fourth start gives it up.
    for _ in 0..INSTALL_TRIES {
        assert_eq!(take_staged(&state).unwrap().version, "1.0.0");
        assert_eq!(from_files(&state).unwrap().state, "staged");
    }
    assert_eq!(take_staged(&state), None);
    let p = from_files(&state).unwrap();
    assert!(p.state == "failed" && p.error.contains("cut off"), "{p:?}");
    assert!(!staged.exists());
    // Failing three times: given up at the third, with the last reason.
    stage(&state, "1.1.0", &pkg, &Value::Null).unwrap();
    for n in 1..=INSTALL_TRIES {
        take_staged(&state).unwrap();
        let again = staged_failed(&state, "1.1.0", "the disk is full", false);
        assert_eq!(again, n < INSTALL_TRIES);
    }
    let p = from_files(&state).unwrap();
    assert!(p.state == "failed" && p.error.contains("the disk is full"));
    assert!(!staged.exists());
    // For good: at once.
    stage(&state, "1.2.0", &pkg, &Value::Null).unwrap();
    take_staged(&state).unwrap();
    assert!(!staged_failed(&state, "1.2.0", "not signed", true));
    assert!(!staged.exists());
    assert_eq!(from_files(&state).unwrap().error, "not signed");
}

/// The time of day set forward or back during an install doesn't end it, nor keep it for
/// ever: this process's own clock measures it.
#[test]
fn the_time_of_day_set_during_an_install_does_not_end_it() {
    let state = TempDir::new("update-clock");
    let now = idn_common::epoch::secs();
    // One begun by an earlier process ten minutes ago, as the time of day says once.
    let first = installing_for(&state, now - 600);
    assert!(first >= Duration::from_secs(600) && first < Duration::from_secs(660));
    let set = |by: Duration| {
        use idn_common::sync::LockOk as _;
        RUNNING.lock_ok().get_mut(&*state).unwrap().before = by;
    };
    // (Not asked of the time of day again: what was known then stays.)
    set(Duration::ZERO);
    assert!(installing_for(&state, now - 600) < Duration::from_secs(60));
    // One of this process's begins at nothing, whatever its time says.
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"one").unwrap();
    begin_install(&state, "2.0.0", &pkg, &Value::Null, "app 1.0", false).unwrap();
    let at = installing_since(&state).unwrap();
    assert!(installing_for(&state, at) < Duration::from_secs(60));
    assert!(!expire_install(&state));
    set(Duration::from_secs(7200));
    assert!(expire_install(&state));
    // One recorded for a time still to come (the clock was set back) isn't kept for ever.
    assert!(installing_for(&state, now + 86_400) < Duration::from_secs(60));
}

/// A package that can't be kept leaves the one kept before, and is itself where it was.
#[test]
fn a_package_that_cant_be_kept_leaves_the_one_before() {
    let state = TempDir::new("update-keep");
    let pkg = |name: &str, bytes: &[u8]| {
        std::fs::write(state.join(name), bytes).unwrap();
        state.join(name)
    };
    let one = pkg("one.tar.gz", b"one");
    begin_install(&state, "1.0.0", &one, &Value::Null, "app 0.9", false).unwrap();
    install_done(&state, "1.0.0", false).unwrap();
    let kept = kept_dir(&state).join("1.0.0").join("one.tar.gz");
    // (Nothing to keep: the package is gone.)
    let gone = state.join("gone.tar.gz");
    assert!(begin_install(&state, "1.0.0", &gone, &Value::Null, "app 1.0", false).is_err());
    assert_eq!(std::fs::read(&kept).unwrap(), b"one");
    assert_eq!(installed_version(&state).as_deref(), Some("1.0.0"));
    assert_eq!(std::fs::read_dir(kept_dir(&state)).unwrap().count(), 1);
    // The same version again: the new package in its place, still the one installed.
    let again = pkg("again.tar.gz", b"again");
    begin_install(&state, "1.0.0", &again, &Value::Null, "app 1.0", false).unwrap();
    assert!(!kept.exists());
    assert_eq!(installed_version(&state).as_deref(), Some("1.0.0"));
}

/// Marking a release installed removes those never installed and those before the last two,
/// not one whose record can't be read.
#[test]
fn a_kept_release_with_an_unreadable_record_stays() {
    let state = TempDir::new("update-kept-unread");
    let k = kept_dir(&state);
    for (version, installed_at) in [("1.0", json!(1)), ("2.0", json!(2)), ("2.5", Value::Null)] {
        std::fs::create_dir_all(k.join(version)).unwrap();
        let v = json!({"version": version, "installed_at": installed_at});
        std::fs::write(k.join(version).join("release.json"), v.to_string()).unwrap();
    }
    std::fs::create_dir_all(k.join("3.0")).unwrap();
    std::fs::write(k.join("3.0").join("release.json"), b"{\"vers").unwrap();
    std::fs::create_dir_all(k.join(".new-9.0")).unwrap();
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"four").unwrap();
    begin_install(&state, "4.0", &pkg, &Value::Null, "app 2.0", false).unwrap();
    install_done(&state, "4.0", false).unwrap();
    let mut left: Vec<String> = std::fs::read_dir(&k)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["2.0", "3.0", "4.0"]);
}

/// One update at a time for a state folder, whichever path asks; refused while the
/// carrier installs one.
#[test]
fn one_update_at_a_time() {
    let state = TempDir::new("update-busy");
    let other = TempDir::new("update-busy-other");
    let b = take_busy(&state).unwrap();
    assert!(take_busy(&state).is_err());
    let _o = take_busy(&other).expect("another Node isn't held up");
    drop(b);
    let pkg = state.join("pkg.tar.gz");
    std::fs::write(&pkg, b"one").unwrap();
    begin_install(&state, "1.0.0", &pkg, &Value::Null, "app 0.9", false).unwrap();
    assert!(
        take_busy(&state)
            .unwrap_err()
            .to_string()
            .contains("installing")
    );
    finish_install(&state, "app 1.0").unwrap();
    take_busy(&state).unwrap();
}

#[test]
fn a_damaged_state_file_is_set_aside_and_read_as_none() {
    let state = TempDir::new("update-damaged");
    let d = dir(&state);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("staged.json"), b"{\"version\": \"0.3").unwrap();
    assert_eq!(from_files(&state), None);
    assert!(!d.join("staged.json").exists());
    assert!(std::fs::read_dir(&d).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("staged.json.bad-")
    }));
}

#[test]
fn the_install_command_is_split_and_filled_in_without_a_shell() {
    let pkg = Path::new("/var/lib/idn-node/updates/kept/1.2.0/my app.deb");
    let (prog, args) = command_from_template(
        "/usr/bin/sudo -n /opt/app/install --file {package} --to=v{version}",
        pkg,
        "1.2.0",
    )
    .unwrap();
    assert_eq!(prog, "/usr/bin/sudo");
    assert_eq!(
        args,
        [
            "-n",
            "/opt/app/install",
            "--file",
            "/var/lib/idn-node/updates/kept/1.2.0/my app.deb",
            "--to=v1.2.0",
        ]
    );
    // Quotes keep a path with spaces whole; nothing else is special (no shell).
    let (prog, args) = command_from_template(
        r#""C:\Program Files\App\setup.exe"  /S "/pkg={package}" ; rm -rf $HOME"#,
        Path::new("C:\\x\\a.exe"),
        "2",
    )
    .unwrap();
    assert_eq!(prog, r"C:\Program Files\App\setup.exe");
    assert_eq!(args, ["/S", "/pkg=C:\\x\\a.exe", ";", "rm", "-rf", "$HOME"]);
    assert_eq!(
        split_template(r#"a "" {package}"#).unwrap(),
        ["a", "", "{package}"]
    );
    // Refused: nothing to run, a quote left open, no package named.
    for bad in [
        "",
        "   ",
        r#""" {package}"#,
        r#"app "{package}"#,
        "app --all",
    ] {
        let e = split_template(bad).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
    }
}

/// A package of `n` bytes and its manifest entry.
fn package(n: usize) -> (Vec<u8>, release::Package) {
    let bytes: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
    let p = release::Package {
        platform: release::platform(),
        name: "../example-player-setup.exe".into(),
        size: n as u64,
        sha256: crate::hash::sha256_hex(&bytes),
    };
    (bytes, p)
}

fn quick() -> FetchOptions {
    FetchOptions {
        piece: 1000,
        pause: Duration::from_millis(1),
        max_pause: Duration::from_millis(2),
        ..FetchOptions::default()
    }
}

/// Serves `bytes` as a Site Manager would.
fn serve(bytes: &[u8], offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let at = (offset as usize).min(bytes.len());
    Ok(bytes[at..(at + len).min(bytes.len())].to_vec())
}

#[test]
fn a_package_is_fetched_in_pieces_through_failed_tries() {
    let state = TempDir::new("update-fetch");
    let (bytes, p) = package(3500);
    // Each piece fails twice (an error, then an empty piece), then comes.
    let (mut calls, mut asked) = (0u32, Vec::new());
    let mut said = Vec::new();
    let path = fetch_package(
        &state,
        "example-player",
        "1.0.0",
        &p,
        &FetchOptions {
            progress_step: 0,
            ..quick()
        },
        |offset, len| {
            calls += 1;
            match calls % 3 {
                1 => Err(io::Error::other("the Site Manager restarting")),
                2 => Ok(Vec::new()),
                _ => {
                    asked.push((offset, len));
                    serve(&bytes, offset, len)
                }
            }
        },
        |pc| said.push(pc),
    )
    .unwrap();
    // Its own name only (never a folder), the bytes as served, no part left.
    let d = download_dir(&state, "example-player", "1.0.0").unwrap();
    assert_eq!(path, d.join("example-player-setup.exe"));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(!d.join("example-player-setup.exe.part").exists());
    assert_eq!(calls, 12);
    // Never more asked for than the package holds.
    assert_eq!(asked, [(0, 1000), (1000, 1000), (2000, 1000), (3000, 500)]);
    assert_eq!(said, [28, 57, 85, 100]);
}

#[test]
fn progress_is_said_every_step_and_100_once() {
    let state = TempDir::new("update-progress");
    let (bytes, p) = package(10_000);
    let mut said = Vec::new();
    let opts = FetchOptions {
        progress_step: 30,
        ..quick()
    };
    fetch_package(
        &state,
        "example-player",
        "1.0.0",
        &p,
        &opts,
        |o, l| serve(&bytes, o, l),
        |pc| said.push(pc),
    )
    .unwrap();
    assert_eq!(said, [30, 60, 90, 100]);
    // An empty package: 100 only.
    let (_, empty) = package(0);
    let mut said = Vec::new();
    fetch_package(
        &state,
        "example-player",
        "1.0.0",
        &empty,
        &opts,
        |_, _| unreachable!(),
        |pc| said.push(pc),
    )
    .unwrap();
    assert_eq!(said, [100]);
}

#[test]
fn a_fetch_that_keeps_failing_fails_with_its_error() {
    let state = TempDir::new("update-fails");
    let (_, p) = package(3500);
    let mut calls = 0;
    let e = fetch_package(
        &state,
        "example-player",
        "1.0.0",
        &p,
        &quick(),
        |_, _| {
            calls += 1;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "403 Forbidden",
            ))
        },
        |_| {},
    )
    .unwrap_err();
    assert_eq!(calls, FetchOptions::default().tries);
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert!(e.to_string().contains("403 Forbidden"), "{e}");
    let download = download_dir(&state, "example-player", "1.0.0").unwrap();
    assert_eq!(
        std::fs::read_dir(&download).unwrap().count(),
        0,
        "nothing left"
    );
}

#[test]
fn a_package_that_doesnt_match_its_release_is_refused() {
    let state = TempDir::new("update-bad-hash");
    let (bytes, mut p) = package(3500);
    let download = download_dir(&state, "example-player", "1.0.0").unwrap();
    // Other bytes than the release signed (its hash), then a piece longer than asked.
    p.sha256 = crate::hash::sha256_hex(b"another package");
    let e = fetch_package(
        &state,
        "example-player",
        "1.0.0",
        &p,
        &quick(),
        |o, l| serve(&bytes, o, l),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read_dir(&download).unwrap().count(), 0);
    let (_, p) = package(3500);
    let e = fetch_package(
        &state,
        "example-player",
        "1.0.0",
        &p,
        &quick(),
        |_, l| Ok(vec![0u8; l + 1]),
        |_| {},
    )
    .unwrap_err();
    assert!(e.to_string().contains("asked for"), "{e}");
    assert_eq!(std::fs::read_dir(&download).unwrap().count(), 0);
}

/// What earlier downloads left goes at a start, the package staged for it stays; nothing
/// goes while an update is under way.
#[test]
fn left_downloads_are_swept_but_the_staged_package() {
    let state = TempDir::new("update-sweep");
    let put = |product: &str, version: &str, name: &str| {
        let d = download_dir(&state, product, version).unwrap();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(name), b"x").unwrap();
        d.join(name)
    };
    let old = put("app", "1.0.0", "app.tar.gz");
    let cut = put("app", "2.0.0", "app.tar.gz.part");
    let other = put("other", "2.0.0", "other.tar.gz");
    let staged = put("app", "2.0.0", "app.tar.gz");
    stage(&state, "2.0.0", &staged, &Value::Null).unwrap();
    let busy = take_busy(&state).unwrap();
    sweep_downloads(&state);
    assert!(cut.exists(), "one is under way");
    drop(busy);
    sweep_downloads(&state);
    assert!(!old.exists() && !cut.exists() && !other.exists());
    assert!(!download_dir(&state, "app", "1.0.0").unwrap().exists());
    assert_eq!(take_staged(&state).unwrap().package, staged);
    assert!(staged.exists());
    // Taken, and not installed: there for the next start, until it is given up.
    sweep_downloads(&state);
    assert!(staged.exists());
    assert!(!staged_failed(&state, "2.0.0", "not signed", true));
    sweep_downloads(&state);
    assert!(!staged.exists());
}
