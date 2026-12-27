//! The sessions' thread: the phones' requests and keepalives, and the sessions that end
//! (gone quiet, or their token no longer good).

use super::sessions::Proof;
use super::*;
use idn_open_protocol::trust::token::{self, TokenError};

/// What a phone holding a `control` token is told once the desk no longer takes them on
/// the flow (its `iem_control` off).
const CONTROL_REFUSED: &str = "a control token isn't taken on the IEM flow (the desk's iem_control): use an iem:<mix> or read token";

/// Why a session ended without a BYE.
enum Ended {
    /// No keepalive within the timeout.
    Quiet,
    /// Its token no longer holds: withdrawn (its user's "not before", revoked by its id),
    /// expired, or the machine no longer in its site.
    Token(TokenError),
    /// A `control` token, the desk no longer taking them on the flow.
    Control,
}

impl Ended {
    /// The `iem_phone_dropped` event's `reason` (§M.27).
    fn reason(&self) -> &'static str {
        match self {
            Ended::Quiet => "timeout",
            Ended::Token(_) | Ended::Control => "token",
        }
    }

    /// What the phone is told at once, as its next request would be answered: none when
    /// it went quiet (it isn't there to hear it).
    fn refusal(&self) -> Option<(Status, String)> {
        match self {
            Ended::Quiet => None,
            Ended::Token(e) => Some((Status::TokenRefused, e.to_string())),
            Ended::Control => Some((Status::NotAllowed, CONTROL_REFUSED.to_owned())),
        }
    }
}

/// Why checked claims `c` no longer hold on `check` (`None`: they still do), as a refused
/// token is told: expired, the machine in no site, or withdrawn.
fn lapsed(check: &TokenCheck, c: &Claims) -> Option<TokenError> {
    if check.recheck(c) {
        return None;
    }
    Some(if c.exp + token::SKEW < idn_common::epoch::secs() {
        TokenError::Expired
    } else if !check.available() {
        TokenError::NoSite
    } else {
        TokenError::Revoked
    })
}

/// The sessions' thread: requests and keepalives; sessions that went quiet, and
/// tokens no longer valid, end.
pub(super) fn serve(sh: &Arc<Shared>, sock: &UdpSocket) {
    let mut buf = vec![0u8; wire::MAX_PACKET + 1];
    let mut swept = Instant::now();
    while !sh.stop.load(Ordering::Relaxed) {
        // (Windows says a phone's port closed as an error on the next receive: none here.)
        if let Some((n, from)) = idn_common::net::recv_or_wait(sock, &mut buf)
            && let Some(p) = wire::parse(&buf[..n])
        {
            handle(sh, sock, &buf[..n], p, from);
        }
        let now = Instant::now();
        let since = now.saturating_duration_since(swept);
        if since >= Duration::from_millis(100) {
            swept = now;
            // A sweep this late: the desk itself wasn't running (its process stopped and
            // continued, as a debugger or a paused machine does), so no phone could be
            // heard meanwhile; each gets a whole timeout again from now rather than being
            // dropped as quiet for time the desk was asleep.
            if since >= SWEEP_STALL {
                for x in sh.iem.sessions.lock_ok().map.values_mut() {
                    x.last = now;
                }
            }
            sweep(sh, sock);
        }
    }
}

/// A gap this long between the sessions' sweeps (due every 100 ms) means the desk itself
/// was not running: a phone keeps its session alive every second, and is let go after
/// five without one.
const SWEEP_STALL: Duration = Duration::from_secs(1);

/// Sessions not renewed within the timeout, or whose token no longer holds (checked again
/// every [`TOKEN_RECHECK`]; a `control` one: also once the desk's `iem_control` is off),
/// end.
fn sweep(sh: &Shared, sock: &UdpSocket) {
    let hub = &sh.iem;
    let control_ok = sh.said.settings().iem_control;
    let mut s = hub.sessions.lock_ok();
    // The subscribe rate table: addresses not heard from for a second go.
    let now = Instant::now();
    s.per_ip
        .retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(1));
    s.prune_grants(now);
    let timeout = hub.cfg.timeout;
    s.refused.retain(|_, r| now.duration_since(r.3) < timeout);
    // Sessions that went quiet or whose token no longer holds, and why.
    let gone: Vec<(u64, Ended)> = s
        .map
        .iter_mut()
        .filter_map(|(client, x)| {
            if now.duration_since(x.last) >= timeout {
                return Some((*client, Ended::Quiet));
            }
            if now.duration_since(x.checked) >= TOKEN_RECHECK {
                x.checked = now;
                if let (Some(c), Some(t)) = (&x.claims, &hub.tokens)
                    && let Some(e) = lapsed(t, c)
                {
                    return Some((*client, Ended::Token(e)));
                }
            }
            // A control token taken while the desk allowed it: ends once it no longer does.
            (!control_ok && x.claims.is_some() && matches!(x.who.scope, Scope::Control))
                .then_some((*client, Ended::Control))
        })
        .collect();
    let ended: Vec<(u64, Session, Ended)> = gone
        .into_iter()
        .filter_map(|(client, why)| s.map.remove(&client).map(|x| (client, x, why)))
        .collect();
    if ended.is_empty() {
        return;
    }
    hub.sessions_changed(&s);
    drop(s);
    dropped(sh, sock, ended);
}

/// Sessions ended without a BYE (each one's client id, its session and why), already out
/// of the sessions and of where the frames go: each in the audit and a typed event
/// (§M.27); a phone whose token was the cause told at once, and its KEEPALIVEs answered
/// the same way for a while (its SUBSCRIBEs are refused by the token's check); the
/// state's list of phones changed.
fn dropped(sh: &Shared, sock: &UdpSocket, ended: Vec<(u64, Session, Ended)>) {
    if ended.is_empty() {
        return;
    }
    for (client, x, why) in ended {
        sh.audit_iem(&x.who, "iem_session_end", client, None);
        // A typed event: a phone that stopped renewing its session (out of the Wi-Fi's
        // reach, its app stopped), or whose token no longer holds (withdrawn, expired).
        let peer = x.addr;
        let whose = if x.who.name.is_empty() {
            peer.to_string()
        } else {
            format!("{} ({peer})", x.who.name)
        };
        let phone = match &x.playing {
            Some(m) => format!("IEM phone {whose} of mix {m}"),
            None => format!("IEM phone {whose}"),
        };
        let text = match &why {
            Ended::Quiet => format!("{phone} dropped: no keepalive"),
            Ended::Token(e) => format!("{phone} dropped: {e}"),
            Ended::Control => {
                format!("{phone} dropped: control tokens are no longer taken on the IEM flow")
            }
        };
        sh.events.emit(
            "iem_phone_dropped",
            "warning",
            &text,
            json!({"mix": x.playing, "peer": peer.to_string(),
                   "client": format!("{client:016x}"), "user": x.who.user,
                   "reason": why.reason(), "error": why.refusal().map(|(_, m)| m)}),
        );
        // (Told after the event: by the time the phone hears, the desk has said it.)
        if let Some((status, msg)) = why.refusal() {
            sh.iem.reply(sock, peer, client, status, &msg);
            let mut s = sh.iem.sessions.lock_ok();
            if s.refused.len() < MAX_SESSIONS {
                s.refused
                    .insert(client, (peer, status, msg, Instant::now()));
            }
        }
    }
    // (A listener gone changes the state's list of phones.)
    sh.version.bump();
}

/// Packet `b` of a phone's, read as `p`: nothing done for one without its session's key, or
/// seen before.
fn handle(sh: &Arc<Shared>, sock: &UdpSocket, b: &[u8], p: Packet, from: SocketAddr) {
    let hub = &sh.iem;
    let (client, count, subscribing) = match &p {
        Packet::Subscribe(s) => (s.client, s.count, true),
        Packet::Keepalive { client, count, .. } | Packet::Bye { client, count, .. } => {
            (*client, *count, false)
        }
        Packet::Audio(_) | Packet::Reply(_) => return,
    };
    let now = Instant::now();
    let proof = hub
        .sessions
        .lock_ok()
        .proof(b, (client, count), subscribing, from.ip(), now);
    match proof {
        Proof::Held => {}
        Proof::Busy => {
            let why = "too many requests: try again in a second";
            return hub.reply(sock, from, client, Status::Busy, why);
        }
        Proof::Unknown => {
            // (In the audit too, as every refusal (idn-iem.md §I.5), a few a second.)
            if subscribing && hub.sessions.lock_ok().audit_refused(now) {
                let mut w = Who::host("?");
                w.peer = from.to_string();
                let why = "no key of this desk's for the session";
                sh.audit_iem(&w, "iem_subscribe", client, Some(why));
            }
            return hub.no_session(sock, from, client);
        }
        Proof::Again | Proof::Flood => return,
    }
    match p {
        Packet::Subscribe(req) => subscribe(sh, sock, req, from),
        Packet::Keepalive { client, .. } => {
            // The session renewed, and its token taken to be checked again (here, with
            // the sessions free).
            let (held, told) = {
                let mut s = hub.sessions.lock_ok();
                let held = s.map.get_mut(&client).filter(|x| x.addr == from).map(|x| {
                    let now = Instant::now();
                    x.last = now;
                    x.checked = now;
                    x.claims.clone()
                });
                // A session ended lately for its token: answered as it was told.
                let told = s
                    .refused
                    .get(&client)
                    .filter(|r| held.is_none() && r.0 == from)
                    .map(|r| (r.1, r.2.clone()));
                (held, told)
            };
            let Some(claims) = held else {
                match told {
                    Some((status, msg)) => hub.reply(sock, from, client, status, &msg),
                    None => hub.reply(sock, from, client, Status::Unknown, "subscribe again"),
                }
                return;
            };
            // Its token checked again at each keepalive: one no longer holding (withdrawn,
            // expired) ends the session now, the phone told why.
            let refused = claims
                .as_ref()
                .zip(hub.tokens.as_ref())
                .and_then(|(c, t)| lapsed(t, c));
            let Some(e) = refused else {
                hub.reply(sock, from, client, Status::Ok, "");
                return;
            };
            let gone = {
                let mut s = hub.sessions.lock_ok();
                // (The same session still: not one subscribed again meanwhile.)
                let same = s
                    .map
                    .get(&client)
                    .is_some_and(|x| x.addr == from && x.claims == claims);
                let gone = same.then(|| s.map.remove(&client)).flatten();
                if gone.is_some() {
                    hub.sessions_changed(&s);
                }
                gone
            };
            // (Not the same: the sweep ended it and told the phone, or the phone subscribed
            // again meanwhile and was answered.)
            if let Some(x) = gone {
                dropped(sh, sock, vec![(client, x, Ended::Token(e))]);
            }
        }
        Packet::Bye { client, .. } => {
            let gone = {
                let mut s = hub.sessions.lock_ok();
                let mine = s.map.get(&client).is_some_and(|x| x.addr == from);
                let gone = mine.then(|| s.map.remove(&client)).flatten();
                if gone.is_some() {
                    hub.sessions_changed(&s);
                }
                gone
            };
            if let Some(x) = gone {
                sh.audit_iem(&x.who, "iem_session_end", client, None);
                // (A listener gone changes the state's list of phones.)
                sh.version.bump();
            }
        }
        Packet::Audio(_) | Packet::Reply(_) => {}
    }
}

fn subscribe(sh: &Arc<Shared>, sock: &UdpSocket, req: wire::Subscribe, from: SocketAddr) {
    let hub = &sh.iem;
    let client = req.client;
    let refuse = |status: Status, msg: &str| {
        hub.reply(sock, from, client, status, msg);
    };
    // Who: as it asked the desk's API for its key.
    let holder = {
        let s = hub.sessions.lock_ok();
        s.grants
            .get(&client)
            .map(|g| (g.who.clone(), g.key.clone()))
    };
    let Some((mut who, key)) = holder else {
        return;
    };
    who.peer = from.to_string();
    let claims = who.token.clone();
    // Refused: in the audit, a few a second at most.
    let audited = |status: Status, msg: &str| {
        if hub.sessions.lock_ok().audit_refused(Instant::now()) {
            sh.audit_iem(&who, "iem_subscribe", client, Some(msg));
        }
        refuse(status, msg);
    };
    if req.flags & (wire::WANT_UNICAST | wire::WANT_MULTICAST) == 0 {
        return audited(Status::Bad, "what it wants: unicast or multicast");
    }
    // A token from the network (an IEM mix's, read or control), holding still; this
    // machine needs none.
    match (&claims, &hub.tokens) {
        (None, _) if from.ip().is_loopback() && hub.cfg.trust_loopback => {}
        (None, _) => {
            return audited(
                Status::TokenNeeded,
                "a site token (iem:<mix>, read or control) is needed",
            );
        }
        (Some(_), None) => {
            return audited(
                Status::TokenRefused,
                "this desk takes no site tokens (its machine is in no site)",
            );
        }
        (Some(c), Some(check)) => {
            if let Some(e) = lapsed(check, c) {
                return audited(Status::TokenRefused, &e.to_string());
            }
        }
    }
    // A `control` token over the flow only when the desk allows it (an
    // option, off by default). This machine's own requests carry none.
    if claims.is_some() && matches!(who.scope, Scope::Control) && !sh.said.settings().iem_control {
        sh.audit_iem(
            &who,
            "iem_subscribe",
            client,
            Some("control token, not allowed here"),
        );
        return refuse(Status::NotAllowed, CONTROL_REFUSED);
    }
    let listen = matches!(who.scope, Scope::Read | Scope::Control | Scope::Iem(_));
    if !listen {
        sh.audit_iem(&who, "iem_subscribe", client, Some("a bus token"));
        return refuse(Status::NotAllowed, "a bus token can't take the IEM flow");
    }
    let mut s = hub.sessions.lock_ok();
    let fresh = !s.map.contains_key(&client);
    // A session moves to another address (a phone that roamed) with its key alone: a
    // SUBSCRIBE of its own sent again from elsewhere is dropped by its count.
    let moved = s.map.get(&client).map(|x| x.addr).filter(|a| *a != from);
    let was_unicast = s
        .map
        .get(&client)
        .is_some_and(|x| x.flags & wire::WANT_UNICAST != 0);
    if req.flags & wire::WANT_UNICAST != 0 && !was_unicast && s.unicast() >= hub.cfg.max_phones {
        drop(s);
        sh.audit_iem(&who, "iem_subscribe", client, Some("full"));
        return refuse(
            Status::Full,
            &format!("the desk sends to {} phones already", hub.cfg.max_phones),
        );
    }
    // (Not this machine's own.)
    let here = s
        .map
        .iter()
        .filter(|(c, x)| **c != client && x.addr.ip() == from.ip())
        .count();
    let most = hub.cfg.phones_per_address;
    if !from.ip().is_loopback() && here >= most {
        drop(s);
        sh.audit_iem(
            &who,
            "iem_subscribe",
            client,
            Some("too many of one address"),
        );
        return refuse(
            Status::Full,
            &format!("the desk sends to {most} phones of this address already"),
        );
    }
    if fresh && s.map.len() >= MAX_SESSIONS {
        drop(s);
        sh.audit_iem(&who, "iem_subscribe", client, Some("too many sessions"));
        return refuse(Status::Full, "too many sessions");
    }
    // A renewed session keeps the mix it said it plays while its token allows it.
    let before = s.map.get(&client).and_then(|x| x.playing.clone());
    let playing = match &who.scope {
        Scope::Iem(mine) => before
            .filter(|p| mine.contains(p))
            .or_else(|| mine.first().cloned()),
        _ => before,
    };
    s.refused.remove(&client);
    let old = s.map.insert(
        client,
        Session {
            addr: from,
            key,
            flags: req.flags,
            who: who.clone(),
            playing,
            claims,
            last: Instant::now(),
            checked: Instant::now(),
        },
    );
    // (Where the frames go changes with a new session, an address or what it wants.)
    if old.is_none_or(|x| x.addr != from || x.flags != req.flags) {
        hub.sessions_changed(&s);
    }
    drop(s);
    if fresh {
        sh.audit_iem(&who, "iem_subscribe", client, None);
    } else if let Some(old) = moved {
        sh.audit.record(
            &who,
            "iem_session_moved",
            &json!({"client": format!("{client:016x}"), "from": old.to_string()}),
            None,
        );
    }
    hub.reply(sock, from, client, Status::Ok, "");
    // (A new listener changes the state's list of phones.)
    sh.version.bump();
}
