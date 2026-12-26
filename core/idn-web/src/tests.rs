//! Tests of the web server's parts.

use super::server::read_request;
use super::*;

#[test]
fn a_logins_life_is_a_number_of_hours() {
    let of = |v| crate::sessions::login_life_of(v).map(|d| d.as_secs() / 3600);
    assert_eq!(of(None), Some(12));
    assert_eq!((of(Some("1")), of(Some(" 720 "))), (Some(1), Some(720)));
    for bad in ["0", "721", "-1", "12h", "1.5"] {
        assert_eq!(of(Some(bad)), None, "{bad}");
    }
}

#[test]
fn hand_off_tokens_are_good_once_and_only_with_the_key() {
    let a = HandOff::random();
    let b = HandOff::from_hex(&a.key_hex()).unwrap();
    let t = a.issue();
    assert!(b.take(&t), "the other program, same key");
    assert!(!b.take(&t), "once only");
    assert!(!HandOff::random().take(&a.issue()), "another key");
    assert!(!a.take("1.2.3") && !a.take("") && !a.take(&format!("{}x", a.issue())));
}

#[test]
fn loopback_panels_answer_only_to_their_own_address() {
    assert!(loopback_host(Some("127.0.0.1:29212"), 29212));
    assert!(loopback_host(Some("LocalHost:29212"), 29212));
    assert!(lan_host_ok(Some("192.168.1.20:8090")));
    assert!(lan_host_ok(Some("[fe80::1]:8090")));
    assert!(lan_host_ok(Some("switcher:8090")));
    assert!(lan_host_ok(Some("switcher.local:8090")));
    assert!(!lan_host_ok(Some("evil.example.com:8090")));
    // This machine's name under a domain that isn't the system's: refused.
    let me = idn_open_protocol::discovery::hostname().to_ascii_lowercase();
    assert!(!lan_host_ok(Some(&format!(
        "{me}.attacker-example.invalid:8090"
    ))));
    assert!(!lan_host_ok(None));
    assert!(loopback_host(Some("[::1]:29212"), 29212));
    assert!(!loopback_host(Some("evil.example:29212"), 29212));
    assert!(!loopback_host(Some("127.0.0.1:7976"), 29212));
    assert!(!loopback_host(Some("127.0.0.1"), 29212), "no port");
    // Names under localhost: not for a Host check (DNS rebinding through a resolver
    // that sends them to DNS).
    assert!(!loopback_host(Some("panel.localhost:29212"), 29212));
    assert!(loopback_host(Some("localhost:29212"), 29212));
    assert!(!loopback_host(None, 29212));
    assert!(
        !lan_host_ok(Some("[evil.example]:8090")),
        "brackets: IPv6 only"
    );
}

#[test]
fn passwords_hash_and_verify() {
    let h = hash_password("St Mark's AV").unwrap();
    assert!(h.starts_with("$argon2id$"));
    assert!(verify_password(&h, "St Mark's AV"));
    assert!(!verify_password(&h, "st mark's av"));
    assert!(!verify_password("not a hash", "x"));
}

#[test]
fn changes_need_the_header_and_the_own_origin() {
    let mut r = Request {
        method: "POST".into(),
        path: "/".into(),
        query: String::new(),
        headers: HashMap::new(),
        body: Vec::new(),
        peer: "127.0.0.1".parse().unwrap(),
        tls: true,
    };
    r.headers.insert("host".into(), "site:29202".into());
    assert!(!r.may_change("X-IDN-Node"));
    r.headers.insert("x-idn-node".into(), "1".into());
    assert!(r.may_change("X-IDN-Node"));
    r.headers
        .insert("origin".into(), "https://evil.example".into());
    assert!(!r.may_change("X-IDN-Node"));
    r.headers
        .insert("origin".into(), "https://site:29202".into());
    assert!(r.may_change("X-IDN-Node"));
}

#[test]
fn the_password_gate() {
    let g =
        PasswordGate::new("open sesame", Duration::from_secs(60), "t_cookie", "X-Test").unwrap();
    let req = |body: &str, cookie: Option<&str>| {
        let mut r = Request {
            method: "POST".into(),
            path: "/api/v1/login".into(),
            query: String::new(),
            headers: HashMap::new(),
            body: body.as_bytes().to_vec(),
            peer: "10.0.0.9".parse().unwrap(),
            tls: true,
        };
        r.headers.insert("x-test".into(), "1".into());
        if let Some(c) = cookie {
            r.headers.insert("cookie".into(), c.into());
        }
        r
    };
    let r = g
        .handle(&req(r#"{"password":"nope"}"#, None), &|_| {})
        .unwrap();
    assert_eq!(r.status, "403 Forbidden");
    assert_eq!(refusal_of(&r).code, Code::NotSignedIn);
    let r = g
        .handle(&req(r#"{"password":"open sesame"}"#, None), &|_| {})
        .unwrap();
    assert_eq!(r.status, "200 OK");
    let set = r
        .headers
        .iter()
        .find(|(k, _)| k == "Set-Cookie")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert!(set.contains("Secure") && set.contains("HttpOnly"));
    let cookie = set.split(';').next().unwrap().to_owned();
    let mut get = req("", Some(&cookie));
    get.method = "GET".into();
    get.path = "/api/v1/state".into();
    assert!(g.allowed(&get));
    assert!(g.handle(&get, &|_| {}).is_none(), "not a login request");
    assert!(!g.allowed(&req("", Some("t_cookie=forged"))));
    // Five wrong passwords block the address, also when they come at once (each is
    // counted before its slow check).
    let g = std::sync::Arc::new(g);
    let threads: Vec<_> = (0..7)
        .map(|_| {
            let (g, r) = (g.clone(), req(r#"{"password":"x"}"#, None));
            std::thread::spawn(move || g.handle(&r, &|_| {}).unwrap().status)
        })
        .collect();
    let refused = threads
        .into_iter()
        .map(|t| t.join().unwrap())
        .filter(|s| *s == "429 Too Many Requests")
        .count();
    // (The wrong one before the right one stays counted: a right password takes back
    // only its own try.)
    assert_eq!(refused, 3, "7 at once: exactly 4 more tried");
    let r = g
        .handle(&req(r#"{"password":"open sesame"}"#, None), &|_| {})
        .unwrap();
    assert_eq!(r.status, "429 Too Many Requests");
}

#[test]
fn repeated_cookie_headers_are_all_read() {
    let raw = b"GET / HTTP/1.1\r\nHost: a\r\nCookie: x=1\r\ncookie: idn_site=s2\r\nHost: b\r\n\r\n";
    let r = read_request(
        &mut &raw[..],
        "127.0.0.1".parse().unwrap(),
        false,
        &[],
        None,
    )
    .unwrap();
    assert_eq!(r.cookie("x"), Some("1"));
    assert_eq!(r.cookie("idn_site"), Some("s2"));
    assert_eq!(r.header("host"), Some("b"), "any other header: the last");
}

#[test]
fn json_strings_escape() {
    assert_eq!(
        json_str("a\"b\\c\n</script>"),
        "\"a\\\"b\\\\c\\n\\u003c/script>\""
    );
}

/// A refusal's JSON holds its code: its status's, FFmpeg's own, or the one given; read
/// back as the refusal it is.
#[test]
fn a_refusal_says_its_code() {
    let body = |r: &Response| -> serde_json::Value { serde_json::from_slice(&r.body).unwrap() };
    let r = Response::json_err("404 Not Found", "no such page");
    assert_eq!(
        body(&r),
        serde_json::json!({"ok": false, "error": "no such page", "code": "not_found"})
    );
    let gone = idn_common::ffmpeg::Program::Ffmpeg.missing().to_string();
    let r = Response::json_err("400 Bad Request", &gone);
    assert_eq!(body(&r)["code"], "ffmpeg_not_found");
    let no = Code::MachineOffline.why("the machine isn't connected");
    let r = Response::json_coded("400 Bad Request", &no);
    assert_eq!(body(&r)["code"], "machine_offline");
    assert_eq!(refusal_of(&r), no);
    let r = Response::text("503 Service Unavailable", "starting");
    assert_eq!(refusal_of(&r), Code::NotRunning.why("starting"));
}

/// A body given a piece at a time goes out whole under the length said; a piece that
/// comes empty too early ends the answer short, as an error.
#[test]
fn a_body_in_pieces_is_sent_whole_or_ends_short() {
    let pieces = |n: usize| {
        let mut left = n;
        move || {
            let now = left.min(3);
            left -= now;
            Ok(vec![b'x'; now])
        }
    };
    let mut out = Vec::new();
    let r = Response::ok("text/plain", "ab").then(10, pieces(20));
    r.write(&mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Content-Length: 10\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\nabxxxxxxxx"), "{text}");
    // The pieces end before the length said.
    let mut out = Vec::new();
    let r = Response::ok("text/plain", "ab").then(10, pieces(4));
    let e = r.write(&mut out).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    assert!(out.ends_with(b"abxxxx"));
}

/// An answer says `no-store` unless it says itself how it may be kept: then only that.
#[test]
fn an_answers_own_cache_control_stands_alone() {
    let text = |r: Response| {
        let mut out = Vec::new();
        r.write(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    let plain = text(Response::ok("text/plain", "a"));
    assert_eq!(plain.matches("Cache-Control:").count(), 1, "{plain}");
    assert!(plain.contains("Cache-Control: no-store\r\n"), "{plain}");
    let kept = text(Response::ok("text/plain", "a").with("Cache-Control", "private, max-age=60"));
    assert_eq!(kept.matches("Cache-Control:").count(), 1, "{kept}");
    assert!(
        kept.contains("Cache-Control: private, max-age=60\r\n"),
        "{kept}"
    );
}

/// Every answer has each security header once, as it is meant, and one empty line before
/// its body.
#[test]
fn every_answer_has_the_security_headers() {
    let answers = [
        Response::ok("text/html", "page"),
        Response::json_err("404 Not Found", "no such page"),
        Response::redirect("/login"),
    ];
    for r in answers {
        let mut out = Vec::new();
        r.write(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert_eq!(body.as_bytes(), r.body, "{text}");
        let of = |name: &str| -> Vec<&str> {
            head.split("\r\n")
                .skip(1)
                .map(|l| l.split_once(": ").unwrap_or_else(|| panic!("{l:?}")))
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v)
                .collect()
        };
        assert_eq!(of("X-Content-Type-Options"), ["nosniff"]);
        assert_eq!(of("X-Frame-Options"), ["DENY"]);
        assert_eq!(of("Referrer-Policy"), ["no-referrer"]);
        assert_eq!(of("Cache-Control"), ["no-store"]);
        assert_eq!(
            of("Content-Security-Policy"),
            [
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
              img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
            ]
        );
    }
}
