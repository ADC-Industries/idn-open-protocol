use super::*;

fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn hosts_split_with_and_without_ports() {
    assert_eq!(split_host("[::1]:8080"), ("::1", Some(8080)));
    assert_eq!(split_host("[::1]"), ("::1", None));
    assert_eq!(split_host("::1"), ("::1", None));
    assert_eq!(split_host("fe80::1:2"), ("fe80::1:2", None));
    assert_eq!(split_host("host:80"), ("host", Some(80)));
    assert_eq!(split_host(" host "), ("host", None));
    assert_eq!(split_host("10.0.0.5:29215"), ("10.0.0.5", Some(29215)));
    // Not a port: nothing split.
    assert_eq!(split_host("host:abc"), ("host:abc", None));
    // An empty port: the default one (as URL parsers read it).
    assert_eq!(split_host("host:"), ("host", None));
    assert_eq!(split_host("host:99999"), ("host:99999", None));
    assert_eq!(split_host("[::1]:x"), ("[::1]:x", None));
    assert_eq!(split_host("[::1"), ("[::1", None));
    assert_eq!(split_host(""), ("", None));
}

#[test]
fn loopback_names() {
    for n in [
        "localhost",
        "LocalHost",
        "localhost.",
        "panel.localhost",
        "127.0.0.1",
        "127.1.2.3",
        "::1",
        "[::1]",
        "::ffff:127.0.0.1",
    ] {
        assert!(is_loopback_name(n), "{n}");
    }
    for n in [
        "",
        "localhost.example",
        "evil-localhost",
        ".localhost",
        "10.0.0.1",
        "[::2]",
        "fe80::1",
        "0.0.0.0",
        "::",
        "é.localhos",
    ] {
        assert!(!is_loopback_name(n), "{n}");
    }
}

#[test]
fn bearer_tokens() {
    let b = |v: &str| bearer(&map(&[("authorization", v)])).map(str::to_owned);
    assert_eq!(b("Bearer abc"), Some("abc".into()));
    assert_eq!(b("bearer abc"), Some("abc".into()));
    assert_eq!(b("BEARER   abc  "), Some("abc".into()));
    assert_eq!(b("  Bearer\tabc"), Some("abc".into()));
    assert_eq!(b("Bearer "), None);
    assert_eq!(b("Bearer"), None);
    assert_eq!(b("Bearerabc"), None);
    assert_eq!(b("Basic YWxhZGRpbjpvcGVu"), None);
    assert_eq!(b(""), None);
    assert_eq!(bearer(&map(&[])), None);
    // axum's map, the same rules.
    let mut h = tungstenite::http::HeaderMap::new();
    h.insert("authorization", "bearer idn1.x".parse().unwrap());
    assert_eq!(bearer(&h), Some("idn1.x"));
}

#[test]
fn cookies_from_every_header() {
    let h = map(&[("cookie", "a=1; idn_site = s1 ;b=2")]);
    assert_eq!(cookie(&h, "idn_site"), Some("s1"));
    assert_eq!(cookie(&h, "b"), Some("2"));
    assert_eq!(cookie(&h, "c"), None);
    assert_eq!(cookie(&h, "idn"), None);
    let mut m = tungstenite::http::HeaderMap::new();
    m.append("cookie", "a=1".parse().unwrap());
    m.append("cookie", "idn_sm_session=t2; x=".parse().unwrap());
    assert_eq!(cookie(&m, "idn_sm_session"), Some("t2"));
    assert_eq!(cookie(&m, "x"), Some(""));
    assert_eq!(cookie(&m, "a"), Some("1"));
}

#[test]
fn set_cookie_values() {
    assert_eq!(
        set_cookie("idn_site", "abc")
            .max_age(Duration::from_secs(3600))
            .secure(true)
            .to_string(),
        "idn_site=abc; Path=/; HttpOnly; SameSite=Strict; Max-Age=3600; Secure"
    );
    assert_eq!(
        set_cookie("s", "").max_age(Duration::ZERO).to_string(),
        "s=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
    );
    assert_eq!(
        set_cookie("v", "t").same_site(SameSite::Lax).to_string(),
        "v=t; Path=/; HttpOnly; SameSite=Lax"
    );
    // SameSite=None only with Secure.
    assert_eq!(
        set_cookie("v", "t")
            .same_site(SameSite::None)
            .http_only(false)
            .path("/voice")
            .to_string(),
        "v=t; Path=/voice; SameSite=None; Secure"
    );
}

#[test]
fn an_empty_port_is_the_default_and_host_checks_are_strict() {
    assert_eq!(split_host("127.0.0.1:"), ("127.0.0.1", None));
    assert_eq!(split_host("[::1]:"), ("::1", None));
    assert_eq!(split_host("host:abc"), ("host:abc", None));
    assert!(is_loopback_host("localhost") && is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("[::1]") && is_loopback_host("LOCALHOST."));
    assert!(!is_loopback_host("evil.localhost") && is_loopback_name("evil.localhost"));
    assert!(!is_loopback_host("example.com"));
}

#[test]
fn origins_from_this_server_only() {
    // No Origin: a program's (or a browser's own-page GET).
    assert!(same_origin(&map(&[("host", "site:29202")])));
    assert!(same_origin(&map(&[])));
    // No Origin, but the browser says another site's page sent it (a lab check).
    assert!(!same_origin(&map(&[
        ("host", "site"),
        ("sec-fetch-site", "cross-site")
    ])));
    assert!(same_origin(&map(&[
        ("host", "site"),
        ("sec-fetch-site", "same-origin")
    ])));
    // Host and port must match; any case; the scheme only when asked for.
    let h = map(&[("origin", "https://Site:29202"), ("host", "site:29202")]);
    assert!(same_origin(&h));
    assert!(same_origin_by(&h, true));
    assert!(!same_origin_by(&h, false));
    assert!(!same_origin(&map(&[
        ("origin", "https://site:1"),
        ("host", "site:29202")
    ])));
    assert!(!same_origin(&map(&[
        ("origin", "https://evil.example"),
        ("host", "site")
    ])));
    assert!(!same_origin(&map(&[("origin", "null"), ("host", "site")])));
    // An Origin with no Host: not this server's.
    assert!(!same_origin(&map(&[("origin", "http://site")])));
    // A default port on either side; a proxy's X-Forwarded-Host.
    assert!(same_origin(&map(&[
        ("origin", "https://sm.example"),
        ("host", "sm.example:443")
    ])));
    assert!(same_origin(&map(&[
        ("origin", "http://sm.example:80"),
        ("host", "sm.example")
    ])));
    assert!(!same_origin(&map(&[
        ("origin", "https://sm.example"),
        ("host", "sm.example:80")
    ])));
    assert!(same_origin(&map(&[
        ("origin", "https://sm.example"),
        ("host", "idn-site-manager:8080"),
        ("x-forwarded-host", "sm.example")
    ])));
    assert!(same_origin(&map(&[
        ("origin", "http://[::1]:80"),
        ("host", "[::1]")
    ])));
    // axum's map, the same rules.
    let mut m = tungstenite::http::HeaderMap::new();
    m.insert("origin", "http://10.0.0.5:29300".parse().unwrap());
    m.insert("host", "10.0.0.5:29300".parse().unwrap());
    assert!(same_origin(&m));
    m.insert("host", "10.0.0.6:29300".parse().unwrap());
    assert!(!same_origin(&m));
}

#[test]
fn the_client_behind_a_trusted_proxy() {
    let peer: IpAddr = "127.0.0.1".parse().unwrap();
    let mut h = HashMap::new();
    h.insert("x-forwarded-for".to_owned(), "9.9.9.9, 1.2.3.4".to_owned());
    let lo = |ip: IpAddr| ip.is_loopback();
    // The rightmost entry not a trusted proxy: 1.2.3.4 (9.9.9.9 is what the client said).
    assert_eq!(
        client_ip(&h, peer, lo),
        "1.2.3.4".parse::<IpAddr>().unwrap()
    );
    // Not through a trusted proxy: the peer itself, whatever the headers say.
    let other: IpAddr = "5.6.7.8".parse().unwrap();
    assert_eq!(client_ip(&h, other, lo), other);
    // Nothing forwarded: the peer.
    assert_eq!(client_ip(&HashMap::new(), peer, lo), peer);
}

#[test]
fn trusted_proxies_are_loopback_and_those_named() {
    let lo: IpAddr = "127.0.0.1".parse().unwrap();
    let tunnel: IpAddr = "172.17.0.5".parse().unwrap();
    let other: IpAddr = "5.6.7.8".parse().unwrap();
    let t = TrustedProxies::default();
    assert!(t.trusts(lo) && !t.trusts(tunnel) && !t.trusts(other));
    let t = TrustedProxies {
        loopback: false,
        addrs: vec![tunnel],
    };
    assert!(!t.trusts(lo) && t.trusts(tunnel) && !t.trusts(other));
}

#[test]
fn trusted_proxies_over_ipv6_sockets() {
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    // Loopback reached over an IPv6 socket, and IPv6's own.
    let t = TrustedProxies::default();
    assert!(t.trusts(ip("::ffff:127.0.0.1")) && t.trusts(ip("::1")));
    assert!(!t.trusts(ip("::ffff:5.6.7.8")));
    // A named address matches its mapped form, whichever side has it.
    let t = TrustedProxies {
        loopback: false,
        addrs: vec![ip("172.17.0.5"), ip("::ffff:10.0.0.9")],
    };
    assert!(t.trusts(ip("::ffff:172.17.0.5")) && t.trusts(ip("172.17.0.5")));
    assert!(t.trusts(ip("10.0.0.9")) && t.trusts(ip("::ffff:10.0.0.9")));
    assert!(!t.trusts(ip("::ffff:127.0.0.1")) && !t.trusts(ip("10.0.0.8")));
    // As client_ip's `trusted`: a mapped loopback peer is the proxy it is.
    let mut h = HashMap::new();
    h.insert("x-forwarded-for".to_owned(), "1.2.3.4".to_owned());
    let d = TrustedProxies::default();
    assert_eq!(
        client_ip(&h, ip("::ffff:127.0.0.1"), |a| d.trusts(a)),
        ip("1.2.3.4")
    );
}

#[test]
fn forwarded_entries_with_ports_and_brackets() {
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    let peer = ip("127.0.0.1");
    let lo = |a: IpAddr| a.is_loopback();
    let xff = |v: &str| {
        let mut h = HashMap::new();
        h.insert("x-forwarded-for".to_owned(), v.to_owned());
        h
    };
    // A port or brackets on a hop: still the address (a trusted one skipped over).
    assert_eq!(client_ip(&xff("1.2.3.4:80"), peer, lo), ip("1.2.3.4"));
    assert_eq!(
        client_ip(&xff("1.2.3.4, [::1]:80"), peer, lo),
        ip("1.2.3.4")
    );
    assert_eq!(client_ip(&xff("1.2.3.4, [::1]"), peer, lo), ip("1.2.3.4"));
    assert_eq!(
        client_ip(&xff("[2001:db8::7]:443"), peer, lo),
        ip("2001:db8::7")
    );
    assert_eq!(
        client_ip(&xff("1.2.3.4, 127.0.0.1:9000"), peer, lo),
        ip("1.2.3.4")
    );
    // Not an address: the unspecified one, counted with all such.
    assert_eq!(client_ip(&xff("1.2.3.4, junk"), peer, lo), ip("0.0.0.0"));
    assert_eq!(client_ip(&xff("[1.2.3.4]:x"), peer, lo), ip("0.0.0.0"));
}

#[test]
fn https_believed_only_from_a_trusted_proxy() {
    let proxy: IpAddr = "127.0.0.1".parse().unwrap();
    let other: IpAddr = "5.6.7.8".parse().unwrap();
    let lo = |ip: IpAddr| ip.is_loopback();
    let h = |pairs: &[(&str, &str)]| map(pairs);
    // Own TLS: yes, whatever the headers.
    assert!(came_by_https(&HashMap::new(), other, true, lo));
    // A trusted proxy saying so: trimmed, any case.
    assert!(came_by_https(
        &h(&[("x-forwarded-proto", " HTTPS ")]),
        proxy,
        false,
        lo
    ));
    assert!(!came_by_https(
        &h(&[("x-forwarded-proto", "http")]),
        proxy,
        false,
        lo
    ));
    // A list: the nearest proxy's (last) entry counts.
    assert!(!came_by_https(
        &h(&[("x-forwarded-proto", "https, http")]),
        proxy,
        false,
        lo
    ));
    assert!(came_by_https(
        &h(&[("x-forwarded-proto", "http,https")]),
        proxy,
        false,
        lo
    ));
    // Anything else is not a yes.
    assert!(!came_by_https(
        &h(&[("x-forwarded-proto", "javascript")]),
        proxy,
        false,
        lo
    ));
    // Not a trusted proxy: never believed.
    assert!(!came_by_https(
        &h(&[("x-forwarded-proto", "https")]),
        other,
        false,
        lo
    ));
    assert!(!came_by_https(
        &h(&[("cf-visitor", r#"{"scheme":"https"}"#)]),
        other,
        false,
        lo
    ));
    // Cloudflare's header from a trusted proxy, when there is no X-Forwarded-Proto.
    assert!(came_by_https(
        &h(&[("cf-visitor", r#"{ "scheme": "https" }"#)]),
        proxy,
        false,
        lo
    ));
    assert!(!came_by_https(
        &h(&[("cf-visitor", r#"{"scheme":"http"}"#)]),
        proxy,
        false,
        lo
    ));
    assert!(!came_by_https(
        &h(&[("cf-visitor", "nothttps")]),
        proxy,
        false,
        lo
    ));
    // Nothing said: no.
    assert!(!came_by_https(&HashMap::new(), proxy, false, lo));
    // The trait's method says the same.
    assert!(Headers::came_by_https(
        &h(&[("x-forwarded-proto", "https")]),
        proxy,
        false,
        lo
    ));
}
