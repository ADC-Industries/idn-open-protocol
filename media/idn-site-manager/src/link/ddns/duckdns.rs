//! DuckDNS's update (its own `update?domains=…&token=…` address).

use super::{AGENT, Outcome, TIMEOUT, enc, snippet};
use std::net::{Ipv4Addr, Ipv6Addr};

/// DuckDNS's names: the part before `.duckdns.org`.
fn duck_names(hosts: &[String]) -> String {
    hosts
        .iter()
        .map(|h| h.trim_end_matches(".duckdns.org"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A DuckDNS update's address (holds the token: never logged).
fn duckdns_query(
    url: &str,
    hosts: &[String],
    token: &str,
    ip: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
) -> String {
    let mut q = format!(
        "{url}?domains={}&token={}&ip={}",
        enc(&duck_names(hosts)),
        enc(token),
        ip.map(|i| i.to_string()).unwrap_or_default()
    );
    if let (Some(_), Some(v6)) = (ip, v6) {
        q.push_str(&format!("&ipv6={}", enc(&v6.to_string())));
    }
    q
}

fn duckdns_answer(status: u16, body: &[u8]) -> Outcome {
    let t = String::from_utf8_lossy(body);
    let t = t.trim();
    if !(200..300).contains(&status) {
        Outcome::Fail(format!("HTTP {status}"))
    } else if t.starts_with("OK") {
        Outcome::Done
    } else if t.starts_with("KO") {
        Outcome::Stop("DuckDNS answered KO (a wrong token or name)".into())
    } else {
        Outcome::Fail(format!("DuckDNS answered \"{}\"", snippet(t.as_bytes())))
    }
}

pub(super) fn duckdns_update(
    url: &str,
    token: &str,
    hosts: &[String],
    ip: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
) -> Outcome {
    let headers = vec![("User-Agent".to_owned(), AGENT.to_owned())];
    match idn_web::httpc::request(
        "GET",
        &duckdns_query(url, hosts, token, ip, v6),
        &headers,
        None,
        false,
        TIMEOUT,
    ) {
        Ok((status, body)) => duckdns_answer(status, &body),
        // (The error may name the address, and the address holds the token.)
        Err(e) => Outcome::Fail(format!("DuckDNS unreachable ({:?})", e.kind())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duckdns_requests_and_answers() {
        let hosts = vec!["a.duckdns.org".to_owned(), "b.duckdns.org".to_owned()];
        assert_eq!(
            duckdns_query("https://www.duckdns.org/update", &hosts, "t k", None, None),
            "https://www.duckdns.org/update?domains=a%2Cb&token=t%20k&ip="
        );
        assert_eq!(duckdns_answer(200, b"OK"), Outcome::Done);
        assert!(matches!(duckdns_answer(200, b"KO"), Outcome::Stop(_)));
        assert!(matches!(duckdns_answer(500, b"OK"), Outcome::Fail(_)));
    }

    #[test]
    fn ipv6_goes_beside_ipv4() {
        let ip = Ipv4Addr::new(198, 51, 100, 7);
        let v6: Ipv6Addr = "2a01:4f8::1".parse().unwrap();
        let duck = vec!["a.duckdns.org".to_owned()];
        assert_eq!(
            duckdns_query("https://x/update", &duck, "t", Some(ip), Some(v6)),
            "https://x/update?domains=a&token=t&ip=198.51.100.7&ipv6=2a01%3A4f8%3A%3A1"
        );
    }
}
