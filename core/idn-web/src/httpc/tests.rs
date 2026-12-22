#[test]
fn answers_plain_and_chunked() {
    assert_eq!(
        super::parse(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello").unwrap(),
        (200, b"hello".to_vec())
    );
    assert_eq!(
            super::parse(b"HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap(),
            (201, b"abcde".to_vec())
        );
    assert!(super::parse(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort").is_err());
    // No length, and TLS ended without its notice: not taken as whole.
    let open = b"HTTP/1.1 200 OK\r\n\r\nabc";
    assert_eq!(super::parse_full(open, false).unwrap().2, b"abc");
    assert!(super::parse_full(open, true).is_err());
    assert!(super::parse_full(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc", true).is_ok());
    let (s, loc, _) = super::parse_full(
        b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /b?x=1\r\nContent-Length: 0\r\n\r\n",
        false,
    )
    .unwrap();
    assert_eq!((s, loc.as_deref()), (307, Some("/b?x=1")));
}

/// A download checked against its pin: the right file kept, a changed one refused and
/// nothing left behind.
#[test]
fn a_pinned_download_keeps_only_the_right_file() {
    use sha2::Digest;
    use std::io::{Read, Write};
    let body = b"the model's bytes".to_vec();
    let serve = |body: Vec<u8>| {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 1024];
            let _ = c.read(&mut b);
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let _ = c.write_all(&body);
        });
        format!("http://127.0.0.1:{port}/m.bin")
    };
    let dir = idn_common::testing::TempDir::new("httpc-pin");
    let to = dir.join("m.bin");
    let pin = super::Expected {
        size: body.len() as u64,
        sha256: sha2::Sha256::digest(&body).into(),
    };
    let t = std::time::Duration::from_secs(5);
    // The right bytes: kept.
    let n = super::download(&serve(body.clone()), &to, t, Some(pin), &mut |_, _| {}).unwrap();
    assert_eq!(n, body.len() as u64);
    assert_eq!(std::fs::read(&to).unwrap(), body);
    std::fs::remove_file(&to).unwrap();
    // The same size, one byte changed: refused, nothing kept.
    let mut changed = body.clone();
    changed[0] ^= 1;
    let e = super::download(&serve(changed), &to, t, Some(pin), &mut |_, _| {}).unwrap_err();
    assert!(e.to_string().contains("not the pinned file"), "{e}");
    assert!(!to.exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no .part left");
    // Another size: refused before anything is written.
    let e =
        super::download(&serve(b"short".to_vec()), &to, t, Some(pin), &mut |_, _| {}).unwrap_err();
    assert!(e.to_string().contains("expected"), "{e}");
    assert!(!to.exists());
}

/// A download stopped: ended within about a second,
/// even while the server sends nothing, `Interrupted`, nothing left behind.
#[test]
fn a_stopped_download_ends_soon_and_leaves_nothing() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let mut b = [0u8; 1024];
        let _ = c.read(&mut b);
        let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n");
        let _ = c.write_all(&[7u8; 1000]);
        // Then nothing, for longer than the test waits.
        std::thread::sleep(std::time::Duration::from_secs(20));
    });
    let dir = idn_common::testing::TempDir::new("httpc-stop");
    let to = dir.join("m.bin");
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        s2.store(true, Ordering::Relaxed);
    });
    let t0 = std::time::Instant::now();
    let e = super::download_stoppable(
        &format!("http://127.0.0.1:{port}/m.bin"),
        &to,
        std::time::Duration::from_secs(15),
        None,
        &mut |_, _| {},
        Some(&stop),
    )
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "{e}");
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(3),
        "{:?}",
        t0.elapsed()
    );
    assert!(!to.exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no .part left");
}

/// A policy's address check covers the first connection and every redirect's, and
/// `redirects(0)` doesn't follow one (an integrator's feed request, 2026-12-02).
#[test]
fn a_policy_checks_every_connection_and_redirect() {
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr};
    // Answers each connection with a redirect to 127.0.0.2.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let mut b = [0u8; 1024];
            let _ = c.read(&mut b);
            let _ = write!(
                c,
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.2:{port}/inner\r\nContent-Length: 0\r\n\r\n"
            );
        }
    });
    let url = format!("http://127.0.0.1:{port}/feed.csv");
    let t = std::time::Duration::from_secs(5);
    // This machine refused at the first connection.
    let e = super::get_with(
        &url,
        t,
        &super::Policy::default().allowing(super::not_this_machine),
    )
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    // The first address let, the redirect's not: refused before connecting.
    let first = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
    let e = super::get_with(
        &url,
        t,
        &super::Policy::default().allowing(move |a| a == first),
    )
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    assert!(e.to_string().contains("127.0.0.2"), "{e}");
    // Redirects not followed: an error naming where it pointed.
    let e = super::get_with(&url, t, &super::Policy::default().redirects(0)).unwrap_err();
    assert!(e.to_string().contains("redirects not followed"), "{e}");
    assert!(e.to_string().contains("127.0.0.2"), "{e}");
}

/// An error names the address by its host only, the first one's and a redirect's: a key in
/// the path, the query or the login never goes where the error is shown.
#[test]
fn errors_name_an_address_without_its_key() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let mut b = [0u8; 1024];
            let n = c.read(&mut b).unwrap_or(0);
            let head = if b[..n].starts_with(b"GET /moved") {
                "302 Found\r\nLocation: /SECRET/f.csv?key=SECRET"
            } else if b[..n].starts_with(b"GET /file") {
                "200 OK"
            } else {
                "403 Forbidden"
            };
            let _ = write!(c, "HTTP/1.1 {head}\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let at = |path: &str| format!("http://127.0.0.1:{port}/{path}?key=SECRET");
    let t = std::time::Duration::from_secs(5);
    let one = super::Policy::default().redirects(1);
    let none = super::Policy::default().redirects(0);
    let dir = idn_common::testing::TempDir::new("httpc-errors");
    let to = dir.join("f.bin");
    let pin = super::Expected {
        size: 5,
        sha256: [0; 32],
    };
    let errors = [
        super::get(&at("SECRET/f.csv"), t).unwrap_err(),
        super::get_with(&at("moved"), t, &one).unwrap_err(),
        super::get_with(&at("moved"), t, &none).unwrap_err(),
        super::redirect_of(&at("f.csv"), t).unwrap_err(),
        super::download(&at("f.csv"), &to, t, None, &mut |_, _| {}).unwrap_err(),
        super::download(&at("file"), &to, t, Some(pin), &mut |_, _| {}).unwrap_err(),
    ];
    for e in errors {
        let e = e.to_string();
        assert!(e.contains(&format!("http://127.0.0.1:{port}/…")), "{e}");
        assert!(!e.contains("SECRET"), "{e}");
    }
}

/// `get_with_up_to`: an answer over the limit refused (with a length or chunked, the
/// limit named), one at the limit taken.
#[test]
fn a_limit_with_a_policy_refuses_a_longer_answer() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let mut b = [0u8; 1024];
            let n = c.read(&mut b).unwrap_or(0);
            let req = String::from_utf8_lossy(&b[..n]).into_owned();
            let _ = if req.starts_with("GET /chunked") {
                write!(
                    c,
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3e9\r\n{}\r\n0\r\n\r\n",
                    "x".repeat(1001)
                )
            } else {
                write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{}",
                    "x".repeat(1000)
                )
            };
        }
    });
    let t = std::time::Duration::from_secs(5);
    let p = super::Policy::default().allowing(|_| true);
    let at = |path: &str| format!("http://127.0.0.1:{port}{path}");
    assert_eq!(
        super::get_with_up_to(&at("/ok"), t, 1000, &p)
            .unwrap()
            .len(),
        1000
    );
    let e = super::get_with_up_to(&at("/ok"), t, 999, &p).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    assert!(e.to_string().contains("999 bytes"), "{e}");
    let e = super::get_with_up_to(&at("/chunked"), t, 1000, &p).unwrap_err();
    assert!(e.to_string().contains("1000 bytes"), "{e}");
    // Far over: refused while it is read.
    let big = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bport = big.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut c, _) = big.accept().unwrap();
        let mut b = [0u8; 1024];
        let _ = c.read(&mut b);
        let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\n\r\n");
        let chunk = vec![b'x'; 65536];
        for _ in 0..1600 {
            if c.write_all(&chunk).is_err() {
                return;
            }
        }
    });
    let e = super::get_with_up_to(&format!("http://127.0.0.1:{bport}/big"), t, 1 << 20, &p)
        .unwrap_err();
    assert!(e.to_string().contains("1 MiB"), "{e}");
}

/// A caller's `User-Agent` replaces the default one: one header, never two (a DDNS
/// provider answers `badagent` to a malformed request).
#[test]
fn a_callers_user_agent_is_the_only_one() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let h = std::thread::spawn(move || {
        let mut got = Vec::new();
        for _ in 0..2 {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 4096];
            let n = c.read(&mut b).unwrap_or(0);
            got.push(String::from_utf8_lossy(&b[..n]).to_ascii_lowercase());
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
        got
    });
    let url = format!("http://127.0.0.1:{port}/x");
    let t = std::time::Duration::from_secs(5);
    let mine = vec![("user-agent".to_owned(), "Mine/1".to_owned())];
    super::request("GET", &url, &mine, None, false, t).unwrap();
    super::request("GET", &url, &[], None, false, t).unwrap();
    let got = h.join().unwrap();
    assert_eq!(got[0].matches("user-agent:").count(), 1, "{}", got[0]);
    assert!(got[0].contains("user-agent: mine/1"), "{}", got[0]);
    assert!(
        got[1].contains("user-agent: idn-open-protocol"),
        "{}",
        got[1]
    );
}

/// A method that isn't one word is refused before anything is sent: it would put lines
/// of the caller's choosing into the request.
#[test]
fn a_method_with_a_space_or_a_line_break_is_refused() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let h = std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let mut b = [0u8; 4096];
        let n = c.read(&mut b).unwrap_or(0);
        let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        String::from_utf8_lossy(&b[..n]).into_owned()
    });
    let url = format!("http://127.0.0.1:{port}/x");
    let t = std::time::Duration::from_secs(5);
    for m in ["", "GET /y HTTP/1.1\r\nX-Evil: 1\r\n", "GET\n", "GET X"] {
        let e = super::request(m, &url, &[], None, false, t).unwrap_err();
        assert!(e.to_string().contains("method"), "{m:?}: {e}");
    }
    // A token is sent as it is.
    super::request("M-SEARCH", &url, &[], None, false, t).unwrap();
    assert!(h.join().unwrap().starts_with("M-SEARCH /x HTTP/1.1\r\n"));
}

/// `request_with` checks its one connection's address.
#[test]
fn a_request_with_a_policy_checks_its_address() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let e = super::request_with(
        "POST",
        &format!("http://127.0.0.1:{port}/cue"),
        &[],
        Some(b"go"),
        false,
        std::time::Duration::from_secs(5),
        &super::Policy::default().allowing(super::not_this_machine),
    )
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    drop(l);
}

#[test]
fn address_checks() {
    use super::{not_this_machine, public_only};
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    for own in [
        "127.0.0.1",
        "127.8.9.10",
        "::1",
        "0.0.0.0",
        "::",
        "::ffff:127.0.0.1",
        "fe80::1",
    ] {
        assert!(!not_this_machine(ip(own)), "{own}");
        assert!(!public_only(ip(own)), "{own}");
    }
    for lan in [
        "64:ff9b::a00:1",
        "2002:a00:1::1",
        "2001:0:1::1",
        "::10.0.0.1",
        "198.18.0.1",
        "fec0::1",
        "192.168.1.20",
        "10.0.0.5",
        "172.20.1.1",
        "169.254.169.254",
        "fe80::1",
        "fd00::1",
        "100.64.0.1",
        "::ffff:10.0.0.1",
    ] {
        assert!(!public_only(ip(lan)), "{lan}");
    }
    for web in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
        assert!(public_only(ip(web)), "{web}");
        assert!(not_this_machine(ip(web)), "{web}");
    }
    // An address an interface here holds (whatever the machine routes out with).
    if let Some(own) = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
        .and_then(|s| s.local_addr())
        .ok()
        .map(|a| a.ip())
        .filter(|a| !a.is_unspecified())
    {
        assert!(!not_this_machine(own), "{own}");
    }
}

#[test]
fn addresses_split() {
    let s = |u: &str| {
        let (tls, host, port, path, _) = super::split_url(u).unwrap();
        (tls, host, port, path)
    };
    assert_eq!(
        s("https://[::1]:8443/a b"),
        (true, "::1".into(), 8443, "/a%20b".into())
    );
    assert_eq!(
        s("http://[fe80::1]"),
        (false, "fe80::1".into(), 80, "/".into())
    );
    assert_eq!(s("https://host"), (true, "host".into(), 443, "/".into()));
    assert_eq!(
        s("https://a.org?format=csv#top"),
        (true, "a.org".into(), 443, "/?format=csv".into())
    );
    assert_eq!(
        s("http://a.org/x?y#z"),
        (false, "a.org".into(), 80, "/x?y".into())
    );
    assert!(super::split_url("ftp://x").is_err());
}

#[test]
fn redirects_resolve() {
    use super::resolve;
    assert_eq!(resolve("https://a.com/x/y?z", "/b"), "https://a.com/b");
    assert_eq!(resolve("https://a.com/x/y", "c"), "https://a.com/x/c");
    assert_eq!(resolve("https://a.com", "c"), "https://a.com/c");
    assert_eq!(resolve("https://a.com?q=1", "/b"), "https://a.com/b");
    assert_eq!(
        resolve("https://a.com/x", "https://b.org/q"),
        "https://b.org/q"
    );
    // Another host, the same scheme.
    assert_eq!(
        resolve("https://a.com/x", "//cdn.example.com/f"),
        "https://cdn.example.com/f"
    );
    assert_eq!(resolve("http://a.com", "//b.org"), "http://b.org");
}

#[test]
fn a_connection_tries_the_next_address_when_one_fails() {
    use std::net::TcpListener;
    // An address nothing listens on (refused at once), then one that answers.
    let dead = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let live = TcpListener::bind("127.0.0.1:0").unwrap();
    let to = live.local_addr().unwrap();
    let t = super::connect_any(&[dead, to], std::time::Duration::from_secs(2), None).unwrap();
    assert_eq!(t.peer_addr().unwrap(), to);
    assert!(super::connect_any(&[dead], std::time::Duration::from_secs(2), None).is_err());
}
