//! The Site Manager's own DDNS updater (idn-site-manager.md §SM.17): keeps DNS names on
//! the site's public IPv4 address (as a STUN server sees it), by dyndns2, Cloudflare's
//! API or DuckDNS, so machines taken off site reach it by name (idn-link.md §L.4.5).

use idn_common::sync::LockOk as _;
use serde::{Deserialize, Serialize};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Cloudflare's API.
pub const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";
/// DuckDNS's update address.
pub const DUCKDNS: &str = "https://www.duckdns.org/update";
/// What it keeps in the Site Manager's folder: the address last sent, when, and a salted
/// fingerprint of the provider settings it was sent with.
pub const STATE_FILE: &str = "ddns.json";
/// `IDN_DDNS_CHECK_S`'s default, and its bounds.
pub const CHECK_DEFAULT: Duration = Duration::from_secs(300);
const CHECK_MIN: u64 = 60;
const CHECK_MAX: u64 = 86_400;
/// After a failure: the first wait, doubling to the last.
const RETRY_FIRST: Duration = Duration::from_secs(300);
const RETRY_MAX: Duration = Duration::from_secs(3600);
/// A provider's "try later" (dyndns2 `911`, `dnserr`).
const PROVIDER_WAIT: Duration = Duration::from_secs(1800);
/// With no address known (no STUN answer): sent again this often.
const NO_ADDRESS_EVERY_MS: i64 = 24 * 3600 * 1000;
/// A name whose DNS answer is wrong while the address is unchanged: sent again at most
/// this often (a split-horizon DNS can answer with something else for good).
const DNS_FORCE_EVERY_MS: i64 = 24 * 3600 * 1000;
/// Each request's wait.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The `User-Agent` dyndns2 asks clients to send.
const AGENT: &str = concat!("IDN-Site-Manager/", env!("CARGO_PKG_VERSION"));

/// Who keeps the names.
#[derive(Clone, PartialEq, Eq)]
pub enum Provider {
    /// A dyndns2 service: its update address (`https://host/nic/update`) and user.
    Dyndns2 { url: String, user: String },
    /// Cloudflare's API (its base address).
    Cloudflare { api: String },
    /// DuckDNS (its update address).
    DuckDns { url: String },
}

impl Provider {
    /// Its name in settings and the status.
    pub fn name(&self) -> &'static str {
        match self {
            Provider::Dyndns2 { .. } => "dyndns2",
            Provider::Cloudflare { .. } => "cloudflare",
            Provider::DuckDns { .. } => "duckdns",
        }
    }
}

/// The updater's settings (`IDN_DDNS…`).
#[derive(Clone)]
pub struct Settings {
    pub provider: Provider,
    /// The names kept current.
    pub hosts: Vec<String>,
    /// dyndns2's password, Cloudflare's API token or DuckDNS's token: never logged.
    pub token: String,
    /// How often the address and the names are checked.
    pub check: Duration,
    /// The names' IPv6 (`AAAA`) kept too (`IDN_DDNS_IPV6`).
    pub ipv6: bool,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("provider", &self.provider.name())
            .field("hosts", &self.hosts)
            .field("token", &"…")
            .field("check", &self.check)
            .field("ipv6", &self.ipv6)
            .finish()
    }
}

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_input(m.to_string())
}

impl Settings {
    /// From `IDN_DDNS`, `IDN_DDNS_HOST`, `IDN_DDNS_SERVER`, `IDN_DDNS_USER`,
    /// `IDN_DDNS_TOKEN`, `IDN_DDNS_CHECK_S` and `IDN_DDNS_IPV6`; `None` when `IDN_DDNS` is
    /// unset or off.
    pub fn from_env() -> io::Result<Option<Settings>> {
        use idn_common::switches::value;
        let s = Settings::parse(
            value("IDN_DDNS").as_deref(),
            value("IDN_DDNS_HOST").as_deref(),
            value("IDN_DDNS_SERVER").as_deref(),
            value("IDN_DDNS_USER").as_deref(),
            value("IDN_DDNS_TOKEN").as_deref(),
            value("IDN_DDNS_CHECK_S").as_deref(),
        )?;
        Ok(s.map(|mut s| {
            s.ipv6 = idn_common::switches::on("IDN_DDNS_IPV6");
            s
        }))
    }

    pub(crate) fn parse(
        kind: Option<&str>,
        hosts: Option<&str>,
        server: Option<&str>,
        user: Option<&str>,
        token: Option<&str>,
        check: Option<&str>,
    ) -> io::Result<Option<Settings>> {
        let Some(kind) = kind.map(str::trim).filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        if idn_common::switches::says_off(kind) {
            return Ok(None);
        }
        let kind = kind.to_ascii_lowercase();
        let token = token.map(str::trim).unwrap_or("").to_owned();
        if token.is_empty() {
            return Err(bad(format!("IDN_DDNS={kind}: IDN_DDNS_TOKEN isn't set")));
        }
        let duck = kind == "duckdns";
        let hosts: Vec<String> = hosts
            .unwrap_or("")
            .split(',')
            .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .map(|h| {
                if duck && !h.contains('.') {
                    format!("{h}.duckdns.org")
                } else {
                    h
                }
            })
            .collect();
        if hosts.is_empty() {
            return Err(bad(format!("IDN_DDNS={kind}: IDN_DDNS_HOST isn't set")));
        }
        if let Some(h) = hosts.iter().find(|h| !dns_name(h)) {
            return Err(bad(format!("IDN_DDNS_HOST: {h}: not a DNS name")));
        }
        let provider = match kind.as_str() {
            "dyndns2" => {
                let server = server.map(str::trim).unwrap_or("");
                if server.is_empty() {
                    return Err(bad("IDN_DDNS=dyndns2: IDN_DDNS_SERVER isn't set"));
                }
                Provider::Dyndns2 {
                    url: dyndns2_url(server)?,
                    user: user.map(str::trim).unwrap_or("").to_owned(),
                }
            }
            "cloudflare" => Provider::Cloudflare {
                api: CLOUDFLARE_API.to_owned(),
            },
            "duckdns" => {
                if let Some(h) = hosts.iter().find(|h| !h.ends_with(".duckdns.org")) {
                    return Err(bad(format!("IDN_DDNS_HOST: {h}: not a duckdns.org name")));
                }
                Provider::DuckDns {
                    url: DUCKDNS.to_owned(),
                }
            }
            other => {
                return Err(bad(format!(
                    "IDN_DDNS: {other}: dyndns2, cloudflare, duckdns or off"
                )));
            }
        };
        let check = match check.map(str::trim).filter(|c| !c.is_empty()) {
            None => CHECK_DEFAULT,
            Some(c) => match c.parse::<u64>() {
                Ok(n) if (CHECK_MIN..=CHECK_MAX).contains(&n) => Duration::from_secs(n),
                _ => {
                    return Err(bad(format!(
                        "IDN_DDNS_CHECK_S: {c}: seconds, {CHECK_MIN}-{CHECK_MAX}"
                    )));
                }
            },
        };
        Ok(Some(Settings {
            provider,
            hosts,
            token,
            check,
            ipv6: false,
        }))
    }
}

/// A DNS name: dot-separated labels of letters, digits and `-` (not first or last),
/// each 1-63 long, 253 at most, two labels at least.
fn dns_name(h: &str) -> bool {
    h.len() <= 253
        && h.split('.').count() >= 2
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// A dyndns2 server setting as its update address: `https://` when none is given (only
/// `https` is taken: the password goes with every request), `/nic/update` when no path
/// is.
fn dyndns2_url(server: &str) -> io::Result<String> {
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

/// `s` for a query string: unreserved characters as they are, the rest `%XX`.
fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// An address worth putting in public DNS: not private, carrier-grade NAT, loopback,
/// link-local, documentation, broadcast, multicast or unspecified.
pub fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || (a == 100 && (64..128).contains(&b))
        || a == 0
        || a >= 240)
}

/// A global IPv6 address (`2000::/3`), not documentation (`2001:db8::/32`).
pub fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && s[1] == 0x0db8)
}

/// What an update came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The names hold the address.
    Done,
    /// Wrong settings (refused credentials, an unknown name): no more tries until the
    /// Site Manager starts again.
    Stop(String),
    /// The provider asked for a wait.
    Wait(Duration, String),
    /// Failed (unreachable, an answer not understood): tried again later.
    Fail(String),
}

impl Outcome {
    fn rank(&self) -> u8 {
        match self {
            Outcome::Done => 0,
            Outcome::Fail(_) => 1,
            Outcome::Wait(..) => 2,
            Outcome::Stop(_) => 3,
        }
    }

    /// The worse of two.
    fn worse(self, o: Outcome) -> Outcome {
        if o.rank() > self.rank() { o } else { self }
    }
}

/// A short, printable piece of a provider's answer for a message.
fn snippet(b: &[u8]) -> String {
    let t: String = String::from_utf8_lossy(b)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(80)
        .collect();
    t.trim().to_owned()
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

/// A dyndns2 answer read: a line per name, the worst counts.
fn dyndns2_answer(status: u16, body: &[u8]) -> Outcome {
    if status == 401 || status == 403 {
        return Outcome::Stop("the provider refused the user or password (badauth)".into());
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
    match out {
        Some(o) if (200..300).contains(&status) || o.rank() >= 2 => o,
        _ if !(200..300).contains(&status) => Outcome::Fail(format!("HTTP {status}")),
        Some(o) => o,
        None => Outcome::Fail("an empty answer".into()),
    }
}

/// One dyndns2 update.
fn dyndns2_update(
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
    match idn_open_protocol::web::httpc::request(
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

fn duckdns_update(
    url: &str,
    token: &str,
    hosts: &[String],
    ip: Option<Ipv4Addr>,
    v6: Option<Ipv6Addr>,
) -> Outcome {
    let headers = vec![("User-Agent".to_owned(), AGENT.to_owned())];
    match idn_open_protocol::web::httpc::request(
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
    let (status, b) = idn_open_protocol::web::httpc::request(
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
    Err(io::Error::other(format!("Cloudflare: {msg}")))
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

fn cloudflare_update(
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

/// One update of every name to `ip` and `v6` (`ip` `None`: the provider takes the
/// request's own address, and IPv6 waits; Cloudflare needs one).
pub(crate) fn update(s: &Settings, ip: Option<Ipv4Addr>, v6: Option<Ipv6Addr>) -> Outcome {
    match (&s.provider, ip) {
        (Provider::Dyndns2 { url, user }, _) => {
            dyndns2_update(url, user, &s.token, &s.hosts, ip, v6)
        }
        (Provider::DuckDns { url }, _) => duckdns_update(url, &s.token, &s.hosts, ip, v6),
        (Provider::Cloudflare { api }, Some(ip)) => {
            cloudflare_update(api, &s.token, &s.hosts, ip, v6)
        }
        (Provider::Cloudflare { .. }, None) => Outcome::Fail(
            "the public address isn't known yet (no STUN answer): Cloudflare needs it".into(),
        ),
    }
}

/// The updater's state for the API (`GET /api/reach`, `ddns`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub provider: String,
    pub hosts: Vec<String>,
    /// The address last sent (`None`: none yet, or sent without one).
    pub address: Option<String>,
    /// The IPv6 address last sent (`IDN_DDNS_IPV6`).
    pub address_v6: Option<String>,
    /// When the names were last updated or found right.
    pub updated_ms: Option<i64>,
    /// When it last checked.
    pub checked_ms: Option<i64>,
    /// Why the last try failed, or why it stopped.
    pub error: Option<String>,
}

/// `ddns.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Saved {
    provider: String,
    hosts: Vec<String>,
    address: Option<Ipv4Addr>,
    #[serde(default)]
    address_v6: Option<Ipv6Addr>,
    updated_ms: i64,
    /// A fingerprint of the rest of the settings (the provider's address, the user, the
    /// token: [`settings_print`] with `salt`), so a new account or server sends an update;
    /// never the token itself.
    #[serde(default)]
    salt: String,
    #[serde(default)]
    settings: String,
}

/// The settings' fingerprint, salted (a weak dyndns2 password isn't found again from
/// it): SHA-256 over the provider's address, its user and the token.
fn settings_print(s: &Settings, salt: &str) -> String {
    let (at, user) = match &s.provider {
        Provider::Dyndns2 { url, user } => (url.as_str(), user.as_str()),
        Provider::Cloudflare { api } => (api.as_str(), ""),
        Provider::DuckDns { url } => (url.as_str(), ""),
    };
    let mut b = Vec::new();
    for part in [
        "idn-ddns-settings/1",
        salt,
        s.provider.name(),
        at,
        user,
        s.token.as_str(),
    ] {
        b.extend_from_slice(part.as_bytes());
        b.push(0);
    }
    idn_open_protocol::hash::sha256_hex(&b)
}

/// When an update is due.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    /// The address last sent.
    last: Option<Ipv4Addr>,
    /// The IPv6 address last sent.
    last_v6: Option<Ipv6Addr>,
    /// When (0: never).
    last_ms: i64,
    /// Checks in a row whose DNS answer lacked the address.
    stale: u32,
}

impl Rules {
    /// Due now, with the public addresses `ip` and `v6` (if known) and the names' public
    /// DNS answers `dns` and `dns6` (`None`: none could be had, no evidence).
    pub(crate) fn due(
        &mut self,
        now_ms: i64,
        ip: Option<Ipv4Addr>,
        v6: Option<Ipv6Addr>,
        dns: Option<&[Ipv4Addr]>,
        dns6: Option<&[Ipv6Addr]>,
    ) -> bool {
        match ip {
            Some(ip) => {
                if self.last != Some(ip)
                    || self.last_ms == 0
                    || (v6.is_some() && self.last_v6 != v6)
                {
                    return true;
                }
                let wrong4 = dns.map(|d| !d.contains(&ip));
                let wrong6 = match (v6, dns6) {
                    (Some(v6), Some(d)) => Some(!d.contains(&v6)),
                    _ => None,
                };
                match (wrong4, wrong6) {
                    (Some(true), _) | (_, Some(true)) => self.stale += 1,
                    (Some(false), _) | (_, Some(false)) => self.stale = 0,
                    (None, None) => {}
                }
                self.stale >= 2 && now_ms - self.last_ms >= DNS_FORCE_EVERY_MS
            }
            None => self.last_ms == 0 || now_ms - self.last_ms >= NO_ADDRESS_EVERY_MS,
        }
    }

    /// An update went through (IPv6 sent only beside IPv4; none known: its last kept,
    /// the record left as it is).
    pub(crate) fn sent(&mut self, now_ms: i64, ip: Option<Ipv4Addr>, v6: Option<Ipv6Addr>) {
        if ip.is_some() && v6.is_some() {
            self.last_v6 = v6;
        }
        self.last = ip;
        self.last_ms = now_ms;
        self.stale = 0;
    }
}

/// The site's public IPv4 address as the first STUN server of `servers` to answer sees
/// it; `None` with no servers, no answer or an address not public.
async fn stun_v4(servers: &[String]) -> Option<Ipv4Addr> {
    if servers.is_empty() {
        return None;
    }
    let sock = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .ok()?;
    for at in idn_nat::stun::resolve(servers, false, 2).await {
        if let Ok(a) = idn_nat::stun::query(&sock, at, Duration::from_secs(3)).await
            && let IpAddr::V4(v4) = a.ip().to_canonical()
            && public_v4(v4)
        {
            return Some(v4);
        }
    }
    None
}

/// The site's public IPv6 address as a STUN server sees it from an IPv6 socket; `None`
/// with no IPv6 route, no answer or an address not global.
async fn stun_v6(servers: &[String]) -> Option<Ipv6Addr> {
    if servers.is_empty() {
        return None;
    }
    let sock = tokio::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
        .await
        .ok()?;
    for at in idn_nat::stun::resolve(servers, true, 2).await {
        if let Ok(a) = idn_nat::stun::query(&sock, at, Duration::from_secs(3)).await
            && let IpAddr::V6(v6) = a.ip()
            && public_v6(v6)
        {
            return Some(v6);
        }
    }
    None
}

/// The public addresses every one of `hosts` resolves to now (IPv4, IPv6); each `None`
/// when a name gave none of that family (a lookup failed, or only a LAN answer from a
/// split-horizon DNS): no evidence either way.
async fn dns_now(hosts: &[String]) -> (Option<Vec<Ipv4Addr>>, Option<Vec<Ipv6Addr>>) {
    let (mut all4, mut all6): (Option<Vec<Ipv4Addr>>, Option<Vec<Ipv6Addr>>) = (None, None);
    let (mut ok4, mut ok6) = (true, true);
    for h in hosts {
        let Ok(Ok(found)) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((h.as_str(), 0)),
        )
        .await
        else {
            return (None, None);
        };
        let (mut v4, mut v6) = (Vec::new(), Vec::new());
        for a in found {
            match a.ip() {
                IpAddr::V4(v) if public_v4(v) => v4.push(v),
                IpAddr::V6(v) if public_v6(v) => v6.push(v),
                _ => {}
            }
        }
        ok4 &= !v4.is_empty();
        ok6 &= !v6.is_empty();
        // Every name must hold it: the addresses all of them share.
        all4 = Some(match all4 {
            None => v4,
            Some(prev) => prev.into_iter().filter(|a| v4.contains(a)).collect(),
        });
        all6 = Some(match all6 {
            None => v6,
            Some(prev) => prev.into_iter().filter(|a| v6.contains(a)).collect(),
        });
    }
    (all4.filter(|_| ok4), all6.filter(|_| ok6))
}

fn load(dir: &Path, s: &Settings) -> Rules {
    let saved = idn_common::fsutil::load_json::<Saved>(&dir.join(STATE_FILE))
        .ok()
        .flatten()
        .filter(|v| {
            v.provider == s.provider.name()
                && v.hosts == s.hosts
                && !v.salt.is_empty()
                && v.settings == settings_print(s, &v.salt)
        });
    match saved {
        Some(v) => Rules {
            last: v.address,
            last_v6: v.address_v6,
            last_ms: v.updated_ms,
            stale: 0,
        },
        None => Rules::default(),
    }
}

fn save(dir: &Path, s: &Settings, r: &Rules) {
    let salt = idn_open_protocol::random::token_hex(16);
    let v = Saved {
        provider: s.provider.name().to_owned(),
        hosts: s.hosts.clone(),
        address: r.last,
        address_v6: r.last_v6,
        updated_ms: r.last_ms,
        settings: settings_print(s, &salt),
        salt,
    };
    let path = dir.join(STATE_FILE);
    let r = serde_json::to_vec_pretty(&v)
        .map_err(idn_common::err::other)
        .and_then(|b| idn_common::fsutil::write_atomic(&path, &b));
    if let Err(e) = r {
        idn_open_protocol::log::log(&format!("ddns: {}: {e}", path.display()));
    }
}

/// Keeps the names current until the task is ended (or settings are refused: then it
/// says why in `status` and stops). `stun`: the site's STUN servers now.
pub(crate) async fn run(
    s: Settings,
    dir: PathBuf,
    status: Arc<Mutex<Option<Status>>>,
    stun: impl Fn() -> Vec<String>,
) {
    idn_open_protocol::log::log(&format!(
        "ddns: keeping {} current by {}",
        s.hosts.join(", "),
        s.provider.name()
    ));
    let mut rules = load(&dir, &s);
    *status.lock_ok() = Some(Status {
        provider: s.provider.name().to_owned(),
        hosts: s.hosts.clone(),
        address: rules.last.map(|a| a.to_string()),
        address_v6: rules.last_v6.map(|a| a.to_string()),
        updated_ms: (rules.last_ms > 0).then_some(rules.last_ms),
        ..Default::default()
    });
    let mut said: Option<String> = None;
    let mut retry = RETRY_FIRST;
    loop {
        let servers = stun();
        let ip = stun_v4(&servers).await;
        let v6 = match (s.ipv6, ip) {
            (true, Some(_)) => stun_v6(&servers).await,
            _ => None,
        };
        let (dns, dns6) = match ip {
            Some(_) => dns_now(&s.hosts).await,
            None => (None, None),
        };
        let dns6 = dns6.filter(|_| s.ipv6);
        let now = idn_link::wire::now_ms();
        let due = rules.due(now, ip, v6, dns.as_deref(), dns6.as_deref());
        let outcome = if due {
            let s2 = s.clone();
            tokio::task::spawn_blocking(move || update(&s2, ip, v6))
                .await
                .unwrap_or_else(|e| Outcome::Fail(e.to_string()))
        } else {
            Outcome::Done
        };
        let wait = {
            let mut st = status.lock_ok();
            let st = st.get_or_insert_with(Status::default);
            st.checked_ms = Some(now);
            match &outcome {
                Outcome::Done => {
                    if due {
                        rules.sent(now, ip, v6);
                        save(&dir, &s, &rules);
                        st.address = ip.map(|a| a.to_string());
                        st.address_v6 = rules.last_v6.map(|a| a.to_string());
                        st.updated_ms = Some(now);
                        let to = match (ip, v6) {
                            (Some(a), Some(b)) => format!("{a}, {b}"),
                            (Some(a), None) => a.to_string(),
                            (None, _) => "the address the provider sees".to_owned(),
                        };
                        idn_open_protocol::log::log(&format!(
                            "ddns: {} → {to}",
                            s.hosts.join(", ")
                        ));
                    }
                    st.error = None;
                    said = None;
                    retry = RETRY_FIRST;
                    s.check
                }
                Outcome::Stop(why) | Outcome::Wait(_, why) | Outcome::Fail(why) => {
                    st.error = Some(why.clone());
                    if said.as_ref() != Some(why) {
                        idn_open_protocol::log::log(&format!("ddns: {why}"));
                        said = Some(why.clone());
                    }
                    match &outcome {
                        Outcome::Stop(_) => {
                            idn_open_protocol::log::log(
                                "ddns: stopped until the Site Manager starts again (check IDN_DDNS…)",
                            );
                            return;
                        }
                        Outcome::Wait(d, _) => *d,
                        _ => {
                            let w = retry;
                            retry = (retry * 2).min(RETRY_MAX);
                            w
                        }
                    }
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(
        k: &str,
        h: &str,
        srv: Option<&str>,
        tok: Option<&str>,
    ) -> io::Result<Option<Settings>> {
        Settings::parse(Some(k), Some(h), srv, Some("me"), tok, None)
    }

    #[test]
    fn settings_are_read_and_checked() {
        assert!(
            Settings::parse(None, None, None, None, None, None)
                .unwrap()
                .is_none()
        );
        assert!(parse("off", "", None, None).unwrap().is_none());
        let s = parse(
            "dyndns2",
            "Idn.Example.org.",
            Some("members.dyndns.org"),
            Some("pw"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.hosts, ["idn.example.org"]);
        assert!(matches!(&s.provider, Provider::Dyndns2 { url, user }
            if url == "https://members.dyndns.org/nic/update" && user == "me"));
        assert_eq!(s.check, CHECK_DEFAULT);
        assert!(!format!("{s:?}").contains("pw"), "the token isn't shown");
        let s = parse(
            "dyndns2",
            "a.example.org",
            Some("https://dyn.example.net/update"),
            Some("pw"),
        )
        .unwrap()
        .unwrap();
        assert!(
            matches!(&s.provider, Provider::Dyndns2 { url, .. } if url == "https://dyn.example.net/update")
        );
        assert!(
            parse(
                "dyndns2",
                "a.example.org",
                Some("http://dyn.example.net"),
                Some("pw")
            )
            .is_err()
        );
        assert!(parse("dyndns2", "a.example.org", None, Some("pw")).is_err());
        assert!(parse("dyndns2", "a.example.org", Some("x"), None).is_err());
        assert!(parse("cloudflare", "", None, Some("t")).is_err());
        assert!(parse("cloudflare", "bad_name.example.org", None, Some("t")).is_err());
        assert!(parse("cloudflare", "localhost", None, Some("t")).is_err());
        assert!(parse("noip", "a.example.org", None, Some("t")).is_err());
        let s = parse("duckdns", "mychurch", None, Some("t"))
            .unwrap()
            .unwrap();
        assert_eq!(s.hosts, ["mychurch.duckdns.org"]);
        assert!(parse("duckdns", "a.example.org", None, Some("t")).is_err());
        let c = |v| Settings::parse(Some("duckdns"), Some("x"), None, None, Some("t"), Some(v));
        assert_eq!(c("60").unwrap().unwrap().check, Duration::from_secs(60));
        assert!(c("59").is_err());
        assert!(c("soon").is_err());
    }

    #[test]
    fn public_addresses_only() {
        for a in ["8.8.8.8", "203.0.114.1", "100.128.0.1"] {
            assert!(public_v4(a.parse().unwrap()), "{a}");
        }
        for a in [
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "203.0.113.5",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
        ] {
            assert!(!public_v4(a.parse().unwrap()), "{a}");
        }
    }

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
        assert!(matches!(dyndns2_answer(500, b"abuse"), Outcome::Stop(_)));
    }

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
    fn zones_are_tried_longest_first() {
        assert_eq!(
            zone_candidates("idn.site.example.org"),
            ["idn.site.example.org", "site.example.org", "example.org"]
        );
        assert_eq!(zone_candidates("example.org"), ["example.org"]);
    }

    #[test]
    fn updates_are_due_on_a_change_and_not_over_and_over() {
        let ip1 = Ipv4Addr::new(198, 51, 100, 1);
        let ip2 = Ipv4Addr::new(198, 51, 100, 2);
        let day = DNS_FORCE_EVERY_MS;
        let mut r = Rules::default();
        assert!(r.due(1000, Some(ip1), None, None, None), "the first time");
        r.sent(1000, Some(ip1), None);
        assert!(
            !r.due(2000, Some(ip1), None, Some(&[ip1]), None),
            "unchanged"
        );
        assert!(
            !r.due(3000, None, None, None, None),
            "no address known: not again so soon"
        );
        assert!(
            r.due(4000, Some(ip2), None, Some(&[ip1]), None),
            "a new address"
        );
        r.sent(4000, Some(ip2), None);
        // A stale DNS answer twice, but within a day of the last update: not yet.
        assert!(!r.due(5000, Some(ip2), None, Some(&[ip1]), None));
        assert!(!r.due(6000, Some(ip2), None, Some(&[ip1]), None));
        // A day on, still stale: due.
        assert!(r.due(4000 + day, Some(ip2), None, Some(&[ip1]), None));
        r.sent(4000 + day, Some(ip2), None);
        // Once stale, once right: the count starts again.
        assert!(!r.due(5000 + 2 * day, Some(ip2), None, Some(&[ip1]), None));
        assert!(!r.due(5001 + 2 * day, Some(ip2), None, Some(&[ip2]), None));
        assert!(!r.due(5002 + 2 * day, Some(ip2), None, Some(&[ip1]), None));
        // No DNS evidence: nothing counted.
        assert!(!r.due(5003 + 2 * day, Some(ip2), None, None, None));
        // Without an address: once a day.
        let mut r = Rules::default();
        assert!(r.due(0, None, None, None, None));
        r.sent(10, None, None);
        assert!(!r.due(10 + NO_ADDRESS_EVERY_MS - 1, None, None, None, None));
        assert!(r.due(10 + NO_ADDRESS_EVERY_MS, None, None, None, None));
        // An address learned after sending without one: due.
        assert!(r.due(20, Some(ip1), None, None, None));
    }

    #[test]
    fn the_state_kept_is_for_these_names_only() {
        let d = std::env::temp_dir().join(format!("idn-ddns-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let s = parse("duckdns", "a", None, Some("tok")).unwrap().unwrap();
        let mut r = Rules::default();
        r.sent(77, Some(Ipv4Addr::new(198, 51, 100, 9)), None);
        save(&d, &s, &r);
        let text = std::fs::read_to_string(d.join(STATE_FILE)).unwrap();
        assert!(!text.contains("tok"), "no token kept");
        let back = load(&d, &s);
        assert_eq!((back.last, back.last_ms), (r.last, 77));
        let other = parse("duckdns", "b", None, Some("tok")).unwrap().unwrap();
        assert_eq!(load(&d, &other).last_ms, 0, "other names start afresh");
        // Another token (another account): afresh too, so the names are sent again.
        let other = parse("duckdns", "a", None, Some("tok2")).unwrap().unwrap();
        assert_eq!(load(&d, &other).last_ms, 0, "another token starts afresh");
        // dyndns2: another server or user starts afresh; the same settings don't.
        let dy = |srv: &str, user: &str| {
            Settings::parse(
                Some("dyndns2"),
                Some("a.example.org"),
                Some(srv),
                Some(user),
                Some("pw"),
                None,
            )
            .unwrap()
            .unwrap()
        };
        save(&d, &dy("dyn.example.net", "me"), &r);
        let text = std::fs::read_to_string(d.join(STATE_FILE)).unwrap();
        assert!(!text.contains("\"pw\""), "no password kept");
        assert_eq!(load(&d, &dy("dyn.example.net", "me")).last_ms, 77);
        assert_eq!(load(&d, &dy("dyn.example.net", "you")).last_ms, 0);
        assert_eq!(load(&d, &dy("other.example.net", "me")).last_ms, 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A stand-in web server answering each request in turn from `answers`
    /// (status, body); the requests it got come back.
    fn stand_in(answers: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut got = Vec::new();
            for (status, body) in answers {
                let (s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                let mut len = 0usize;
                let mut auth = String::new();
                loop {
                    let mut line = String::new();
                    r.read_line(&mut line).unwrap();
                    let t = line.trim_end();
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap();
                        }
                        if k.eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_owned();
                        }
                    }
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                got.push(format!(
                    "{} [{auth}] {}",
                    first.trim_end(),
                    String::from_utf8_lossy(&b)
                ));
                let mut s = s;
                write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            got
        });
        (base, h)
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
        let duck = vec!["a.duckdns.org".to_owned()];
        assert_eq!(
            duckdns_query("https://x/update", &duck, "t", Some(ip), Some(v6)),
            "https://x/update?domains=a&token=t&ip=198.51.100.7&ipv6=2a01%3A4f8%3A%3A1"
        );
        assert!(public_v6(v6));
        for a in [
            "::1",
            "fe80::1",
            "fd00::1",
            "2001:db8::1",
            "ff02::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!public_v6(a.parse().unwrap()), "{a}");
        }
        let s = Settings::parse(Some("duckdns"), Some("a"), None, None, Some("t"), None)
            .unwrap()
            .unwrap();
        assert!(!s.ipv6, "off unless set");
    }

    #[test]
    fn an_ipv6_change_is_due_and_a_missing_one_is_not() {
        let ip = Ipv4Addr::new(198, 51, 100, 1);
        let a: Ipv6Addr = "2a01:4f8::1".parse().unwrap();
        let b: Ipv6Addr = "2a01:4f8::2".parse().unwrap();
        let day = DNS_FORCE_EVERY_MS;
        let mut r = Rules::default();
        assert!(r.due(1, Some(ip), Some(a), None, None));
        r.sent(1, Some(ip), Some(a));
        assert!(!r.due(2, Some(ip), Some(a), Some(&[ip]), Some(&[a])));
        // No IPv6 answer this time: nothing due, the last kept.
        assert!(!r.due(3, Some(ip), None, Some(&[ip]), None));
        r.sent(4, Some(ip), None);
        assert_eq!(r.last_v6, Some(a));
        assert!(
            r.due(5, Some(ip), Some(b), Some(&[ip]), Some(&[a])),
            "a new IPv6 address"
        );
        r.sent(5, Some(ip), Some(b));
        // The AAAA answer wrong twice: due once a day has passed.
        assert!(!r.due(6, Some(ip), Some(b), Some(&[ip]), Some(&[a])));
        assert!(r.due(5 + day, Some(ip), Some(b), Some(&[ip]), Some(&[a])));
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
