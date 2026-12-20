use super::*;

fn parse(mode: &str, token: Option<&str>, host: Option<&str>) -> io::Result<Option<Settings>> {
    Settings::parse(Some(mode), token, host, None, "0.0.0.0:8080")
}

/// An ended run's late lines (cloudflared stopping) neither bring back a status taken
/// away nor change the next run's.
#[test]
fn an_ended_runs_lines_change_no_status() {
    let status = Mutex::new(None);
    set_for(&status, 1, &mut |st| {
        st.error = Some("context canceled".into())
    });
    assert!(status.lock_ok().is_none(), "off stays off");
    *status.lock_ok() = Some(Status {
        mode: "quick".into(),
        run: 2,
        ..Default::default()
    });
    set_for(&status, 1, &mut |st| {
        st.error = Some("context canceled".into())
    });
    assert_eq!(
        status.lock_ok().as_ref().unwrap().error,
        None,
        "not the new run's"
    );
    set_for(&status, 2, &mut |st| st.connected = true);
    assert!(
        status.lock_ok().as_ref().unwrap().connected,
        "its own run's"
    );
}

#[test]
fn settings_are_read_and_checked() {
    assert!(
        Settings::parse(None, None, None, None, "0.0.0.0:8080")
            .unwrap()
            .is_none()
    );
    assert!(parse("off", None, None).unwrap().is_none());
    let s = parse("token", Some("eyJ-secret"), Some("IDN.Example.org"))
        .unwrap()
        .unwrap();
    assert!(matches!(&s.mode, Mode::Token { host: Some(h), .. } if h == "idn.example.org"));
    assert!(!format!("{s:?}").contains("eyJ"), "the token isn't shown");
    assert!(parse("token", None, None).is_err());
    assert!(parse("token", Some("t"), Some("not a name")).is_err());
    assert!(parse("sometimes", None, None).is_err());
    let q = parse("quick", None, None).unwrap().unwrap();
    assert_eq!(q.target, "http://127.0.0.1:8080");
    let q = Settings::parse(Some("quick"), None, None, None, "[::]:9000")
        .unwrap()
        .unwrap();
    assert_eq!(q.target, "http://[::1]:9000");
    let q = Settings::parse(Some("quick"), None, None, None, "10.1.2.3:80")
        .unwrap()
        .unwrap();
    assert_eq!(q.target, "http://10.1.2.3:80");
}

#[test]
fn the_token_goes_in_the_environment_only() {
    let s = parse("token", Some("eyJ-secret"), None).unwrap().unwrap();
    let (args, env) = command(&s);
    assert_eq!(args, ["tunnel", "--no-autoupdate", "run"]);
    assert!(!args.iter().any(|a| a.contains("eyJ")));
    assert_eq!(env, [("TUNNEL_TOKEN".to_owned(), "eyJ-secret".to_owned())]);
    let (args, env) = command(&parse("quick", None, None).unwrap().unwrap());
    assert_eq!(
        args,
        [
            "tunnel",
            "--no-autoupdate",
            "--url",
            "http://127.0.0.1:8080"
        ]
    );
    assert!(env.is_empty());
}

#[test]
fn a_quick_tunnels_name_is_read_from_its_output() {
    let l = "2026-12-05T10:00:00Z INF |  https://brave-lion-sea-moon.trycloudflare.com                    |";
    assert_eq!(
        quick_name(l).as_deref(),
        Some("brave-lion-sea-moon.trycloudflare.com")
    );
    assert_eq!(
        quick_name("INF Requesting new quick Tunnel on trycloudflare.com..."),
        None
    );
    assert_eq!(
        quick_name("INF see https://developers.cloudflare.com/x"),
        None
    );
    assert_eq!(
        quick_name("ERR https://api.trycloudflare.com/tunnel failed"),
        None
    );
    // Only the banner form: an address elsewhere in a line (an error, a request's
    // path) is never the tunnel's name.
    assert_eq!(
        quick_name("ERR request to https://evil-x.trycloudflare.com failed"),
        None
    );
    assert_eq!(
        quick_name("INF |  https://a.trycloudflare.com/https://b.trycloudflare.com  |"),
        None
    );
    assert_eq!(quick_name("INF |  https://evil.example.org  |"), None);
    assert_eq!(
        quick_name("INF |  https://x.trycloudflare.com.evil.org  |"),
        None
    );
    assert_eq!(
        quick_name("INF |  https://bad_name.trycloudflare.com  |"),
        None
    );
    assert_eq!(quick_name("INF |  http://plain.trycloudflare.com  |"), None);
    assert_eq!(
        quick_name("|  https://Upper-Case.trycloudflare.com/  |\r").as_deref(),
        Some("upper-case.trycloudflare.com")
    );
    assert!(connected_line(
        "2026-12-05T10:00:01Z INF Registered tunnel connection connIndex=0"
    ));
    assert!(error_line("2026-12-05T10:00:02Z ERR failed to connect"));
    assert!(!error_line("2026-12-05T10:00:02Z INF fine"));
}

/// A stand-in cloudflared: a script that keeps its arguments and `TUNNEL_TOKEN` in
/// files, prints a quick tunnel's lines and either waits or ends at once.
#[cfg(unix)]
fn stand_in(dir: &Path, end_at_once: bool) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("cloudflared");
    let tail = if end_at_once { "exit 3" } else { "sleep 30" };
    std::fs::write(
            &p,
            format!(
                "#!/bin/sh\necho \"$@\" > \"{d}/args\"\nprintf '%s' \"$TUNNEL_TOKEN\" > \"{d}/token\"\nenv | grep -c '^IDN_' > \"{d}/idn_vars\"\n\
                 echo '2026-12-05T10:00:00Z INF |  https://brave-lion.trycloudflare.com  |' >&2\n\
                 echo '2026-12-05T10:00:01Z INF Registered tunnel connection connIndex=0' >&2\n{tail}\n",
                d = dir.display()
            ),
        )
        .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[cfg(unix)]
#[tokio::test]
async fn a_quick_tunnel_is_run_and_its_address_given() {
    let d = idn_common::testing::TempDir::new("tunnel-quick");
    let mut s = parse("quick", None, None).unwrap().unwrap();
    s.program = Some(stand_in(&d, false));
    let status = Arc::new(Mutex::new(None));
    let got = Arc::new(Mutex::new(Vec::<String>::new()));
    let g = got.clone();
    let task = tokio::spawn(run(s, status.clone(), move |a| g.lock_ok().push(a), None));
    let until = Instant::now() + Duration::from_secs(10);
    while status
        .lock_ok()
        .as_ref()
        .is_none_or(|st: &Status| !st.connected)
    {
        assert!(Instant::now() < until, "not connected");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        *got.lock_ok(),
        ["wss://brave-lion.trycloudflare.com/idn/link"]
    );
    let args = std::fs::read_to_string(d.join("args")).unwrap();
    assert_eq!(
        args.trim(),
        "tunnel --no-autoupdate --url http://127.0.0.1:8080"
    );
    assert_eq!(
        std::fs::read_to_string(d.join("idn_vars")).unwrap().trim(),
        "0"
    );
    task.abort();
}

/// Only the first banner of a run, before the first registered connection, names a
/// quick tunnel; a later one (or bytes that aren't UTF-8) changes nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_quick_tunnels_name_is_its_first_banner_only() {
    use std::os::unix::fs::PermissionsExt;
    let d = idn_common::testing::TempDir::new("tunnel-first");
    let p = d.join("cloudflared");
    std::fs::write(
        &p,
        "#!/bin/sh\n\
             printf 'INF \\377\\376 not UTF-8\\n' >&2\n\
             echo 'INF |  https://first-one.trycloudflare.com  |' >&2\n\
             echo 'INF |  https://second-one.trycloudflare.com  |' >&2\n\
             echo 'INF Registered tunnel connection connIndex=0' >&2\n\
             echo 'INF |  https://third-one.trycloudflare.com  |' >&2\n\
             echo 'INF done' >&2\n\
             sleep 30\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut s = parse("quick", None, None).unwrap().unwrap();
    s.program = Some(p);
    let status = Arc::new(Mutex::new(None));
    let got = Arc::new(Mutex::new(Vec::<String>::new()));
    let g = got.clone();
    let task = tokio::spawn(run(s, status.clone(), move |a| g.lock_ok().push(a), None));
    let until = Instant::now() + Duration::from_secs(10);
    while status
        .lock_ok()
        .as_ref()
        .is_none_or(|st: &Status| !st.connected)
    {
        assert!(Instant::now() < until, "not connected");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // (The lines after it read too.)
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *got.lock_ok(),
        ["wss://first-one.trycloudflare.com/idn/link"]
    );
    task.abort();
}

#[test]
fn the_target_follows_the_final_http_address() {
    let mut s = parse("quick", None, None).unwrap().unwrap();
    s.set_http("0.0.0.0:29210".parse().unwrap());
    assert_eq!(s.target, "http://127.0.0.1:29210");
    assert_eq!(command(&s).0[3], "http://127.0.0.1:29210");
}

#[cfg(unix)]
#[tokio::test]
async fn a_token_tunnel_gets_its_token_and_is_started_again() {
    let d = idn_common::testing::TempDir::new("tunnel-token");
    let mut s = parse("token", Some("eyJ-secret"), Some("idn.example.org"))
        .unwrap()
        .unwrap();
    s.program = Some(stand_in(&d, true));
    let status = Arc::new(Mutex::new(None));
    let got = Arc::new(Mutex::new(Vec::<String>::new()));
    let g = got.clone();
    let task = tokio::spawn(run(s, status.clone(), move |a| g.lock_ok().push(a), None));
    let until = Instant::now() + Duration::from_secs(10);
    // Why it ended, as said while it waited to start again (the new run's connected
    // line clears it).
    let mut said_ended = false;
    loop {
        let st = status.lock_ok().clone();
        said_ended |= st
            .as_ref()
            .and_then(|st| st.error.as_ref())
            .is_some_and(|e| e.contains("ended"));
        if st.is_some_and(|st| st.restarts >= 1) {
            break;
        }
        assert!(Instant::now() < until, "not started again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        *got.lock_ok(),
        ["wss://idn.example.org/idn/link"],
        "the host's, not the quick name"
    );
    assert_eq!(
        std::fs::read_to_string(d.join("token")).unwrap(),
        "eyJ-secret"
    );
    assert_eq!(
        std::fs::read_to_string(d.join("args")).unwrap().trim(),
        "tunnel --no-autoupdate run"
    );
    assert!(said_ended, "said why");
    task.abort();
}

#[tokio::test]
async fn a_missing_program_is_said() {
    let mut s = parse("quick", None, None).unwrap().unwrap();
    s.program = Some(PathBuf::from("/nonexistent/cloudflared"));
    let status = Arc::new(Mutex::new(None));
    let task = tokio::spawn(run(s, status.clone(), |_| {}, None));
    let until = Instant::now() + Duration::from_secs(5);
    while status
        .lock_ok()
        .as_ref()
        .is_none_or(|st: &Status| st.error.is_none())
    {
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let e = status.lock_ok().clone().unwrap().error.unwrap();
    assert!(
        e.contains("not found") && e.contains("IDN_CLOUDFLARED"),
        "{e}"
    );
    task.abort();
}
