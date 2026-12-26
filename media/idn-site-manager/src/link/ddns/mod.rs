//! The Site Manager's own DDNS updater (idn-site-manager.md §SM.17): keeps DNS names on
//! the site's public IPv4 address (and, with `IDN_DDNS_IPV6`, its IPv6 address) as a
//! STUN server sees it, by dyndns2, Cloudflare's API or DuckDNS, so machines taken off
//! site reach it by name (idn-link.md §L.4.5).
//!
//! Here: the settings, the state kept, and the run loop; `rules.rs` says when an update
//! is due; each provider's requests are in its own file.

mod cloudflare;
mod duckdns;
mod dyndns2;
mod rules;

use idn_common::sync::LockOk as _;
use rules::Rules;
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
/// What it keeps: the address last sent, when, and a salted fingerprint of the provider
/// settings it was sent with. A row of the site's store
/// ([`crate::site_state::SITE_STATE`]) under the name its file had in the Site Manager's
/// folder until 2026-12-09.
pub const STATE_FILE: &str = "ddns.json";
/// `IDN_DDNS_CHECK_S`'s default, and its bounds.
pub const CHECK_DEFAULT: Duration = Duration::from_secs(300);
const CHECK_MIN: u64 = 60;
const CHECK_MAX: u64 = 86_400;
/// After a failure: the first wait, doubling to the last.
const RETRY_FIRST: Duration = Duration::from_secs(300);
const RETRY_MAX: Duration = Duration::from_secs(3600);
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
                    url: dyndns2::dyndns2_url(server)?,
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

/// `s` for a query string: unreserved characters as they are, the rest `%XX`.
fn enc(s: &str) -> String {
    idn_common::text::percent_encode(s, "")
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

/// One update of every name to `ip` and `v6` (`ip` `None`: the provider takes the
/// request's own address, and IPv6 waits; Cloudflare needs one).
pub(crate) fn update(s: &Settings, ip: Option<Ipv4Addr>, v6: Option<Ipv6Addr>) -> Outcome {
    match (&s.provider, ip) {
        (Provider::Dyndns2 { url, user }, _) => {
            dyndns2::dyndns2_update(url, user, &s.token, &s.hosts, ip, v6)
        }
        (Provider::DuckDns { url }, _) => duckdns::duckdns_update(url, &s.token, &s.hosts, ip, v6),
        (Provider::Cloudflare { api }, Some(ip)) => {
            cloudflare::cloudflare_update(api, &s.token, &s.hosts, ip, v6)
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

/// What is kept ([`STATE_FILE`]).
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

/// The state file a Site Manager from before kept in its folder `dir`, moved into the
/// site's store `store` ([`crate::site_state::move_file`]). Its old rule kept: one that
/// is damaged is set aside and the updater starts afresh (it sends the names again); so it
/// does while one can't be read, which stays where it is.
pub(crate) fn move_state_in(
    store: &idn_store::Store,
    dir: &Path,
    log_name: Option<&str>,
) -> io::Result<()> {
    crate::site_state::move_file(
        store,
        dir,
        STATE_FILE,
        crate::site_state::Damaged::SetAside,
        |b| {
            serde_json::from_slice::<Saved>(b)
                .map(drop)
                .map_err(|e| e.to_string())
        },
        log_name,
    )
    .map(drop)
    .or_else(|e| match idn_common::code::code_of(&e) {
        // (Said; only the names are sent once more.)
        idn_common::code::Code::Busy => Ok(()),
        _ => Err(e),
    })
}

/// What was last sent for settings `s`, from the store (`dir`: where a row that can't be
/// read is copied aside); afresh when nothing is kept for these names and settings, or
/// it can't be read.
fn load(store: &idn_store::Store, dir: &Path, s: &Settings, log_name: Option<&str>) -> Rules {
    let saved = crate::site_state::load::<Saved>(store, dir, STATE_FILE, log_name)
        .inspect_err(|e| crate::link::server::log_as(log_name, &format!("ddns: {e}")))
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

/// What is kept after an update with settings `s` and rules `r` (a new salt each time).
fn saved(s: &Settings, r: &Rules) -> Saved {
    let salt = idn_open_protocol::random::token_hex(16);
    Saved {
        provider: s.provider.name().to_owned(),
        hosts: s.hosts.clone(),
        address: r.last,
        address_v6: r.last_v6,
        updated_ms: r.last_ms,
        settings: settings_print(s, &salt),
        salt,
    }
}

/// `v` kept in the site's store; a failure is logged (the next update writes it again).
/// A commit: never on the runtime's worker threads.
fn save(store: &idn_store::Store, v: &Saved, log_name: Option<&str>) {
    if let Err(e) = crate::site_state::save(store, STATE_FILE, v) {
        crate::link::server::log_as(log_name, &format!("ddns: {STATE_FILE}: {e}"));
    }
}

/// Keeps the names current until the task is ended (or settings are refused: then it
/// says why in `status` and stops). What it last sent is kept in the site's store
/// `store` (`dir`: the Site Manager's folder). `stun`: the site's STUN servers now. Its
/// lines in the log after `log_name` (the Site Manager's, when it has one).
pub(crate) async fn run(
    s: Settings,
    store: idn_store::Store,
    dir: PathBuf,
    status: Arc<Mutex<Option<Status>>>,
    stun: impl Fn() -> Vec<String>,
    log_name: Option<String>,
) {
    let say = |msg: &str| crate::link::server::log_as(log_name.as_deref(), msg);
    say(&format!(
        "ddns: keeping {} current by {}",
        s.hosts.join(", "),
        s.provider.name()
    ));
    // (The store read off the runtime's workers.)
    let mut rules = {
        let (store, dir, s) = (store.clone(), dir.clone(), s.clone());
        let name = log_name.clone();
        tokio::task::spawn_blocking(move || load(&store, &dir, &s, name.as_deref()))
            .await
            .unwrap_or_default()
    };
    *status.lock_ok() = Some(Status {
        provider: s.provider.name().to_owned(),
        hosts: s.hosts.clone(),
        address: rules.last.map(|a| a.to_string()),
        address_v6: rules.last_v6.map(|a| a.to_string()),
        updated_ms: (rules.last_ms > 0).then_some(rules.last_ms),
        ..Default::default()
    });
    let mut said: Option<String> = None;
    let mut retry = idn_common::backoff::Backoff::new(RETRY_FIRST, RETRY_MAX);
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
        // What to keep once the status's lock is let go (a store commit, off the workers).
        let mut keep: Option<Saved> = None;
        let wait = {
            let mut st = status.lock_ok();
            let st = st.get_or_insert_with(Status::default);
            st.checked_ms = Some(now);
            match &outcome {
                Outcome::Done => {
                    if due {
                        rules.sent(now, ip, v6);
                        keep = Some(saved(&s, &rules));
                        st.address = ip.map(|a| a.to_string());
                        st.address_v6 = rules.last_v6.map(|a| a.to_string());
                        st.updated_ms = Some(now);
                        let to = match (ip, v6) {
                            (Some(a), Some(b)) => format!("{a}, {b}"),
                            (Some(a), None) => a.to_string(),
                            (None, _) => "the address the provider sees".to_owned(),
                        };
                        say(&format!("ddns: {} → {to}", s.hosts.join(", ")));
                    }
                    st.error = None;
                    said = None;
                    retry.reset();
                    s.check
                }
                Outcome::Stop(why) | Outcome::Wait(_, why) | Outcome::Fail(why) => {
                    st.error = Some(why.clone());
                    if said.as_ref() != Some(why) {
                        say(&format!("ddns: {why}"));
                        said = Some(why.clone());
                    }
                    match &outcome {
                        Outcome::Stop(_) => {
                            say(
                                "ddns: stopped until the Site Manager starts again (check IDN_DDNS…)",
                            );
                            return;
                        }
                        Outcome::Wait(d, _) => *d,
                        _ => retry.next(),
                    }
                }
            }
        };
        if let Some(v) = keep {
            let store = store.clone();
            let name = log_name.clone();
            let _ = tokio::task::spawn_blocking(move || save(&store, &v, name.as_deref())).await;
        }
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
    fn public_ipv6_addresses_only() {
        let v6: Ipv6Addr = "2a01:4f8::1".parse().unwrap();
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

    /// The row kept as `ddns.json` was, in the site's store.
    fn kept_text(store: &idn_store::Store) -> String {
        let b = store
            .read(|r| r.get(crate::site_state::SITE_STATE, STATE_FILE))
            .unwrap()
            .unwrap();
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn the_state_kept_is_for_these_names_only() {
        let d = idn_common::testing::TempDir::new("idn-ddns");
        let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
        let s = parse("duckdns", "a", None, Some("tok")).unwrap().unwrap();
        let mut r = Rules::default();
        r.sent(77, Some(Ipv4Addr::new(198, 51, 100, 9)), None);
        save(&store, &saved(&s, &r), None);
        assert!(!kept_text(&store).contains("tok"), "no token kept");
        let back = load(&store, &d, &s, None);
        assert_eq!((back.last, back.last_ms), (r.last, 77));
        let other = parse("duckdns", "b", None, Some("tok")).unwrap().unwrap();
        assert_eq!(
            load(&store, &d, &other, None).last_ms,
            0,
            "other names start afresh"
        );
        // Another token (another account): afresh too, so the names are sent again.
        let other = parse("duckdns", "a", None, Some("tok2")).unwrap().unwrap();
        assert_eq!(
            load(&store, &d, &other, None).last_ms,
            0,
            "another token starts afresh"
        );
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
        save(&store, &saved(&dy("dyn.example.net", "me"), &r), None);
        assert!(!kept_text(&store).contains("\"pw\""), "no password kept");
        assert_eq!(
            load(&store, &d, &dy("dyn.example.net", "me"), None).last_ms,
            77
        );
        assert_eq!(
            load(&store, &d, &dy("dyn.example.net", "you"), None).last_ms,
            0
        );
        assert_eq!(
            load(&store, &d, &dy("other.example.net", "me"), None).last_ms,
            0
        );
    }

    /// The state a Site Manager from before kept in `ddns.json` is moved into the store
    /// once (the file gone), read back after a restart, and a later update lands there
    #[test]
    fn the_state_file_moves_into_the_store() {
        let d = idn_common::testing::TempDir::new("idn-ddns-move");
        let s = parse("duckdns", "a", None, Some("tok")).unwrap().unwrap();
        let mut r = Rules::default();
        r.sent(77, Some(Ipv4Addr::new(198, 51, 100, 9)), None);
        let text = serde_json::to_vec_pretty(&saved(&s, &r)).unwrap();
        std::fs::write(d.join(STATE_FILE), &text).unwrap();
        let open = || idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
        {
            let store = open();
            move_state_in(&store, &d, None).unwrap();
            assert!(!d.join(STATE_FILE).exists());
            assert_eq!(kept_text(&store).as_bytes(), text.as_slice());
            r.sent(99, Some(Ipv4Addr::new(198, 51, 100, 10)), None);
            save(&store, &saved(&s, &r), None);
        }
        let store = open();
        move_state_in(&store, &d, None).unwrap();
        let back = load(&store, &d, &s, None);
        assert_eq!(
            (back.last_ms, back.last),
            (99, r.last),
            "read back after a restart"
        );
    }

    /// A stand-in web server answering each request in turn from `answers`
    /// (status, body); the requests it got come back. (The providers' tests use it too.)
    pub(super) fn stand_in(
        answers: Vec<(u16, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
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
}
