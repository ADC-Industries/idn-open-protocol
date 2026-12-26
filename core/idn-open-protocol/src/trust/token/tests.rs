use super::*;

struct Site {
    key: KeyFile,
    id: String,
}

fn site() -> Site {
    let key = KeyFile::generate().unwrap();
    let id = key.fingerprint()[..16].to_owned();
    Site { key, id }
}

fn claims(s: &Site, engine: &str, machine: &str, scope: Scope, iat: u64) -> Claims {
    Claims::new(&s.id, "alice", "Alice", engine, machine, scope, iat, 3600).unwrap()
}

fn expect<'a>(s: &'a Site, engine: &'a str, machine: &'a str, now: u64) -> Expect<'a> {
    Expect {
        ca_public: &s.key.public,
        site: &s.id,
        engine,
        machine,
        now,
    }
}

/// Site options with these site-wide entries (key, value).
fn opts(entries: &[(&str, u64)]) -> SiteOptions {
    let mut o = SiteOptions::default();
    for (k, v) in entries {
        o.set(&super::super::OptionScope::Site, k, &v.to_string(), "")
            .unwrap();
    }
    o
}

/// A client with keys from several sites picks one by its `site` claim (§N.43).
#[test]
fn site_of_reads_the_site_unchecked() {
    let (a, b) = (site(), site());
    let ta = sign(
        &claims(&a, "app:hostapp", "*", Scope::Control, 1_763_450_000),
        &a.key,
    )
    .unwrap();
    let tb = sign(
        &claims(&b, "app:hostapp", "*", Scope::Read, 1_763_450_000),
        &b.key,
    )
    .unwrap();
    assert_eq!(site_of(&ta).as_deref(), Some(a.id.as_str()));
    assert_eq!(site_of(&format!(" {tb}\n")).as_deref(), Some(b.id.as_str()));
    assert_eq!(site_of("idn1.garbage"), None);
    assert_eq!(site_of("not a token"), None);
}

/// A named API key: lives for years, is checked as a key, stops
/// at its own not-before; a user's token can't claim a key's life.
#[test]
fn api_keys_live_long_and_stop_one_by_one() {
    let s = site();
    let t0 = 1_763_450_000;
    let none = &SiteOptions::default();
    let c = Claims::new_key(
        &s.id,
        "ab12",
        "Stream Deck",
        "switcher",
        "*",
        Scope::Control,
        t0,
    )
    .unwrap();
    assert_eq!((c.sub.as_str(), c.key), ("key:ab12", true));
    let tok = sign(&c, &s.key).unwrap();
    let year = 365 * 24 * 3600;
    let got = verify(&tok, &expect(&s, "switcher", "fp1", t0 + 3 * year), none).unwrap();
    assert!(got.key);
    // Its own not-before stops it; another key's doesn't.
    let nb = opts(&[(not_before_key("key:ab12").as_str(), t0 + 10)]);
    assert_eq!(
        verify(&tok, &expect(&s, "switcher", "fp1", t0 + 20), &nb).unwrap_err(),
        TokenError::Revoked
    );
    let other = opts(&[(not_before_key("key:cd34").as_str(), t0 + 10)]);
    assert!(verify(&tok, &expect(&s, "switcher", "fp1", t0 + 20), &other).is_ok());
    // A user's token stretched past 12 hours, or one saying "key" without a key's
    // subject: refused.
    let mut long = claims(&s, "switcher", "*", Scope::Control, t0);
    long.exp = t0 + MAX_LIFE + 1;
    assert!(sign(&long, &s.key).is_err());
    let mut fake = claims(&s, "switcher", "*", Scope::Control, t0);
    fake.key = true;
    fake.exp = t0 + year;
    let forged = sign(&fake, &s.key).unwrap();
    assert_eq!(
        verify(&forged, &expect(&s, "switcher", "fp1", t0 + 10), none).unwrap_err(),
        TokenError::TooLong
    );
}

/// A token made and checked; each wrong thing refused with its reason.
#[test]
fn tokens_are_signed_by_the_site_and_checked_by_the_engine() {
    let s = site();
    let t0 = 1_763_450_000;
    let none = &SiteOptions::default();
    let tok = sign(&claims(&s, "desk", "fp1", Scope::Control, t0), &s.key).unwrap();
    assert!(tok.starts_with("idn1."));
    let c = verify(&tok, &expect(&s, "desk", "fp1", t0 + 10), none).unwrap();
    assert_eq!(
        (c.sub.as_str(), c.scope.clone(), c.exp),
        ("alice", Scope::Control, t0 + 3600)
    );
    assert_eq!(peek(&tok).unwrap(), c);
    // Any machine of the site.
    let any = sign(&claims(&s, "desk", "*", Scope::Read, t0), &s.key).unwrap();
    assert!(verify(&any, &expect(&s, "desk", "fp9", t0), none).is_ok());
    // Wrong engine, machine.
    assert_eq!(
        verify(&tok, &expect(&s, "switcher", "fp1", t0), none),
        Err(TokenError::WrongEngine)
    );
    assert_eq!(
        verify(&tok, &expect(&s, "desk", "fp2", t0), none),
        Err(TokenError::WrongMachine)
    );
    // Another site's key, and a site that isn't this one's.
    let other = site();
    let theirs = sign(
        &claims(&other, "desk", "fp1", Scope::Control, t0),
        &other.key,
    )
    .unwrap();
    assert_eq!(
        verify(&theirs, &expect(&s, "desk", "fp1", t0), none),
        Err(TokenError::Forged)
    );
    let mut c2 = claims(&s, "desk", "fp1", Scope::Control, t0);
    c2.site = other.id.clone();
    let wrong_site = sign(&c2, &s.key).unwrap();
    assert_eq!(
        verify(&wrong_site, &expect(&s, "desk", "fp1", t0), none),
        Err(TokenError::WrongSite)
    );
    // Forged: claims changed after signing (read made control).
    let (_, sig) = tok.rsplit_once('.').unwrap();
    let mut forged_claims = claims(&s, "desk", "fp1", Scope::Control, t0).to_json();
    forged_claims["sub"] = json!("mallory");
    let forged = format!(
        "{PREFIX}{}.{sig}",
        b64url(forged_claims.to_string().as_bytes())
    );
    assert_eq!(
        verify(&forged, &expect(&s, "desk", "fp1", t0), none),
        Err(TokenError::Forged)
    );
    assert_eq!(
        verify("idn1.abc", &expect(&s, "desk", "fp1", t0), none),
        Err(TokenError::Malformed)
    );
    assert_eq!(
        verify("Bearer x", &expect(&s, "desk", "fp1", t0), none),
        Err(TokenError::Malformed)
    );
    // Time: expired, from the future, the skew allowed either way.
    assert_eq!(
        verify(&tok, &expect(&s, "desk", "fp1", t0 + 3600 + SKEW + 1), none),
        Err(TokenError::Expired)
    );
    assert!(verify(&tok, &expect(&s, "desk", "fp1", t0 + 3600 + SKEW), none).is_ok());
    assert_eq!(
        verify(&tok, &expect(&s, "desk", "fp1", t0 - SKEW - 1), none),
        Err(TokenError::NotYet)
    );
    assert!(verify(&tok, &expect(&s, "desk", "fp1", t0 - SKEW), none).is_ok());
    // Not before: issued before the user's, refused; after it, fine.
    assert_eq!(
        verify(
            &tok,
            &expect(&s, "desk", "fp1", t0),
            &opts(&[(not_before_key("alice").as_str(), t0 + 1)])
        ),
        Err(TokenError::Revoked)
    );
    assert!(
        verify(
            &tok,
            &expect(&s, "desk", "fp1", t0),
            &opts(&[(not_before_key("alice").as_str(), t0)])
        )
        .is_ok()
    );
    assert!(
        verify(
            &tok,
            &expect(&s, "desk", "fp1", t0),
            &opts(&[(not_before_key("bob").as_str(), t0 + 1)])
        )
        .is_ok()
    );
}

/// Over 12 hours: refused when made, when signed, and when checked (signed anyway).
#[test]
fn tokens_live_twelve_hours_at_most() {
    let s = site();
    let t0 = 1_763_450_000;
    assert!(Claims::new(&s.id, "a", "", "desk", "*", Scope::Read, t0, MAX_LIFE).is_ok());
    assert!(Claims::new(&s.id, "a", "", "desk", "*", Scope::Read, t0, MAX_LIFE + 1).is_err());
    assert!(Claims::new(&s.id, "a", "", "mixer", "*", Scope::Read, t0, 60).is_err());
    let mut c = claims(&s, "desk", "*", Scope::Read, t0);
    c.exp = t0 + MAX_LIFE + 1;
    assert!(sign(&c, &s.key).is_err());
    // A token signed past the limit by other means is still refused.
    let body = c.to_json().to_string().into_bytes();
    let sig = s.key.sign(&signed_bytes(&body)).unwrap();
    let long = format!("{PREFIX}{}.{}", b64url(&body), b64url(&sig));
    assert_eq!(
        verify(
            &long,
            &Expect {
                ca_public: &s.key.public,
                site: &s.id,
                engine: "desk",
                machine: "x",
                now: t0
            },
            &SiteOptions::default()
        ),
        Err(TokenError::TooLong)
    );
}

/// One token revoked by its id: refused, by `verify` and by `withdrawn` (what a held
/// token is checked with again); another token of the same user still taken; a mark
/// whose value (the token's expiry) has passed stops nothing; a named API key isn't
/// touched by another token's mark.
#[test]
fn a_token_revoked_by_its_id_is_refused_alone() {
    let s = site();
    let t0 = 1_763_450_000;
    let one = claims(&s, "desk", "fp1", Scope::Control, t0);
    let two = claims(&s, "desk", "fp1", Scope::Control, t0);
    assert_ne!(one.jti, two.jti);
    let (t1, t2) = (sign(&one, &s.key).unwrap(), sign(&two, &s.key).unwrap());
    let key = Claims::new_key(&s.id, "ab12", "Deck", "desk", "*", Scope::Control, t0).unwrap();
    let tk = sign(&key, &s.key).unwrap();
    let marked = opts(&[(revoked_key(&one.jti).as_str(), one.exp)]);
    assert_eq!(
        revoked_key(&one.jti).len(),
        REVOKED_PREFIX.len() + 16,
        "a valid option key"
    );
    let at = |now| expect(&s, "desk", "fp1", now);
    assert_eq!(verify(&t1, &at(t0 + 10), &marked), Err(TokenError::Revoked));
    assert!(withdrawn_at(&marked, "fp1", &one, t0 + 10));
    assert!(revoked_at(&marked, "fp1", &one.jti, t0 + 10));
    // The user's other token, and an API key, still taken.
    assert!(verify(&t2, &at(t0 + 10), &marked).is_ok());
    assert!(!withdrawn_at(&marked, "fp1", &two, t0 + 10));
    assert!(verify(&tk, &at(t0 + 10), &marked).is_ok());
    // Within the clock difference past its expiry the mark still holds (as the token
    // is still taken then); past that, it stops nothing.
    assert_eq!(
        verify(&t1, &at(one.exp + SKEW), &marked),
        Err(TokenError::Revoked)
    );
    assert!(!revoked_at(&marked, "fp1", &one.jti, one.exp + SKEW + 1));
    let stale = opts(&[(revoked_key(&two.jti).as_str(), t0 - 1000)]);
    assert!(!revoked_at(&stale, "fp1", &two.jti, t0 + 10));
    assert!(verify(&t2, &at(t0 + 10), &stale).is_ok());
    // A mark whose value can't be read holds (refused rather than taken).
    let mut odd = SiteOptions::default();
    odd.set(
        &super::super::OptionScope::Site,
        &revoked_key(&one.jti),
        "soon",
        "",
    )
    .unwrap();
    assert_eq!(verify(&t1, &at(t0 + 10), &odd), Err(TokenError::Revoked));
    // No id: never marked.
    assert!(!revoked_at(&marked, "fp1", "", t0));
}

#[test]
fn scopes_parse_and_print() {
    for s in [
        "read",
        "control",
        "bus:aux:5",
        "bus:matrix:2",
        "bus:stream",
        "iem:band-1",
        "iem:drums,keys,lead.vox",
    ] {
        assert_eq!(Scope::parse(s).unwrap().as_string(), s);
    }
    assert_eq!(
        Scope::parse("iem:drums,keys"),
        Some(Scope::Iem(vec!["drums".into(), "keys".into()]))
    );
    let most = (0..MAX_IEM_MIXES)
        .map(|i| format!("m{i}"))
        .collect::<Vec<_>>();
    assert!(Scope::parse(&format!("iem:{}", most.join(","))).is_some());
    let over = format!("iem:{},extra", most.join(","));
    for s in [
        "",
        "admin",
        "bus:",
        "iem:",
        "bus:a b",
        "READ",
        "iem:a,,b",
        "iem:a,",
        "iem:a,a",
        over.as_str(),
    ] {
        assert_eq!(Scope::parse(s), None, "{s}");
    }
    assert_eq!(
        not_before_key("Alice Smith").len(),
        NOT_BEFORE_PREFIX.len() + 16
    );
    let mut o = SiteOptions::default();
    o.set(
        &super::super::OptionScope::Site,
        &not_before_key("Alice Smith"),
        "1763450000",
        "",
    )
    .unwrap();
    assert_eq!(not_before(&o, "fp", "Alice Smith"), Some(1_763_450_000));
    assert_eq!(not_before(&o, "fp", "Bob"), None);
}

/// §SM.3.5: a token put together by hand (the label before the claims' bytes, base64url
/// without padding, the claims' names) is taken, and ours has the same form.
#[test]
fn a_token_has_the_spec_s_form() {
    let s = site();
    let json = format!(
        r#"{{"v": 1, "site": "{}", "sub": "alice", "name": "Alice", "aud": {{"engine": "desk", "machine": "*"}}, "scope": "read", "iat": 1763450000, "exp": 1763493200, "jti": "0123456789abcdef"}}"#,
        s.id
    );
    let url = |b: &[u8]| {
        let b = idn_common::text::base64(b);
        b.replace('+', "-").replace('/', "_").replace('=', "")
    };
    let sig = s
        .key
        .sign(format!("IDN token v1{json}").as_bytes())
        .unwrap();
    let token = format!("idn1.{}.{}", url(json.as_bytes()), url(&sig));
    let none = &SiteOptions::default();
    let c = verify(&token, &expect(&s, "desk", "fp1", 1_763_450_100), none).unwrap();
    assert_eq!(
        (c.sub.as_str(), c.name.as_str(), c.scope, c.iat, c.exp),
        ("alice", "Alice", Scope::Read, 1_763_450_000, 1_763_493_200)
    );
    assert_eq!(c.jti, "0123456789abcdef");
    // Signed without the label: another use of the same key.
    let bare = s.key.sign(json.as_bytes()).unwrap();
    let token = format!("idn1.{}.{}", url(json.as_bytes()), url(&bare));
    assert_eq!(
        verify(&token, &expect(&s, "desk", "fp1", 1_763_450_100), none).unwrap_err(),
        TokenError::Forged
    );
    // Ours, taken apart by hand.
    let ours = sign(
        &claims(&s, "desk", "*", Scope::Control, 1_763_450_000),
        &s.key,
    )
    .unwrap();
    let parts: Vec<&str> = ours.split('.').collect();
    assert_eq!((parts.len(), parts[0]), (3, "idn1"));
    let back = |t: &str| {
        let mut t = t.replace('-', "+").replace('_', "/");
        while !t.len().is_multiple_of(4) {
            t.push('=');
        }
        idn_common::text::unbase64(t).unwrap()
    };
    let (body, sig) = (back(parts[1]), back(parts[2]));
    let signed = [&b"IDN token v1"[..], &body].concat();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, s.key.public)
        .verify(&signed, &sig)
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["v"], 1);
    assert_eq!(v["site"], s.id.as_str());
    assert_eq!(v["aud"], json!({"engine": "desk", "machine": "*"}));
    assert_eq!(v["scope"], "control");
    assert_eq!(v["iat"], 1_763_450_000u64);
    assert_eq!(v["exp"], 1_763_453_600u64);
}
