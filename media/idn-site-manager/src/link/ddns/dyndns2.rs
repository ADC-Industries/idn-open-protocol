//! A dyndns2 service's update (the `/nic/update` protocol most DDNS providers speak).

use super::{AGENT, Outcome, TIMEOUT, bad, enc, snippet};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// A provider's "try later" (dyndns2 `911`, `dnserr`).
const PROVIDER_WAIT: Duration = Duration::from_secs(1800);

/// A dyndns2 server setting as its update address: `https://` when none is given (only
/// `https` is taken: the password goes with every request), `/nic/update` when no path
/// is.
pub(super) fn dyndns2_url(server: &str) -> io::Result<String> {
    let s = server.trim().trim_end_matches('/');
    let rest = match s.split_once("://") {
        Some(("https", rest)) => rest,
        Some((scheme, _)) => {
            return Err(bad(format!(
                "IDN_DDNS_SERVER: {s}: https only ({scheme} would send the password in the clear)"
            )));
        }
        None => s,
    };
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() || rest.contains(['?', '#', ' ']) {
        return Err(bad(format!(
            "IDN_DDNS_SERVER: {s}: a host or an https address"
        )));
    }
    Ok(if rest.contains('/') {
        format!("https://{rest}")
    } else {
        format!("https://{rest}/nic/update")
    })
}

/// A dyndns2 update's address.
/// (`v6` only beside `ip`: without an IPv4 address the provider's own view is used.)
fn dyndns2_query(
    url: &str,
    hosts: &[String],
    ip: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
) -> String {
    let mut q = format!("{url}?hostname={}", enc(&hosts.join(",")));
    if let Some(ip) = ip {
        q.push_str(&format!("&myip={ip}"));
        if let Some(v6) = v6 {
            q.push_str(&format!("%2C{v6}"));
        }
    }
    q
}

/// A dyndns2 answer read: a line per name, the worst counts. Its words count only in an answer
/// that says it worked (2xx): an error page is no answer to the update, and one whose line
/// began with such a word stopped the updater for good.
fn dyndns2_answer(status: u16, body: &[u8]) -> Outcome {
    if status == 401 || status == 403 {
        return Outcome::Stop("the provider refused the user or password (badauth)".into());
    }
    if !(200..300).contains(&status) {
        return Outcome::Fail(format!("HTTP {status}"));
    }
    let text = String::from_utf8_lossy(body);
    let mut out: Option<Outcome> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let code = line.split_whitespace().next().unwrap_or("");
        let o = match code {
            "good" | "nochg" => Outcome::Done,
            "badauth" | "nohost" | "notfqdn" | "abuse" | "badagent" | "!donator" | "!yours"
            | "!active" | "badsys" | "numhost" => {
                Outcome::Stop(format!("the provider answered {code}"))
            }
            "911" | "dnserr" => {
                Outcome::Wait(PROVIDER_WAIT, format!("the provider answered {code}"))
            }
            _ => Outcome::Fail(format!(
                "the provider answered \"{}\"",
                snippet(line.as_bytes())
            )),
        };
        out = Some(match out {
            Some(p) => p.worse(o),
            None => o,
        });
    }
    out.unwrap_or_else(|| Outcome::Fail("an empty answer".into()))
}

/// One dyndns2 update.
pub(super) fn dyndns2_update(
    url: &str,
    user: &str,
    token: &str,
    hosts: &[String],
    ip: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
) -> Outcome {
    let auth = idn_common::text::base64(format!("{user}:{token}").as_bytes());
    let headers = vec![
        ("Authorization".to_owned(), format!("Basic {auth}")),
        ("User-Agent".to_owned(), AGENT.to_owned()),
    ];
    match idn_web::httpc::request(
        "GET",
        &dyndns2_query(url, hosts, ip, v6),
        &headers,
        None,
        false,
        TIMEOUT,
    ) {
        Ok((status, body)) => dyndns2_answer(status, &body),
        Err(e) => Outcome::Fail(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::ddns::tests::stand_in;

    #[test]
    fn dyndns2_requests_and_answers() {
        let hosts = vec!["a.example.org".to_owned(), "b.example.org".to_owned()];
        assert_eq!(
            dyndns2_query(
                "https://d/nic/update",
                &hosts,
                Some(Ipv4Addr::new(198, 51, 100, 7)),
                None
            ),
            "https://d/nic/update?hostname=a.example.org%2Cb.example.org&myip=198.51.100.7"
        );
        assert_eq!(
            dyndns2_query("https://d/u", &hosts[..1], None, None),
            "https://d/u?hostname=a.example.org"
        );
        assert_eq!(
            dyndns2_answer(200, b"good 1.2.3.4\nnochg 1.2.3.4\n"),
            Outcome::Done
        );
        assert!(matches!(
            dyndns2_answer(200, b"good 1.2.3.4\nnohost"),
            Outcome::Stop(_)
        ));
        assert!(matches!(dyndns2_answer(200, b"badauth"), Outcome::Stop(_)));
        assert!(matches!(dyndns2_answer(401, b""), Outcome::Stop(_)));
        assert!(matches!(dyndns2_answer(200, b"911"), Outcome::Wait(d, _) if d == PROVIDER_WAIT));
        assert!(matches!(dyndns2_answer(200, b"<html>"), Outcome::Fail(_)));
        assert!(matches!(dyndns2_answer(200, b""), Outcome::Fail(_)));
        assert!(matches!(dyndns2_answer(502, b"good"), Outcome::Fail(_)));
        for page in [&b"abuse"[..], b"911", b"badauth"] {
            assert!(matches!(dyndns2_answer(500, page), Outcome::Fail(_)));
        }
    }

    #[test]
    fn ipv6_goes_beside_ipv4() {
        let ip = Ipv4Addr::new(198, 51, 100, 7);
        let v6: Ipv6Addr = "2a01:4f8::1".parse().unwrap();
        let hosts = vec!["a.example.org".to_owned()];
        assert_eq!(
            dyndns2_query("https://d/u", &hosts, Some(ip), Some(v6)),
            "https://d/u?hostname=a.example.org&myip=198.51.100.7%2C2a01:4f8::1"
        );
        assert_eq!(
            dyndns2_query("https://d/u", &hosts, None, Some(v6)),
            "https://d/u?hostname=a.example.org"
        );
    }

    #[test]
    fn dyndns2_over_http() {
        let (base, h) = stand_in(vec![(200, "good 198.51.100.4".into())]);
        let o = dyndns2_update(
            &format!("{base}/nic/update"),
            "me",
            "pw",
            &["a.example.org".to_owned()],
            Some(Ipv4Addr::new(198, 51, 100, 4)),
            None,
        );
        assert_eq!(o, Outcome::Done);
        let got = h.join().unwrap();
        assert!(
            got[0].starts_with("GET /nic/update?hostname=a.example.org&myip=198.51.100.4 "),
            "{got:?}"
        );
        assert!(
            got[0].contains(&format!("[Basic {}]", idn_common::text::base64(b"me:pw"))),
            "{got:?}"
        );
    }

    /// The `User-Agent` sent is IDN's alone (one header: two made providers answer
    /// `badagent`).
    #[test]
    fn one_user_agent_is_sent() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 4096];
            let n = c.read(&mut b).unwrap_or(0);
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ngood");
            String::from_utf8_lossy(&b[..n]).to_ascii_lowercase()
        });
        let o = dyndns2_update(
            &format!("{base}/nic/update"),
            "me",
            "pw",
            &["a.example.org".to_owned()],
            None,
            None,
        );
        assert_eq!(o, Outcome::Done);
        let req = h.join().unwrap();
        assert_eq!(req.matches("user-agent:").count(), 1, "{req}");
        assert!(
            req.contains(&format!("user-agent: {}", AGENT.to_ascii_lowercase())),
            "{req}"
        );
    }
}
