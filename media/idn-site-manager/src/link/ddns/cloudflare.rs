//! Cloudflare's API: the zone found from the name, the `A` (and `AAAA`) record changed,
//! made or left as it is.

use super::{AGENT, Outcome, TIMEOUT, enc, snippet};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};

/// A Cloudflare call's `result`; an error with Cloudflare's message, `PermissionDenied`
/// for a refused token.
fn cf_call(
    api: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> io::Result<serde_json::Value> {
    let mut headers = vec![
        ("Authorization".to_owned(), format!("Bearer {token}")),
        ("User-Agent".to_owned(), AGENT.to_owned()),
    ];
    let body = body.map(|b| b.to_string());
    if body.is_some() {
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
    let (status, b) = idn_web::httpc::request(
        method,
        &format!("{api}{path}"),
        &headers,
        body.as_deref().map(str::as_bytes),
        false,
        TIMEOUT,
    )?;
    let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null);
    if v["success"].as_bool() == Some(true) {
        return Ok(v["result"].clone());
    }
    let msg = v["errors"][0]["message"]
        .as_str()
        .map(|m| snippet(m.as_bytes()))
        .unwrap_or_else(|| format!("HTTP {status}"));
    if status == 401 || status == 403 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Cloudflare refused the token: {msg}"),
        ));
    }
    Err(idn_common::code::Code::OutsideFailed.io(format_args!("Cloudflare: {msg}")))
}

/// The suffixes of `host` a zone may be, longest first (two labels at least).
fn zone_candidates(host: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = host;
    while rest.split('.').count() >= 2 {
        out.push(rest);
        match rest.split_once('.') {
            Some((_, r)) => rest = r,
            None => break,
        }
    }
    out
}

/// `host`'s `A` record at `ip` (and its `AAAA` at `v6`) through Cloudflare's API.
fn cloudflare_one(
    api: &str,
    token: &str,
    host: &str,
    ip: Ipv4Addr,
    v6: Option<Ipv6Addr>,
) -> io::Result<Outcome> {
    let mut zone = None;
    for z in zone_candidates(host) {
        let r = cf_call(api, token, "GET", &format!("/zones?name={}", enc(z)), None)?;
        if let Some(id) = r[0]["id"].as_str() {
            zone = Some(id.to_owned());
            break;
        }
    }
    let Some(zone) = zone else {
        return Ok(Outcome::Stop(format!(
            "no Cloudflare zone for {host} that the token can see"
        )));
    };
    let recs = cf_call(
        api,
        token,
        "GET",
        &format!("/zones/{}/dns_records?name={}", enc(&zone), enc(host)),
        None,
    )?;
    let recs = recs.as_array().cloned().unwrap_or_default();
    if recs.iter().any(|r| r["type"] == "CNAME") {
        return Ok(Outcome::Stop(format!(
            "{host} is a CNAME on Cloudflare (a tunnel's name?): not changed"
        )));
    }
    cf_record(api, token, &zone, host, &recs, "A", &ip.to_string())?;
    if let Some(v6) = v6 {
        cf_record(api, token, &zone, host, &recs, "AAAA", &v6.to_string())?;
    }
    Ok(Outcome::Done)
}

/// `host`'s record of type `kind` (of `recs`, the name's records) set to `want`: changed
/// when it differs (its proxied setting as it was), made when there is none. Of several
/// (round robin), one is kept (the one already right, else the first) and the others are
/// deleted: a stale one left beside it would send machines to the old address, and
/// Cloudflare refuses two records alike.
fn cf_record(
    api: &str,
    token: &str,
    zone: &str,
    host: &str,
    recs: &[serde_json::Value],
    kind: &str,
    want: &str,
) -> io::Result<()> {
    let of_kind: Vec<&serde_json::Value> = recs.iter().filter(|r| r["type"] == kind).collect();
    let keep = of_kind
        .iter()
        .position(|r| r["content"].as_str() == Some(want))
        .or((!of_kind.is_empty()).then_some(0));
    for (i, r) in of_kind.iter().enumerate() {
        if Some(i) == keep {
            continue;
        }
        let id = r["id"].as_str().unwrap_or("");
        if id.is_empty() {
            continue;
        }
        cf_call(
            api,
            token,
            "DELETE",
            &format!("/zones/{}/dns_records/{}", enc(zone), enc(id)),
            None,
        )?;
    }
    match keep.map(|i| of_kind[i]) {
        Some(r) if r["content"].as_str() == Some(want) => {}
        Some(r) => {
            let id = r["id"].as_str().unwrap_or("");
            cf_call(
                api,
                token,
                "PATCH",
                &format!("/zones/{}/dns_records/{}", enc(zone), enc(id)),
                Some(&serde_json::json!({ "content": want })),
            )?;
        }
        None => {
            cf_call(
                api,
                token,
                "POST",
                &format!("/zones/{}/dns_records", enc(zone)),
                Some(&serde_json::json!({
                    "type": kind, "name": host, "content": want, "ttl": 1, "proxied": false,
                })),
            )?;
        }
    }
    Ok(())
}

pub(super) fn cloudflare_update(
    api: &str,
    token: &str,
    hosts: &[String],
    ip: Ipv4Addr,
    v6: Option<Ipv6Addr>,
) -> Outcome {
    let mut out = Outcome::Done;
    for h in hosts {
        let o = match cloudflare_one(api, token, h, ip, v6) {
            Ok(o) => o,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Outcome::Stop(e.to_string()),
            Err(e) => Outcome::Fail(e.to_string()),
        };
        out = out.worse(o);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::ddns::tests::stand_in;

    #[test]
    fn zones_are_tried_longest_first() {
        assert_eq!(
            zone_candidates("idn.site.example.org"),
            ["idn.site.example.org", "site.example.org", "example.org"]
        );
        assert_eq!(zone_candidates("example.org"), ["example.org"]);
    }

    #[test]
    fn cloudflare_updates_an_existing_record_and_makes_a_missing_one() {
        let ip = Ipv4Addr::new(198, 51, 100, 5);
        let ok = |r: serde_json::Value| {
            (
                200,
                serde_json::json!({"success": true, "result": r}).to_string(),
            )
        };
        // idn.example.org: no zone of its own, example.org is; its A record is old.
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([])),
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([{"id": "r1", "type": "A", "content": "198.51.100.1"}])),
            ok(serde_json::json!({})),
        ]);
        assert_eq!(
            cloudflare_update(&base, "tk", &["idn.example.org".to_owned()], ip, None),
            Outcome::Done
        );
        let got = h.join().unwrap();
        assert!(
            got[0].starts_with("GET /zones?name=idn.example.org "),
            "{got:?}"
        );
        assert!(
            got[1].starts_with("GET /zones?name=example.org "),
            "{got:?}"
        );
        assert!(
            got[2].starts_with("GET /zones/z1/dns_records?name=idn.example.org "),
            "{got:?}"
        );
        assert!(
            got[3].starts_with("PATCH /zones/z1/dns_records/r1 "),
            "{got:?}"
        );
        assert!(got.iter().all(|g| g.contains("[Bearer tk]")), "{got:?}");
        assert!(got[3].contains("198.51.100.5"), "{got:?}");
        // No record: one made, not proxied.
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([])),
            ok(serde_json::json!({})),
        ]);
        assert_eq!(
            cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, None),
            Outcome::Done
        );
        let got = h.join().unwrap();
        assert!(got[2].starts_with("POST /zones/z1/dns_records "), "{got:?}");
        assert!(got[2].contains("\"proxied\":false"), "{got:?}");
        // Already right: nothing changed.
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([{"id": "r1", "type": "A", "content": "198.51.100.5"}])),
        ]);
        assert_eq!(
            cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, None),
            Outcome::Done
        );
        assert_eq!(h.join().unwrap().len(), 2);
    }

    #[test]
    fn cloudflare_stops_on_a_cname_or_a_refused_token() {
        let ip = Ipv4Addr::new(198, 51, 100, 5);
        let ok = |r: serde_json::Value| {
            (
                200,
                serde_json::json!({"success": true, "result": r}).to_string(),
            )
        };
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([{"id": "r1", "type": "CNAME", "content": "x.cfargotunnel.com"}])),
        ]);
        assert!(
            matches!(cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, None), Outcome::Stop(m) if m.contains("CNAME"))
        );
        h.join().unwrap();
        let (base, h) = stand_in(vec![(
            403,
            serde_json::json!({"success": false, "errors": [{"message": "Invalid API Token"}]})
                .to_string(),
        )]);
        assert!(
            matches!(cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, None), Outcome::Stop(m) if m.contains("Invalid API Token"))
        );
        h.join().unwrap();
        let (base, h) = stand_in(vec![ok(serde_json::json!([])), ok(serde_json::json!([]))]);
        assert!(
            matches!(cloudflare_update(&base, "tk", &["idn.example.org".to_owned()], ip, None), Outcome::Stop(m) if m.contains("no Cloudflare zone"))
        );
        h.join().unwrap();
    }

    #[test]
    fn cloudflare_leaves_one_record_of_several() {
        let ip = Ipv4Addr::new(198, 51, 100, 5);
        let ok = |r: serde_json::Value| {
            (
                200,
                serde_json::json!({"success": true, "result": r}).to_string(),
            )
        };
        // Two stale A records (round robin): the first changed, the second deleted.
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([
                {"id": "r1", "type": "A", "content": "198.51.100.1"},
                {"id": "r2", "type": "A", "content": "198.51.100.2"},
            ])),
            ok(serde_json::json!({"id": "r2"})),
            ok(serde_json::json!({})),
        ]);
        assert_eq!(
            cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, None),
            Outcome::Done
        );
        let got = h.join().unwrap();
        assert!(
            got[2].starts_with("DELETE /zones/z1/dns_records/r2 "),
            "{got:?}"
        );
        assert!(
            got[3].starts_with("PATCH /zones/z1/dns_records/r1 "),
            "{got:?}"
        );
        // One right, one stale: the stale one deleted, nothing changed.
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([
                {"id": "r1", "type": "A", "content": "198.51.100.1"},
                {"id": "r2", "type": "A", "content": "198.51.100.5"},
            ])),
            ok(serde_json::json!({"id": "r1"})),
        ]);
        assert_eq!(
            cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, None),
            Outcome::Done
        );
        let got = h.join().unwrap();
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(
            got[2].starts_with("DELETE /zones/z1/dns_records/r1 "),
            "{got:?}"
        );
    }

    #[test]
    fn cloudflare_keeps_the_aaaa_record_too() {
        let ip = Ipv4Addr::new(198, 51, 100, 5);
        let v6: Ipv6Addr = "2a01:4f8::5".parse().unwrap();
        let ok = |r: serde_json::Value| {
            (
                200,
                serde_json::json!({"success": true, "result": r}).to_string(),
            )
        };
        let (base, h) = stand_in(vec![
            ok(serde_json::json!([{"id": "z1"}])),
            ok(serde_json::json!([{"id": "r1", "type": "A", "content": "198.51.100.5"}])),
            ok(serde_json::json!({})),
        ]);
        assert_eq!(
            cloudflare_update(&base, "tk", &["example.org".to_owned()], ip, Some(v6)),
            Outcome::Done
        );
        let got = h.join().unwrap();
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[2].starts_with("POST /zones/z1/dns_records "), "{got:?}");
        assert!(
            got[2].contains("\"type\":\"AAAA\"") && got[2].contains("2a01:4f8::5"),
            "{got:?}"
        );
    }
}
