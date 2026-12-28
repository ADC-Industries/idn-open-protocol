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
/// `redirects(0)` doesn't follow one; a download's too.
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
    // A download the same.
    let dir = idn_common::testing::TempDir::new("httpc-policy");
    let to = dir.join("f.bin");
    let download = |p: super::Policy| {
        super::download_with(&url, &to, t, None, &mut |_, _| {}, None, &p).unwrap_err()
    };
    let e = download(super::Policy::default().allowing(move |a| a == first));
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    let e = download(super::Policy::default().redirects(0));
    assert!(e.to_string().contains("redirects not followed"), "{e}");
    assert!(!to.exists());
}

/// Five redirects are followed and a sixth isn't, for an answer read and for a download.
#[test]
fn five_redirects_are_followed_and_no_more() {
    use std::io::{Read, Write};
    // `/N` sends on to `/N-1`; `/0` answers.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            let mut b = [0u8; 1024];
            let _ = c.read(&mut b);
            let n = b[5] - b'0';
            let _ = if n == 0 {
                write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            } else {
                write!(
                    c,
                    "HTTP/1.1 302 Found\r\nLocation: /{}\r\nContent-Length: 0\r\n\r\n",
                    n - 1
                )
            };
        }
    });
    let t = std::time::Duration::from_secs(5);
    let at = |n: u8| format!("http://127.0.0.1:{port}/{n}");
    let dir = idn_common::testing::TempDir::new("httpc-redirects");
    let to = dir.join("f.bin");
    assert_eq!(super::get(&at(5), t).unwrap(), b"ok");
    assert_eq!(
        super::download(&at(5), &to, t, None, &mut |_, _| {}).unwrap(),
        2
    );
    for e in [
        super::get(&at(6), t).unwrap_err(),
        super::download(&at(6), &to, t, None, &mut |_, _| {}).unwrap_err(),
    ] {
        assert!(e.to_string().contains("too many redirects"), "{e}");
    }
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
    // Equipment plugged in directly has such an address: only what is fetched refuses it.
    let direct = ip("169.254.169.254");
    assert!(not_this_machine(direct) && !idn_common::net::elsewhere(direct));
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
    } else {
        idn_common::testing::skip("network", "no route out, so no address of an interface");
    }
}

#[test]
fn addresses_split() {
    let s = |u: &str| {
        let at = super::split_url(u).unwrap();
        (at.tls, at.host, at.port, at.path)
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
    // Within one time for all of them too.
    let t = super::connect_within(&[dead, to], WAIT, None).unwrap();
    assert_eq!(t.peer_addr().unwrap(), to);
    assert!(super::connect_within(&[dead], WAIT, None).is_err());
}

/// What a [`script`] says to one request: this answer, or nothing, the connection ended.
type Said = Option<&'static str>;

/// Reads one request off `c`: its head and its body's length; `None` when the connection
/// ended first.
fn read_request(c: &mut impl std::io::BufRead) -> Option<(String, usize)> {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if c.read_line(&mut head).ok()? == 0 {
            return None;
        }
    }
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0u8; length];
    c.read_exact(&mut body).ok()?;
    Some((head, length))
}

/// A server on this machine that says to the requests of its first connection what
/// `script`'s first list has, and so on, each connection open until its list is done and
/// its client has ended it (or a request was to get nothing). Each request it got: the
/// connection's number, its head, its body's length.
fn script(script: Vec<Vec<Said>>) -> (String, std::sync::mpsc::Receiver<(usize, String, usize)>) {
    use std::io::Write;
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", l.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for (n, says) in script.into_iter().enumerate() {
            let Ok((c, _)) = l.accept() else { return };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut c = std::io::BufReader::new(c);
                for said in says {
                    let Some((head, length)) = read_request(&mut c) else {
                        return;
                    };
                    let _ = tx.send((n, head, length));
                    let Some(said) = said else { return };
                    let _ = c.get_mut().write_all(said.as_bytes());
                }
                let _ = read_request(&mut c);
            });
        }
    });
    (url, rx)
}

const OK: Said = Some("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
const WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// One request over `kept`, its answer read whole; what `sent` was told of its body.
fn ask(
    kept: &super::Kept,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
) -> std::io::Result<(Vec<u8>, Vec<usize>)> {
    let mut told = Vec::new();
    let one = super::Ask {
        method,
        body,
        kept: Some(kept),
        ..super::Ask::get(url, WAIT)
    };
    let answer = super::open(&one, &mut |n| {
        told.push(n);
        Ok(())
    })?;
    Ok((answer.whole(1 << 20)?.body, told))
}

#[test]
fn a_connection_is_kept_for_the_next_request() {
    let chunks =
        Some("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\no\r\n1\r\nk\r\n0\r\n\r\n");
    let last = Some("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok");
    let (url, got) = script(vec![vec![OK, chunks, OK, last], vec![OK], vec![OK]]);
    let kept = super::Kept::default();
    for method in ["GET", "GET", "PUT", "DELETE", "GET"] {
        assert_eq!(ask(&kept, method, &url, None).unwrap().0, b"ok");
    }
    // A request that must not be made twice has a connection of its own.
    assert_eq!(ask(&kept, "POST", &url, Some(b"x")).unwrap().0, b"ok");
    let got: Vec<_> = got.iter().take(6).collect();
    let on: Vec<usize> = got.iter().map(|(n, ..)| *n).collect();
    assert_eq!(on, [0, 0, 0, 0, 1, 2]);
    assert!(got.iter().all(|(_, head, _)| !head.contains("Connection")));
}

/// A kept connection that ends as the next request goes: it is sent again, once, over a new
/// one, and its caller is told of each byte once.
#[test]
fn a_request_a_kept_connection_lost_is_sent_again_once() {
    let (url, got) = script(vec![vec![OK, None], vec![OK, None], vec![None], vec![OK]]);
    let kept = super::Kept::default();
    let body = vec![7u8; super::STEP + 9];
    ask(&kept, "GET", &url, None).unwrap();
    let (answer, told) = ask(&kept, "PUT", &url, Some(&body)).unwrap();
    assert_eq!(answer, b"ok");
    assert_eq!(told.iter().sum::<usize>(), body.len());
    // The new one gives no answer either: that is the error.
    let e = ask(&kept, "GET", &url, None).unwrap_err();
    assert_ne!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    let got: Vec<_> = got.iter().take(5).map(|(n, _, len)| (n, len)).collect();
    assert_eq!(
        got,
        [(0, 0), (0, body.len()), (1, body.len()), (1, 0), (2, 0)]
    );
}

/// An answer that began and was cut short is an error, its request not sent again; and so
/// is a request its caller ended.
#[test]
fn a_request_is_not_sent_again_once_its_answer_began() {
    let half = Some("HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\nok");
    // (Then the server ends the connection: its client's next request gets nothing.)
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", l.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        use std::io::Write;
        let mut c = std::io::BufReader::new(l.accept().unwrap().0);
        for said in [OK, half] {
            read_request(&mut c).unwrap();
            c.get_mut().write_all(said.unwrap().as_bytes()).unwrap();
        }
        drop(c);
        l.set_nonblocking(true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        l.accept().is_err()
    });
    let kept = super::Kept::default();
    ask(&kept, "GET", &url, None).unwrap();
    let e = ask(&kept, "GET", &url, None).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof, "{e}");
    assert!(server.join().unwrap(), "no second connection");

    let (url, got) = script(vec![vec![OK, OK]]);
    let kept = super::Kept::default();
    ask(&kept, "GET", &url, None).unwrap();
    let one = super::Ask {
        method: "PUT",
        body: Some(b"x"),
        kept: Some(&kept),
        ..super::Ask::get(&url, WAIT)
    };
    let stop = std::io::Error::other("enough");
    let mut stop = Some(stop);
    let e = super::open(&one, &mut |_| Err(stop.take().unwrap())).unwrap_err();
    assert_eq!(e.to_string(), "enough");
    drop(kept);
    assert!(got.iter().all(|(n, ..)| n == 0));
}

/// A request with an end is over by then, though its answer goes on coming a byte at a time;
/// and a connection kept after one has no end for the next.
#[test]
fn a_request_ends_when_it_must() {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut c = std::io::BufReader::new(l.accept().unwrap().0);
        let _ = read_request(&mut c);
        let _ = c
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n");
        while c.get_mut().write_all(b"x").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let began = Instant::now();
    let one = super::Ask {
        until: Some(began + Duration::from_millis(500)),
        ..super::Ask::get(&url, Duration::from_secs(60))
    };
    let e = super::open(&one, &mut |_| Ok(()))
        .and_then(|a| a.whole(1 << 20))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert!(began.elapsed() < Duration::from_secs(20));

    let (url, got) = script(vec![vec![OK, OK]]);
    let kept = super::Kept::default();
    let one = super::Ask {
        until: Some(Instant::now() + Duration::from_secs(2)),
        kept: Some(&kept),
        ..super::Ask::get(&url, WAIT)
    };
    let first = super::open(&one, &mut |_| Ok(())).unwrap();
    assert_eq!(first.whole(1 << 20).unwrap().body, b"ok");
    std::thread::sleep(Duration::from_millis(2100));
    assert_eq!(ask(&kept, "GET", &url, None).unwrap().0, b"ok");
    drop(kept);
    assert!(got.iter().all(|(n, ..)| n == 0), "over the one kept");
}

/// A request with a stop ends once it is set, over a kept connection too, and isn't asked
/// again over a new one.
#[test]
fn a_request_ends_at_its_stop() {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", l.local_addr().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let set = stop.clone();
    let server = std::thread::spawn(move || {
        let mut c = std::io::BufReader::new(l.accept().unwrap().0);
        read_request(&mut c).unwrap();
        c.get_mut().write_all(OK.unwrap().as_bytes()).unwrap();
        // The second gets nothing.
        read_request(&mut c).unwrap();
        set.store(true, Ordering::Relaxed);
        assert!(read_request(&mut c).is_none(), "closed");
        l.set_nonblocking(true).unwrap();
        assert!(l.accept().is_err(), "asked once");
    });
    let kept = super::Kept::default();
    let one = super::Ask {
        stop: Some(&stop),
        kept: Some(&kept),
        ..super::Ask::get(&url, Duration::from_secs(60))
    };
    let first = super::open(&one, &mut |_| Ok(())).unwrap();
    assert_eq!(first.whole(99).unwrap().body, b"ok");
    let began = Instant::now();
    assert!(super::open(&one, &mut |_| Ok(())).is_err());
    assert!(began.elapsed() < Duration::from_secs(20));
    server.join().unwrap();
}

/// Under TLS too, several requests go over one connection.
#[test]
fn a_connection_under_tls_is_kept() {
    use std::io::Write;
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
    let provider = idn_open_protocol::secure::crypto_provider();
    let server = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key)
        .unwrap();
    let server = std::sync::Arc::new(server);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/x", l.local_addr().unwrap());
    let connections = std::thread::spawn(move || {
        // (Each connection answers three requests; four are made.)
        for _ in 0..2 {
            let tcp = l.accept().unwrap().0;
            let conn = rustls::ServerConnection::new(server.clone()).unwrap();
            let mut c = std::io::BufReader::new(rustls::StreamOwned::new(conn, tcp));
            for _ in 0..3 {
                if read_request(&mut c).is_none() {
                    return;
                }
                c.get_mut().write_all(OK.unwrap().as_bytes()).unwrap();
                c.get_mut().flush().unwrap();
            }
        }
    });
    let tls = std::sync::Arc::new(super::client_config(true).unwrap());
    let kept = super::Kept::default();
    for _ in 0..4 {
        let one = super::Ask {
            tls: Some(&tls),
            kept: Some(&kept),
            ..super::Ask::get(&url, WAIT)
        };
        let answer = super::open(&one, &mut |_| Ok(())).unwrap();
        assert_eq!(answer.whole(99).unwrap().body, b"ok");
    }
    drop(kept);
    connections.join().unwrap();
}
