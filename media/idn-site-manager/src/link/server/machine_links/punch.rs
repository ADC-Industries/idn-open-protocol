//! A machine's link requests: punching and direct paths, toward its link's address.

use super::*;
use idn_common::code::Code;

impl SiteManager {
    /// A machine's request about its link: punch towards it, or how its attempt went.
    pub(super) async fn link_request(&self, fp: &str, it: &Item) -> (u8, Vec<u8>) {
        let body: serde_json::Value = serde_json::from_slice(&it.payload).unwrap_or_default();
        match it.kind.as_str() {
            idn_link::punch::PUNCH => {
                let asked = body.get("addr").and_then(|a| a.as_str()).unwrap_or("");
                let Some(q) = self.port() else {
                    return wire::refused(
                        wire::ST_REFUSED,
                        Code::NotRunning.why("QUIC is off on this Site Manager"),
                    );
                };
                let Ok(local) = q.local_addr() else {
                    return wire::refused(
                        wire::ST_ERROR,
                        Code::Internal.why("the QUIC socket has no address"),
                    );
                };
                let Some(to) = idn_nat::punch::punch_target(asked, local) else {
                    return wire::refused(
                        wire::ST_REFUSED,
                        Code::BadRequest.why("not an address to punch towards"),
                    );
                };
                // Only towards the address the machine's link comes from (its router's
                // mapping, another port of it): any other would let a machine have this
                // Site Manager send to hosts of its choosing, inside its network too.
                // A refusal names both addresses and says the link stays as it is (the
                // machine's status shows it).
                let seen = self
                    .0
                    .online
                    .lock_ok()
                    .get(fp)
                    .and_then(|(l, _, _)| peer_ip(l));
                if let Err(why) = from_link_source(seen, to.ip()) {
                    return wire::refused(
                        wire::ST_REFUSED,
                        Code::NotAllowed
                            .why(format_args!("{why}; the link stays on the WebSocket")),
                    );
                }
                {
                    let now = std::time::Instant::now();
                    let mut p = self.0.punched.lock_ok();
                    if p.get(fp)
                        .is_some_and(|t| now.duration_since(*t) < idn_link::punch::PUNCH_MIN_GAP)
                    {
                        return wire::refused(
                            wire::ST_REFUSED,
                            Code::TooMany.why("asked too soon"),
                        );
                    }
                    p.retain(|_, t| now.duration_since(*t) < idn_link::punch::PUNCH_MIN_GAP);
                    p.insert(fp.to_owned(), now);
                }
                // The mapping as it is now (a router may have moved it since the offer).
                let public = match q.public_for_punch(local, to).await {
                    Ok(a) => a,
                    Err(e) => {
                        let why = Code::OutsideFailed.why(format_args!("STUN: {e}"));
                        return wire::refused(wire::ST_ERROR, why);
                    }
                };
                q.punch(to, self.link_timings().punch_window());
                let a = serde_json::json!({ "addr": public.to_string() });
                (wire::ST_OK, serde_json::to_vec(&a).unwrap_or_default())
            }
            idn_link::punch::RESULT => {
                // Room for a reason per address offered (up to nine) and hole punching's.
                let why = body
                    .get("why")
                    .and_then(|w| w.as_str())
                    .map(|w| w.chars().take(1000).collect::<String>());
                let ok = body.get("ok").and_then(|o| o.as_bool()).unwrap_or(false);
                if let Some((_, on, _)) = self.0.online.lock_ok().get_mut(fp) {
                    on.quic_error = if ok { None } else { why };
                }
                (wire::ST_OK, Vec::new())
            }
            // A direct link to a source on another machine (idn-link.md §L.4.6).
            idn_link::punch::DIRECT_ASK => self.direct_ask(fp, &body).await,
            // Its STUN servers, for a direct link's address (on QUIC no offer brings them).
            idn_link::punch::DIRECT_STUN => {
                let stun = self.reach_core().stun;
                (
                    wire::ST_OK,
                    serde_json::to_vec(&serde_json::json!({ "stun": stun })).unwrap_or_default(),
                )
            }
            // An alert of a machine with no trust connection (idn-site-manager.md §SM.7.1).
            idn_link::alert::KIND => {
                self.link_notice(fp, &it.payload, "idn_node_alert", |a, fp, m| {
                    Ok(a.take_alert(fp, m))
                })
                .await
            }
            // A crash report of one (idn-node.md §N.16).
            idn_link::crash::KIND => {
                self.link_notice(fp, &it.payload, "idn_node_crash", |a, fp, m| {
                    a.take_crash_report(fp, m)
                })
                .await
            }
            // The machine leaves the site (idn-link.md §L.4.4): as its `idn_leave` on the
            // trust connection, its certificates revoked and the machine free to join
            // again; the authority's `Left` marks its record and closes this link.
            idn_link::machine::client::LEAVE => match self.0.authority.leave(fp) {
                Ok(()) => (wire::ST_OK, Vec::new()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.machine_left(fp);
                    (wire::ST_OK, Vec::new())
                }
                Err(e) => wire::refused(wire::ST_ERROR, e),
            },
            _ => (wire::ST_UNKNOWN, Vec::new()),
        }
    }
}

impl SiteManager {
    /// An alert or a crash report (the element `name`) of the machine `fp` (its link's
    /// certificate says who it is) that came over its link: given to `take`, which takes it
    /// as one from its trust connection, at the same rate (false: over it), and answered
    /// once it is taken.
    async fn link_notice(
        &self,
        fp: &str,
        payload: &[u8],
        name: &str,
        take: fn(
            &idn_authority::Authority,
            &str,
            &idn_open_protocol::xml::Element,
        ) -> io::Result<bool>,
    ) -> (u8, Vec<u8>) {
        use idn_open_protocol::trust::proto::MAX_MESSAGE;
        if payload.len() > MAX_MESSAGE {
            let why = Code::TooLarge.why(format_args!("{MAX_MESSAGE} bytes at most"));
            return wire::refused(wire::ST_REFUSED, why);
        }
        let notice = std::str::from_utf8(payload)
            .ok()
            .and_then(idn_open_protocol::xml::parse)
            .filter(|m| m.name == name);
        let Some(notice) = notice else {
            return wire::refused(
                wire::ST_REFUSED,
                Code::BadRequest.why(format_args!("not {name}")),
            );
        };
        // (Written to disk: off the runtime's workers.)
        let (me, fp) = (self.clone(), fp.to_owned());
        let taken = tokio::task::spawn_blocking(move || {
            // (Revoked meanwhile, its link not closed yet: nothing of it is taken.)
            me.still_admitted(&fp)?;
            Ok::<_, &'static str>(take(&me.0.authority, &fp, &notice))
        })
        .await;
        match taken {
            Ok(Ok(Ok(true))) => (wire::ST_OK, Vec::new()),
            Ok(Ok(Ok(false))) => wire::refused(
                wire::ST_LATER,
                Code::TooMany.why("too many notices from this machine: try again later"),
            ),
            // (A bad name: never taken, however often it is sent.)
            Ok(Ok(Err(e))) if e.kind() == io::ErrorKind::InvalidInput => {
                wire::refused(wire::ST_REFUSED, Code::BadRequest.why(e))
            }
            Ok(Ok(Err(e))) => wire::refused(wire::ST_ERROR, e),
            Ok(Err(why)) => wire::refused(wire::ST_ERROR, Code::NotAllowed.why(why)),
            Err(_) => wire::refused(wire::ST_ERROR, Code::Internal.why("it couldn't be taken")),
        }
    }

    /// Machine `fp` asks for a direct path to the source at `to` (`IP:port`) on another
    /// machine of the site, from its public address `addr`: the machine with that address
    /// (by its trust connection's or its link's) is offered the path and answers with its
    /// own public address, which goes back (idn-link.md §L.4.6).
    pub(super) async fn direct_ask(&self, fp: &str, body: &serde_json::Value) -> (u8, Vec<u8>) {
        use idn_link::punch::{DIRECT_ASKS_PER_MINUTE, DIRECT_OFFER, DIRECT_WAIT};
        let refuse = |code: Code, why: &str| wire::refused(wire::ST_REFUSED, code.why(why));
        let Some(to) = body["to"]
            .as_str()
            .and_then(|t| t.parse::<SocketAddr>().ok())
            .filter(|t| t.port() >= 1024)
        else {
            return refuse(Code::BadRequest, "to: a source's IP:port");
        };
        let Some(addr) = body["addr"]
            .as_str()
            .and_then(|a| a.parse::<SocketAddr>().ok())
        else {
            return refuse(Code::BadRequest, "addr: this machine's public address");
        };
        // Only towards where this machine's link comes from (as for punching): the other
        // machine sends there, and nowhere a machine chooses.
        let seen = self
            .0
            .online
            .lock_ok()
            .get(fp)
            .and_then(|(l, _, _)| peer_ip(l));
        if let Err(why) = from_link_source(seen, addr.ip()) {
            return refuse(Code::NotAllowed, format!("{why}; no direct link").as_str());
        }
        {
            let now = std::time::Instant::now();
            let mut asks = self.0.direct_asks.lock_ok();
            asks.retain(|_, v| {
                v.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
                !v.is_empty()
            });
            let mine = asks.entry(fp.to_owned()).or_default();
            if mine.len() >= DIRECT_ASKS_PER_MINUTE as usize {
                return refuse(Code::TooMany, "too many direct links asked for this minute");
            }
            mine.push(now);
        }
        // Only towards a source the site's Discovery Server has at that address: nothing
        // else of another machine (a loopback-only service, a firewalled port) is reached.
        let Some(ds) = self.0.cfg.listen.discovery else {
            return refuse(
                Code::NotRunning,
                "this Site Manager has no Discovery Server to check sources against",
            );
        };
        let listed = tokio::task::spawn_blocking(move || {
            idn_open_protocol::discovery::ds::query_sources(ds, Duration::from_secs(1))
                .map(|v| {
                    v.iter().any(|s| {
                        s.socket_addr().is_some_and(|a| {
                            a.ip().to_canonical() == to.ip().to_canonical() && a.port() == to.port()
                        })
                    })
                })
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if !listed {
            return refuse(Code::NotFound, "no source of the site at that address");
        }
        // The machine with that address: on the LAN (its trust connection's), else linked.
        let ip = to.ip().to_canonical();
        let lan = self
            .0
            .authority
            .node_reports()
            .into_iter()
            .find(|r| r.fingerprint != fp && r.address.map(|a| a.to_canonical()) == Some(ip))
            .map(|r| r.fingerprint);
        let other = lan.or_else(|| {
            self.0
                .online
                .lock_ok()
                .iter()
                .find(|(f, (l, _, _))| f.as_str() != fp && peer_ip(l) == Some(ip))
                .map(|(f, _)| f.clone())
        });
        let Some(other) = other else {
            return wire::refused(
                wire::ST_ERROR,
                Code::NotFound.why("no machine of the site has that address"),
            );
        };
        let offer = serde_json::json!({
            "from": fp,
            "addr": addr.to_string(),
            "port": to.port(),
            "stun": self.reach_core().stun,
        });
        match self
            .remote_command(
                &other,
                DIRECT_OFFER,
                serde_json::to_vec(&offer).unwrap_or_default(),
                DIRECT_WAIT,
            )
            .await
        {
            Ok(answer) => answer,
            Err(e) => wire::refused(wire::ST_ERROR, e),
        }
    }
}

/// The address link `l` comes from (canonical: an IPv4 address mapped into IPv6 as
/// IPv4), the one rule for it: a QUIC link's remote is `IP:port`,
/// a WebSocket's the client's IP alone (a trusted proxy's forwarded address taken).
pub(super) fn peer_ip(l: &Link) -> Option<std::net::IpAddr> {
    l.remote
        .parse::<SocketAddr>()
        .map(|a| a.ip())
        .or_else(|_| l.remote.parse::<std::net::IpAddr>())
        .ok()
        .map(|ip| ip.to_canonical())
}

/// Whether a machine may have the Site Manager (or another machine) send towards `asked`,
/// the public address it says STUN saw: only when it is `seen`, the address its link comes
/// from ([`peer_ip`]), so nobody has packets sent to hosts of their choosing. Compared
/// canonically (an IPv4 address mapped into IPv6 is that IPv4 address). Refused: why, both
/// addresses named, for the machine's status. The usual cause is harmless: a machine on
/// the Site Manager's own network (or the same host) whose STUN server sees the site's
/// way out to the internet, where its link comes by a local address.
pub(super) fn from_link_source(
    seen: Option<std::net::IpAddr>,
    asked: std::net::IpAddr,
) -> Result<(), String> {
    let asked = asked.to_canonical();
    let Some(seen) = seen.map(|s| s.to_canonical()) else {
        return Err(format!(
            "{asked} (this machine as STUN saw it) can't be checked: the address its link \
             comes from isn't known"
        ));
    };
    if seen == asked {
        return Ok(());
    }
    // A private address (or loopback, link-local, an overlay's 100.64.0.0/10; IPv6 unique
    // local fc00::/7 and link-local fe80::/10): the link doesn't cross the internet.
    let local = match seen {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            v6.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    };
    let hint = if local {
        " (the link comes over a local network or a VPN: hole punching is for links across \
         the internet)"
    } else {
        ""
    };
    Err(format!(
        "{asked} (this machine as STUN saw it) isn't the address its link comes from \
         ({seen}), and only that one is punched to{hint}"
    ))
}
