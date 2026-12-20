//! The off-site checks (one-door §6): how the site is reached from outside, from the Site
//! Manager's status (`GET /api/reach`: its `reach`, `ddns` and `tunnel`), and a probe of the
//! door through the public address from this machine.

use super::*;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};

/// What `GET /api/reach` says of reaching the site (the fields the checks read; any other
/// ignored, any missing its default).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SiteStatus {
    reach: Reach,
    ddns: Option<Ddns>,
    tunnel: Option<Tunnel>,
}

/// `reach`: the door (QUIC), STUN, the router's mapping, each service's way in.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Reach {
    quic: bool,
    /// The public `host:port` addresses set, in the order machines try them.
    public: Vec<String>,
    stun: Vec<String>,
    learned: Option<String>,
    learned_ms: i64,
    learned_v4: Option<String>,
    learned_v4_ms: i64,
    stun_error: Option<String>,
    portmap: bool,
    mapped: Option<String>,
    mapped_via: Option<String>,
    mapped_until_ms: i64,
    portmap_error: Option<String>,
    site_media: Option<SiteMedia>,
    /// `machine_link`, `voice`, `site_media`: `yes`, `via_websocket` or `no`.
    services: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SiteMedia {
    on: bool,
    error: Option<String>,
}

/// `ddns`: the Site Manager's DDNS updater (null: off).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Ddns {
    provider: String,
    hosts: Vec<String>,
    address: Option<String>,
    address_v6: Option<String>,
    updated_ms: Option<i64>,
    error: Option<String>,
}

/// `tunnel`: the Cloudflare Tunnel it runs (null: off).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Tunnel {
    mode: String,
    address: Option<String>,
    connected: bool,
    restarts: u32,
    error: Option<String>,
}

/// The ALPN the door probe offers: no IDN listener takes it, so the door refuses the
/// handshake at once (TLS `no_application_protocol`), which is the answer looked for.
const PROBE_ALPN: &[u8] = b"idn-doctor-probe";

/// How long `GET /api/reach` may take.
#[cfg(feature = "http-client")]
const SITE_TIMEOUT: Duration = Duration::from_secs(5);

impl<F: FnMut(Progress<'_>)> Run<'_, F> {
    pub(super) fn off_site(&mut self) {
        use ids::*;
        let g = Group::OffSite;
        let status = match self.site_status() {
            Ok(s) => s,
            Err(c) => {
                self.add(*c);
                return;
            }
        };
        let site: SiteStatus = match serde_json::from_value(status) {
            Ok(s) => s,
            Err(e) => {
                self.add(
                    Check::new(
                        g,
                        OFFSITE_STATUS,
                        "Site Manager status",
                        Status::Failed,
                        format!("the Site Manager's status didn't read ({e})"),
                    )
                    .fix("Check that the address is the Site Manager's API (its /api/reach)."),
                );
                return;
            }
        };
        let r = &site.reach;
        let mut fact = OffSiteFact {
            quic: r.quic,
            learned: r.learned.clone(),
            learned_v4: r.learned_v4.clone(),
            forwarded: r.public.clone(),
            mapped: r.mapped.clone(),
            mapped_via: r.mapped_via.clone(),
            tunnel_connected: site.tunnel.as_ref().map(|t| t.connected),
            ddns_address: site.ddns.as_ref().and_then(|d| d.address.clone()),
            services: r.services.clone(),
            ..OffSiteFact::default()
        };
        let checks = vec![
            public_check(r),
            port_check(r),
            tunnel_check(site.tunnel.as_ref()),
            ddns_check(site.ddns.as_ref(), r),
        ];
        for c in checks {
            self.add(c);
        }
        let door = self.door_check(r, &mut fact);
        self.add(door);
        for c in service_checks(r) {
            self.add(c);
        }
        self.report.facts.off_site = Some(fact);
    }

    /// The Site Manager's status: given, or asked of its API; else a check saying why
    /// the group is skipped (or the status couldn't be had).
    fn site_status(&self) -> Result<serde_json::Value, Box<Check>> {
        let g = Group::OffSite;
        let title = "Site Manager status";
        match &self.opts.site {
            Some(SiteSource::Status(v)) => Ok(v.clone()),
            #[cfg(feature = "http-client")]
            Some(SiteSource::Api { url, key, insecure }) => {
                let at = format!("{}/api/reach", url.trim_end_matches('/'));
                let auth = [("Authorization".to_owned(), format!("Bearer {key}"))];
                let failed = |why: String| {
                    Box::new(
                        Check::new(g, ids::OFFSITE_STATUS, title, Status::Failed, why).fix(
                            "Check the Site Manager's address and its API key (or an access token).",
                        ),
                    )
                };
                match idn_web::httpc::request("GET", &at, &auth, None, *insecure, SITE_TIMEOUT) {
                    Ok((200, body)) => serde_json::from_slice(&body)
                        .map_err(|e| failed(format!("{at} answered something else ({e})"))),
                    Ok((401 | 403, _)) => Err(failed(format!("{at} refused the key"))),
                    Ok((s, _)) => Err(failed(format!("{at} answered {s}"))),
                    Err(e) => Err(failed(format!("{at} didn't answer ({e})"))),
                }
            }
            None => {
                let on_site = self
                    .report
                    .facts
                    .node
                    .as_ref()
                    .is_some_and(|n| n.discovery_server.is_some());
                let why = if on_site {
                    "this machine is on a site, but the off-site status is the Site Manager's and wasn't given"
                } else {
                    "not checked: no Site Manager status given (this machine isn't on a site, or isn't the Site Manager)"
                };
                Err(Box::new(
                    Check::new(g, ids::OFFSITE_STATUS, title, Status::Skipped, why).fix(
                        "Run it on the Site Manager, or give its address and API key (idn-doctor --site-manager URL, with IDN_API_KEY).",
                    ),
                ))
            }
        }
    }

    /// The door through the public address: a QUIC handshake started from this machine
    /// at the mapped, set and STUN-seen addresses in turn, until one answers.
    fn door_check(&self, r: &Reach, fact: &mut OffSiteFact) -> Check {
        let g = Group::OffSite;
        let title = "Door from outside";
        if !r.quic {
            return Check::new(
                g,
                ids::OFFSITE_DOOR,
                title,
                Status::Skipped,
                "QUIC is off at the Site Manager: machines off site come by the WebSocket (TCP) only",
            );
        }
        let mut tried = Vec::new();
        for given in door_addresses(r) {
            let Some(addr) = resolve(&given) else {
                tried.push(format!("{given}: the name didn't resolve"));
                continue;
            };
            match quic_answers(addr, self.opts.door_timeout) {
                Ok(()) => {
                    fact.door_answers = Some(true);
                    fact.door_probed = Some(given.clone());
                    return Check::new(
                        g,
                        ids::OFFSITE_DOOR,
                        title,
                        Status::Ok,
                        format!("the door answers at {given} (UDP), through the public address"),
                    );
                }
                Err(e) => tried.push(format!("{given}: {e}")),
            }
        }
        if tried.is_empty() {
            return Check::new(
                g,
                ids::OFFSITE_DOOR,
                title,
                Status::Skipped,
                "no public address to try the door at (see the public address check)",
            );
        }
        fact.door_answers = Some(false);
        fact.door_probed = door_addresses(r).into_iter().next();
        let port = r
            .mapped
            .as_deref()
            .or(r.public.first().map(String::as_str))
            .and_then(|a| a.rsplit_once(':'))
            .map_or(
                idn_common::ports::SITE_MANAGER_QUIC.to_string(),
                |(_, p)| p.to_owned(),
            );
        Check::new(
            g,
            ids::OFFSITE_DOOR,
            title,
            Status::Warning,
            format!(
                "the door didn't answer through the public address ({}); many routers don't loop back to their own public address, so this may still work from outside",
                tried.join("; ")
            ),
        )
        .fix(format!(
            "Try from outside (a phone off Wi-Fi, another site). If machines off site can't connect either, forward UDP {port} on the router to the Site Manager, or turn on port mapping."
        ))
    }
}

/// The site's public address: as STUN saw it, as forwarded, and STUN's last error.
fn public_check(r: &Reach) -> Check {
    let (g, id, title) = (Group::OffSite, ids::OFFSITE_PUBLIC, "Public address");
    let now = now_ms();
    let mut seen = Vec::new();
    if let Some(a) = &r.learned {
        seen.push(format!("{a} ({})", ago(now, r.learned_ms)));
    }
    if let Some(a) = &r.learned_v4 {
        seen.push(format!("{a} ({})", ago(now, r.learned_v4_ms)));
    }
    let forwarded = if r.public.is_empty() {
        String::new()
    } else {
        format!("; the administrator set {}", r.public.join(", "))
    };
    match (seen.is_empty(), &r.stun_error) {
        (false, None) => Check::new(
            g,
            id,
            title,
            Status::Ok,
            format!("public address {} by STUN{forwarded}", seen.join(" and ")),
        ),
        (false, Some(e)) => Check::new(
            g,
            id,
            title,
            Status::Warning,
            format!(
                "public address {} by STUN, but the last query failed ({e}){forwarded}",
                seen.join(" and ")
            ),
        )
        .fix(STUN_FIX),
        (true, Some(e)) => Check::new(
            g,
            id,
            title,
            if !r.public.is_empty() {
                Status::Warning
            } else {
                Status::Failed
            },
            format!("STUN didn't say the public address ({e}){forwarded}"),
        )
        .fix(STUN_FIX),
        (true, None) if r.stun.is_empty() && r.public.is_empty() => Check::new(
            g,
            id,
            title,
            Status::Warning,
            "no STUN servers and no forwarded address: the Site Manager doesn't know its public address, so machines off site can't punch through to it",
        )
        .fix("Set STUN servers (the defaults are fine) or the forwarded address in the Site Manager's settings."),
        (true, None) if !r.public.is_empty() => Check::new(
            g,
            id,
            title,
            Status::Ok,
            format!("no STUN answer yet{forwarded}"),
        ),
        (true, None) => Check::new(
            g,
            id,
            title,
            Status::Warning,
            "STUN hasn't said the public address yet",
        )
        .fix("Wait a minute and check again; if it stays so, check that the Site Manager can reach the STUN servers."),
    }
}

const STUN_FIX: &str = "Check that the Site Manager can reach the STUN servers (UDP out to their port, 3478 by default) and that their names resolve.";

/// The door's port on the router: mapped by the Site Manager, or forwarded by hand.
fn port_check(r: &Reach) -> Check {
    let (g, id, title) = (Group::OffSite, ids::OFFSITE_PORT, "Port on the router");
    let forward_fix = format!(
        "Forward UDP {} on the router to the Site Manager and give it as the forwarded address, or turn on port mapping (UPnP, NAT-PMP or PCP on the router).",
        idn_common::ports::SITE_MANAGER_QUIC
    );
    if let Some(m) = &r.mapped {
        let via = r.mapped_via.as_deref().unwrap_or("the router");
        let until = if r.mapped_until_ms > 0 {
            format!(", for {}", left(now_ms(), r.mapped_until_ms))
        } else {
            String::new()
        };
        let c = Check::new(
            g,
            id,
            title,
            Status::Ok,
            format!("the router maps {m} to the door (by {via}{until})"),
        );
        return match &r.portmap_error {
            Some(e) => Check {
                status: Status::Warning,
                explanation: format!("{}; the last renewal failed ({e})", c.explanation),
                ..c
            }
            .fix("If the mapping runs out, check the router's UPnP, NAT-PMP or PCP setting."),
            None => c,
        };
    }
    if !r.public.is_empty() {
        // (Whether it really forwards: the door check below.)
        return Check::new(
            g,
            id,
            title,
            Status::Ok,
            format!("set by hand: {}", r.public.join(", ")),
        );
    }
    if r.portmap {
        let why = r.portmap_error.as_deref().unwrap_or("no answer yet");
        return Check::new(
            g,
            id,
            title,
            Status::Warning,
            format!("port mapping is on, but the router mapped nothing ({why})"),
        )
        .fix(forward_fix);
    }
    Check::new(
        g,
        id,
        title,
        Status::Warning,
        "no port open on the router (port mapping off, none forwarded): machines off site connect by hole punching or the WebSocket",
    )
    .fix(forward_fix)
}

/// The Cloudflare Tunnel, if one runs.
fn tunnel_check(t: Option<&Tunnel>) -> Check {
    let (g, id, title) = (Group::OffSite, ids::OFFSITE_TUNNEL, "Tunnel");
    let Some(t) = t else {
        return Check::new(g, id, title, Status::Skipped, "no tunnel set up");
    };
    let at = t
        .address
        .as_ref()
        .map(|a| format!(" at {a}"))
        .unwrap_or_default();
    if t.connected {
        return Check::new(
            g,
            id,
            title,
            Status::Ok,
            format!("the tunnel ({}) is up{at}", t.mode),
        );
    }
    let why = t.error.as_deref().unwrap_or("not connected yet");
    let restarts = if t.restarts > 0 {
        format!(", started again {} times", t.restarts)
    } else {
        String::new()
    };
    Check::new(
        g,
        id,
        title,
        Status::Failed,
        format!("the tunnel ({}) is down: {why}{restarts}", t.mode),
    )
    .fix("Check the tunnel's token in the Site Manager's settings and that it can reach Cloudflare (TCP 443 out); cloudflared must be installed.")
}

/// The DDNS updater, if on: its last update, its error, and whether the names point at
/// the public address STUN saw.
fn ddns_check(d: Option<&Ddns>, r: &Reach) -> Check {
    let (g, id, title) = (Group::OffSite, ids::OFFSITE_DDNS, "DDNS");
    let Some(d) = d else {
        return Check::new(g, id, title, Status::Skipped, "no DDNS set up");
    };
    let names = if d.hosts.is_empty() {
        "its names".to_owned()
    } else {
        d.hosts.join(", ")
    };
    if let Some(e) = &d.error {
        return Check::new(
            g,
            id,
            title,
            Status::Failed,
            format!("DDNS ({}) couldn't update {names}: {e}", d.provider),
        )
        .fix("Check the DDNS provider's token and the names in the Site Manager's settings.");
    }
    let Some(addr) = &d.address else {
        return Check::new(
            g,
            id,
            title,
            Status::Warning,
            format!(
                "DDNS ({}) hasn't sent an address for {names} yet",
                d.provider
            ),
        )
        .fix("Wait for the public address (STUN); if it stays so, check the provider's token.");
    };
    // The names against the public IPv4 address STUN saw (the IPv6 one beside it).
    let v4 = r
        .learned_v4
        .as_deref()
        .or(r.learned.as_deref())
        .and_then(host_of)
        .filter(|h| h.parse::<Ipv4Addr>().is_ok());
    if let Some(public) = v4
        && public != *addr
    {
        return Check::new(
            g,
            id,
            title,
            Status::Warning,
            format!("{names} point at {addr}, but the public address is {public}"),
        )
        .fix("Wait for the next update; if it stays so, check the provider's token.");
    }
    let v6 = d
        .address_v6
        .as_ref()
        .map(|a| format!(" and {a}"))
        .unwrap_or_default();
    let when = d
        .updated_ms
        .map(|t| format!(" (updated {})", ago(now_ms(), t)))
        .unwrap_or_default();
    Check::new(
        g,
        id,
        title,
        Status::Ok,
        format!("{names} point at {addr}{v6}{when}"),
    )
}

/// Each service's way in from outside, as the Site Manager says.
fn service_checks(r: &Reach) -> Vec<Check> {
    r.services
        .iter()
        .map(|(name, way)| {
            let title = match name.as_str() {
                "machine_link" => "Machine link",
                "voice" => "Voice",
                "site_media" => "Site media",
                other => other,
            };
            // Site media's own error, where it has one.
            let err = (name == "site_media")
                .then_some(r.site_media.as_ref())
                .flatten()
                .filter(|m| m.on)
                .and_then(|m| m.error.as_ref())
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            let (status, said) = match way.as_str() {
                "yes" => (Status::Ok, "reachable from outside".to_owned()),
                "via_websocket" => (
                    Status::Warning,
                    "reachable from outside only by the WebSocket (TCP), not the door's UDP"
                        .to_owned(),
                ),
                "no" => (Status::Failed, "not reachable from outside".to_owned()),
                other => (Status::Warning, format!("its state is {other:?}")),
            };
            let c = Check::new(
                Group::OffSite,
                ids::OFFSITE_SERVICE,
                title,
                status,
                format!("{title}: {said}{err}"),
            )
            .subject(name.clone());
            match status {
                Status::Ok => c,
                _ => c.fix("Open the door's UDP port (see the port check), or the tunnel, so it comes the direct way."),
            }
        })
        .collect()
}

/// The addresses to try the door at, in order, each once: the router's mapping, the
/// ones set (in their order), the public ones STUN saw.
fn door_addresses(r: &Reach) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in r
        .mapped
        .iter()
        .chain(&r.public)
        .chain(&r.learned_v4)
        .chain(&r.learned)
    {
        if !out.contains(a) {
            out.push(a.clone());
        }
    }
    out
}

/// `host:port` (a name, an address, `[v6]:port`) to the first address it resolves to.
fn resolve(a: &str) -> Option<SocketAddr> {
    a.to_socket_addrs().ok()?.next()
}

/// The host of `host:port` (brackets off an IPv6 one).
fn host_of(a: &str) -> Option<String> {
    match a.parse::<SocketAddr>() {
        Ok(s) => Some(s.ip().to_string()),
        Err(_) => a.rsplit_once(':').map(|(h, _)| h.to_owned()),
    }
}

/// Whether a QUIC server answers at `addr` within `timeout`. The handshake offers an ALPN
/// no IDN listener takes; any answer (the refusal included) counts, only silence doesn't.
fn quic_answers(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    let provider = idn_open_protocol::secure::crypto_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(idn_pin::AnyCert(provider.clone())))
        .with_no_client_auth();
    tls.alpn_protocols = vec![PROBE_ALPN.to_vec()];
    tls.enable_early_data = false;
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| e.to_string())?;
    let cfg = quinn::ClientConfig::new(Arc::new(crypto));
    idn_open_protocol::quic::runtime().block_on(async move {
        let local: SocketAddr = if addr.is_ipv6() {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        };
        let mut ep = quinn::Endpoint::client(local).map_err(|e| e.to_string())?;
        ep.set_default_client_config(cfg);
        let connecting = ep.connect(addr, "idn").map_err(|e| e.to_string())?;
        let r = match tokio::time::timeout(timeout, connecting).await {
            Err(_) | Ok(Err(quinn::ConnectionError::TimedOut)) => {
                Err(format!("no answer within {} ms", timeout.as_millis()))
            }
            Ok(Ok(c)) => {
                c.close(0u32.into(), b"doctor");
                Ok(())
            }
            // Closed by us before anything came: no answer either.
            Ok(Err(quinn::ConnectionError::LocallyClosed)) => Err("closed".into()),
            // Refused, reset, closed by the peer, or its answer not taken here: it answered.
            Ok(Err(_)) => Ok(()),
        };
        ep.close(0u32.into(), b"");
        r
    })
}

fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

/// How long ago `at_ms` was, in words ("just now", "5 min ago", "3 h ago").
fn ago(now_ms: i64, at_ms: i64) -> String {
    if at_ms <= 0 {
        return "when not known".into();
    }
    let s = (now_ms - at_ms).max(0) / 1000;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        _ => format!("{} h ago", s / 3600),
    }
}

/// How long until `until_ms`, in words.
fn left(now_ms: i64, until_ms: i64) -> String {
    let s = (until_ms - now_ms).max(0) / 1000;
    match s {
        0..60 => "less than a minute more".into(),
        60..3600 => format!("{} min more", s / 60),
        _ => format!("{} h more", s / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn site(v: serde_json::Value) -> SiteStatus {
        serde_json::from_value(v).unwrap()
    }

    /// A site behind a router that maps the door, STUN answering, DDNS right, no tunnel.
    #[test]
    fn a_mapped_site_reads_well() {
        let now = now_ms();
        let s = site(json!({"reach": {
            "quic": true, "stun": ["stun.example:3478"],
            "learned": "203.0.113.7:40001", "learned_ms": now - 120_000,
            "portmap": true, "mapped": "203.0.113.7:29206", "mapped_via": "upnp",
            "mapped_until_ms": now + 3_600_000,
            "services": {"machine_link": "yes", "voice": "via_websocket", "site_media": "no"},
            "site_media": {"on": true, "error": "no encoder"},
            "later_field": 1},
            "ddns": {"provider": "duckdns", "hosts": ["church.duckdns.org"],
                     "address": "203.0.113.7", "updated_ms": now},
            "tunnel": null}));
        let r = &s.reach;
        let p = public_check(r);
        assert_eq!(p.status, Status::Ok, "{}", p.explanation);
        assert!(p.explanation.contains("2 min ago"), "{}", p.explanation);
        let port = port_check(r);
        assert_eq!(port.status, Status::Ok);
        assert!(port.explanation.contains("upnp"), "{}", port.explanation);
        assert_eq!(tunnel_check(s.tunnel.as_ref()).status, Status::Skipped);
        assert_eq!(ddns_check(s.ddns.as_ref(), r).status, Status::Ok);
        let svc = service_checks(r);
        let by = |n: &str| {
            svc.iter()
                .find(|c| c.subject.as_deref() == Some(n))
                .unwrap()
        };
        assert_eq!(by("machine_link").status, Status::Ok);
        assert_eq!(by("voice").status, Status::Warning);
        assert_eq!(by("site_media").status, Status::Failed);
        assert!(by("site_media").explanation.contains("no encoder"));
        // Tried mapped first, then STUN's; each once.
        assert_eq!(
            door_addresses(r),
            ["203.0.113.7:29206", "203.0.113.7:40001"]
        );
    }

    /// Nothing open, STUN failing, the tunnel down, DDNS pointing elsewhere: each says so,
    /// with a fix.
    #[test]
    fn problems_are_explained() {
        let s = site(json!({"reach": {
            "quic": true, "stun": ["stun.example"], "stun_error": "timed out",
            "learned_v4": "198.51.100.9:5000", "learned_v4_ms": 1,
            "portmap": false},
            "ddns": {"provider": "cloudflare", "hosts": ["a.example"],
                     "address": "192.0.2.1"},
            "tunnel": {"mode": "token", "connected": false, "restarts": 2,
                       "error": "bad token"}}));
        let r = &s.reach;
        let p = public_check(r);
        assert_eq!(p.status, Status::Warning);
        assert!(p.fix.is_some());
        let port = port_check(r);
        assert_eq!(port.status, Status::Warning);
        assert!(port.fix.as_deref().unwrap().contains("29206"));
        let t = tunnel_check(s.tunnel.as_ref());
        assert_eq!(t.status, Status::Failed);
        assert!(t.explanation.contains("bad token") && t.explanation.contains("2 times"));
        let d = ddns_check(s.ddns.as_ref(), r);
        assert_eq!(d.status, Status::Warning);
        assert!(d.explanation.contains("198.51.100.9"), "{}", d.explanation);
        // A mapping whose renewal failed: a warning.
        let m = site(json!({"reach": {"mapped": "1.2.3.4:29206", "portmap": true,
                                      "portmap_error": "refused"}}));
        assert_eq!(port_check(&m.reach).status, Status::Warning);
        // No STUN and nothing forwarded.
        assert_eq!(public_check(&site(json!({})).reach).status, Status::Warning);
    }

    /// Several public addresses set: shown, and tried after the mapping in their order.
    #[test]
    fn several_public_addresses_are_shown_and_tried_in_order() {
        let s = site(json!({"reach": {
            "quic": true, "public": ["10.8.0.1:29206", "203.0.113.5:29206"],
            "mapped": "203.0.113.5:29206"}}));
        let r = &s.reach;
        assert_eq!(door_addresses(r), ["203.0.113.5:29206", "10.8.0.1:29206"]);
        let p = public_check(r);
        assert!(
            p.explanation.contains("10.8.0.1:29206, 203.0.113.5:29206"),
            "{}",
            p.explanation
        );
    }

    /// The probe: something answering QUIC counts (here a QUIC server with another ALPN,
    /// which refuses the handshake); a port nobody listens on doesn't.
    #[test]
    fn the_door_probe_hears_a_refusal_as_an_answer() {
        let cert = rcgen::generate_simple_self_signed(vec!["idn".into()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
        let provider = idn_pin::crypto_provider();
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key)
            .unwrap();
        tls.alpn_protocols = vec![b"something-else".to_vec()];
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let server = {
            let _g = idn_open_protocol::quic::runtime().enter();
            quinn::Endpoint::server(
                quinn::ServerConfig::with_crypto(Arc::new(crypto)),
                (Ipv4Addr::LOCALHOST, 0).into(),
            )
            .unwrap()
        };
        let at = server.local_addr().unwrap();
        // (Accepting runs on the runtime: the handshake is refused there.)
        let s2 = server.clone();
        idn_open_protocol::quic::runtime().spawn(async move {
            while let Some(i) = s2.accept().await {
                let _ = i.await;
            }
        });
        assert_eq!(quic_answers(at, Duration::from_secs(3)), Ok(()));
        server.close(0u32.into(), b"");
        // A UDP port nobody answers on.
        let quiet = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = quiet.local_addr().unwrap();
        assert!(quic_answers(addr, Duration::from_millis(500)).is_err());
    }

    #[test]
    fn times_in_words() {
        assert_eq!(ago(100_000, 90_000), "just now");
        assert_eq!(ago(10 * 60_000, 0), "when not known");
        assert_eq!(ago(3_700_000, 100_000), "1 h ago");
        assert_eq!(left(0, 5 * 60_000), "5 min more");
        assert_eq!(host_of("[2001:db8::1]:5").as_deref(), Some("2001:db8::1"));
        assert_eq!(host_of("1.2.3.4:5").as_deref(), Some("1.2.3.4"));
    }
}
