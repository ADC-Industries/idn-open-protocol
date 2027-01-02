//! Finding the devices: mDNS asked (with known answers, backing off) and heard, each device's place kept.

use super::*;
use idn_open_protocol::discovery::ifaces::Returns;

/// A device's PTR heard this recently isn't resolved again.
pub(crate) const BROWSE_EVERY: Duration = Duration::from_secs(10);
/// The asking backs off from 1 s, doubling, to an hour (RFC 6762 §5.2; the
/// same query every 10 s with no known answers, every device's whole channel set back).
pub(crate) const ASK_FIRST: Duration = Duration::from_secs(1);
// Two minutes at most (an hour, and a device that only answers queries,
// never announcing, stayed unlisted that long); known answers keep it cheap.
pub(crate) const ASK_MOST: Duration = Duration::from_secs(120);
/// A device read this recently is a known answer; older, it answers queries again (its
/// mDNS keeping it listed while the reader is slow).
pub(crate) const KNOWN_FOR: Duration = Duration::from_secs(45);
/// A device that answered reads is kept this long after its last answer (three re-reads
/// missed), whatever mDNS says.
pub(crate) const ANSWERED_KEEPS: Duration = Duration::from_secs(90);
/// Channels asked for (only while a device refuses the channel reads).
pub(crate) const CHANNELS_EVERY: Duration = Duration::from_secs(30);

/// The devices heard by their PTR alone, whose SRV and TXT are asked for together: the
/// answers are waited for (600 ms), so what else was heard goes first. (Asked for after
/// each packet that named one, a flood of made-up names held up the real devices.)
#[derive(Default)]
struct ToAsk {
    names: Vec<String>,
    /// When the first of them was heard.
    since: Option<Instant>,
}

impl ToAsk {
    /// The most asked for at once.
    const MOST: usize = 32;
    /// How long they wait while more is heard.
    const WAIT: Duration = Duration::from_millis(250);

    /// `name` is to be asked for, unless it is already or there is no room.
    fn add(&mut self, name: String, now: Instant) {
        if self.names.len() < Self::MOST && !self.names.contains(&name) {
            self.names.push(name);
            self.since.get_or_insert(now);
        }
    }

    /// `name` isn't to be asked for any more: it said where it is, or that it goes.
    fn forget(&mut self, name: &str) {
        self.names.retain(|n| n != name);
        if self.names.is_empty() {
            self.since = None;
        }
    }

    /// The names, when they are to be asked for now: nothing else was heard (`quiet`), or
    /// they have waited long enough.
    fn due(&mut self, quiet: bool, now: Instant) -> Vec<String> {
        let waited = |t| now.saturating_duration_since(t) >= Self::WAIT;
        if quiet || self.since.is_some_and(waited) {
            self.since = None;
            std::mem::take(&mut self.names)
        } else {
            Vec::new()
        }
    }
}

/// How often it is said that answers were let go of.
const SAY_DROPPED_EVERY: Duration = Duration::from_secs(60);

/// Asks for `_netaudio-arc._udp` every 10 s and takes every answer heard on the mDNS port
/// (its own and others' asking): a device keeps its place while it answers; a goodbye
/// (TTL 0) drops it at once.
pub(crate) fn browse(
    ip: Ipv4Addr,
    devices: &Mutex<BTreeMap<String, Entry>>,
    heard: Option<mdns::Heard>,
    dropped: &std::sync::atomic::AtomicBool,
) {
    // The responses the program's responder hears (one socket on 5353);
    // without one, a listener of its own.
    let (mut socket, rx) = match heard {
        Some(h) => (h.socket, Some(h.rx)),
        None => match mdns::listener(ip) {
            Ok(s) => (std::sync::Arc::new(s), None),
            Err(e) => {
                idn_common::log::log_or_stderr(&format!(
                    "idn-aoip: network devices: can't look for them ({e})"
                ));
                return;
            }
        },
    };
    let kind = mdns::type_name("_netaudio-arc");
    let chan = mdns::type_name("_netaudio-chan");
    let mut next = Instant::now();
    // How often the devices are asked: from ASK_FIRST, doubling, up to a cap that depends
    // on whether every listed device answers.
    let mut every = idn_common::backoff::Backoff::new(ASK_FIRST, ASK_MOST);
    let mut chan_next = Instant::now() + CHANNELS_EVERY;
    let mut failed_resolves: std::collections::HashMap<String, Instant> = Default::default();
    let mut to_ask = ToAsk::default();
    // Answers let go of, as last said, and when.
    let mut said: (u64, Option<Instant>) = (0, None);
    let mut buf = vec![0u8; 9000];
    let (mut card, mut again) = (Returns::watch(&[ip]), false);
    loop {
        let now = Instant::now();
        // The card came back: a listener of its own joins the group anew, tried until it has,
        // and the devices are asked at once. (The responder looks after its own socket.)
        again |= rx.is_none() && card.came_back();
        if again && let Ok(s) = mdns::listener(ip) {
            (socket, again) = (std::sync::Arc::new(s), false);
            every.reset();
            next = now;
        }
        if dropped.swap(false, std::sync::atomic::Ordering::Relaxed) {
            every.reset();
            next = next.min(now + ASK_FIRST);
        }
        if now >= next {
            // The devices that answer reads given as known answers: only new ones (and
            // changed ones, by their own announcements) answer.
            let known: Vec<dns::Record> = devices
                .lock_ok()
                .iter()
                .filter(|(_, e)| {
                    e.answered_at
                        .is_some_and(|t| now.duration_since(t) < KNOWN_FOR)
                })
                .map(|(n, _)| {
                    let mut inst = vec![n.clone()];
                    inst.extend(kind.iter().cloned());
                    dns::Record {
                        name: kind.clone(),
                        rtype: dns::TYPE_PTR,
                        class: dns::CLASS_IN,
                        ttl: 4500,
                        data: dns::RData::Ptr(inst),
                    }
                })
                .take(64)
                .collect();
            mdns::send(
                &socket,
                &mdns::query_with_known(&[(kind.clone(), dns::TYPE_PTR)], &known),
                None,
            );
            // Under a minute while a listed device doesn't answer reads (it stays listed by
            // mDNS alone; it dropped out every ~2 min).
            let unread = devices.lock_ok().values().any(|e| {
                e.seen.is_some()
                    && e.answered_at
                        .is_none_or(|t| now.duration_since(t) >= UNSEEN)
            });
            every.set_max(if unread { UNSEEN / 2 } else { ASK_MOST });
            next = now + every.next();
        }
        // The channels, only while a device refuses its channel reads (announced ones
        // are all that is listed of it).
        if now >= chan_next {
            chan_next = now + CHANNELS_EVERY;
            let refusing = devices
                .lock_ok()
                .values()
                // Answering its name but not its channel reads (not one that doesn't
                // answer at all: before, every device's whole channel set each 30 s).
                .any(|e| e.error.is_some() && e.answered_at.is_some_and(|t| t.elapsed() < UNSEEN));
            if refusing {
                mdns::send(
                    &socket,
                    &dns::encode_query(0, &[(chan.clone(), dns::TYPE_PTR)], false),
                    None,
                );
            }
        }
        if let Some(rx) = &rx
            && said
                .1
                .is_none_or(|t| now.duration_since(t) >= SAY_DROPPED_EVERY)
        {
            let dropped = rx.dropped();
            if dropped > said.0 {
                idn_common::log::log_or_stderr(&format!(
                    "idn-aoip: network devices: {} mDNS answers passed over: more came than can be taken",
                    dropped - said.0
                ));
                said = (dropped, Some(now));
            }
        }
        // (With devices to ask for, only what has come already.)
        let wait = if to_ask.names.is_empty() {
            Duration::from_millis(250)
        } else {
            Duration::ZERO
        };
        let heard = match &rx {
            Some(rx) => match rx.recv_timeout(wait) {
                Ok(x) => Some(x),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(_) => return,
            },
            None => idn_common::net::recv_or_wait(&socket, &mut buf).and_then(|(n, from)| {
                match (dns::parse(&buf[..n]), from.ip()) {
                    (Some(m), IpAddr::V4(from)) => Some((m, from)),
                    _ => None,
                }
            }),
        };
        let quiet = heard.is_none();
        let mut found: Vec<(String, Seen)> = Vec::new();
        if let Some((m, from)) = heard.filter(|(m, _)| m.is_response()) {
            channels_announced(&m, &chan, from, devices);
            for (name, seen) in announced(&m, &kind, from) {
                match seen {
                    Some(Announced::Gone) => {
                        to_ask.forget(&name);
                        devices.lock_ok().remove(&name);
                        // A rename's new name looked for at once (its announcements may
                        // be lost, and the asking backed off).
                        dropped.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some(Announced::At(s)) => {
                        to_ask.forget(&name);
                        found.push((name, s));
                    }
                    // Its PTR alone: its SRV and TXT asked for, together with the others'
                    // and not one seen in the last 10 s (600 ms each, in turn, stalled the
                    // browse for minutes).
                    None => {
                        // One that failed to resolve in the last 10 s isn't asked again
                        // (once, each packet naming it held the browse 600 ms).
                        if failed_resolves
                            .get(&name)
                            .is_some_and(|t: &Instant| t.elapsed() < BROWSE_EVERY)
                        {
                            continue;
                        }
                        let mut d = devices.lock_ok();
                        match d.get_mut(&name) {
                            Some(e) if e.last_seen.is_some_and(|t| t.elapsed() < BROWSE_EVERY) => {
                                e.last_seen = Some(Instant::now());
                            }
                            _ => to_ask.add(name, Instant::now()),
                        }
                    }
                }
            }
        }
        let ask_for: Vec<(String, String)> = to_ask
            .due(quiet, Instant::now())
            .into_iter()
            .map(|n| (n, "_netaudio-arc".into()))
            .collect();
        if !ask_for.is_empty() {
            let answers = mdns::resolve_many(ip, &ask_for, Duration::from_millis(600));
            failed_resolves.retain(|_, t| t.elapsed() < BROWSE_EVERY);
            for ((name, _), r) in ask_for.into_iter().zip(answers) {
                match r {
                    Some(r) => found.push((name, seen_of(r.addr, &r.txt))),
                    None => {
                        if failed_resolves.len() < 1024 {
                            failed_resolves.insert(name, Instant::now());
                        }
                    }
                }
            }
        }
        if found.is_empty() {
            continue;
        }
        let mut d = devices.lock_ok();
        for (name, seen) in found {
            // At most MOST_DEVICES listed; a new one past that waits for room.
            if d.len() >= MOST_DEVICES && !d.contains_key(&name) {
                continue;
            }
            let e = d.entry(name).or_default();
            // A TXT-less answer keeps what an earlier one said (its protocol
            // version was lost and a modern device read the legacy way).
            let old = e.seen.clone();
            let keep = |v: Option<String>, f: fn(&Seen) -> Option<String>| {
                v.or_else(|| old.as_ref().and_then(f))
            };
            let seen = Seen {
                arc: seen.arc,
                maker: keep(seen.maker, |s| s.maker.clone()),
                model: keep(seen.model, |s| s.model.clone()),
                arc_version: keep(seen.arc_version, |s| s.arc_version.clone()),
            };
            if old.as_ref() != Some(&seen) {
                // Changed: read again soon, within the 1 s limit (once, a device answering
                // two ways was read at every packet); moved: at once.
                e.wanted = true;
                if old.as_ref().is_some_and(|s| s.arc != seen.arc) {
                    e.read_at = None;
                }
            }
            e.seen = Some(seen);
            e.last_seen = Some(Instant::now());
        }
    }
}

/// The most devices listed (a network's real ones are far fewer; a flood stops here).
pub(crate) const MOST_DEVICES: usize = 1024;

/// The transmit channels a response announces, kept with their devices (a device not
/// listed yet is left out; a goodbye drops the channel).
pub(crate) fn channels_announced(
    m: &dns::Message,
    chan: &dns::Name,
    from: Ipv4Addr,
    devices: &Mutex<BTreeMap<String, Entry>>,
) {
    let mut d = devices.lock_ok();
    for r in &m.records {
        let RData::Ptr(instance) = &r.data else {
            continue;
        };
        if !dns::name_eq(&r.name, chan) {
            continue;
        }
        let Some((channel, device)) = instance.first().and_then(|n| n.rsplit_once('@')) else {
            continue;
        };
        let Some(e) = d.get_mut(device) else { continue };
        if r.ttl == 0 {
            e.announced_tx.remove(channel);
            continue;
        }
        let res = mdns::resolved_from(m, instance, from);
        let id = res.as_ref().and_then(|res| {
            res.txt
                .iter()
                .find_map(|t| t.strip_prefix("id=").and_then(|v| v.trim().parse().ok()))
        });
        let factory = res.is_some_and(|r| r.txt.iter().any(|t| t == "default"));
        // Old ones out before the cap is reached (they were never pruned, a device past 512
        // stale names listed no new channel).
        if e.announced_tx.len() >= MOST_ANNOUNCED {
            e.announced_tx.retain(|_, (_, t, _)| t.elapsed() < UNSEEN);
        }
        if e.announced_tx.len() < MOST_ANNOUNCED || e.announced_tx.contains_key(channel) {
            let (had, was) = e
                .announced_tx
                .get(channel)
                .map_or((None, false), |(i, _, f)| (*i, *f));
            e.announced_tx.insert(
                channel.to_owned(),
                (id.or(had), Instant::now(), factory || was),
            );
        }
    }
}

/// What an answer says of an instance.
pub(crate) enum Announced {
    At(Seen),
    /// Its PTR with TTL 0: gone.
    Gone,
}

pub(crate) fn seen_of(arc: SocketAddr, txt: &[String]) -> Seen {
    let get = |k: &str| {
        txt.iter()
            .find_map(|t| t.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .map(str::to_owned)
    };
    Seen {
        arc,
        maker: get("mf"),
        model: get("model"),
        arc_version: get("arcp_vers"),
    }
}

/// The devices one response names: instance → where its ARC port is (`None`: only its
/// PTR came, its SRV to be asked for).
pub(crate) fn announced(
    m: &dns::Message,
    kind: &dns::Name,
    from: Ipv4Addr,
) -> Vec<(String, Option<Announced>)> {
    let mut out = Vec::new();
    for r in &m.records {
        let RData::Ptr(instance) = &r.data else {
            continue;
        };
        if !dns::name_eq(&r.name, kind) {
            continue;
        }
        let Some(name) = instance.first().cloned() else {
            continue;
        };
        if r.ttl == 0 {
            out.push((name, Some(Announced::Gone)));
            continue;
        }
        let at = mdns::resolved_from(m, instance, from)
            .map(|res| Announced::At(seen_of(res.addr, &res.txt)));
        out.push((name, at));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Devices named by their PTR alone are asked for together, once nothing else is heard
    /// or after a short wait; one that says where it is meanwhile isn't.
    #[test]
    fn lookups_wait_for_what_was_heard() {
        let t = Instant::now();
        let mut a = ToAsk::default();
        assert!(a.due(true, t).is_empty());
        for n in ["A", "B", "A", "C"] {
            a.add(n.into(), t);
        }
        a.forget("B");
        assert!(a.due(false, t + ToAsk::WAIT / 2).is_empty());
        assert_eq!(a.due(false, t + ToAsk::WAIT), ["A", "C"]);
        // A flood of names: so many at once, the wait counted from the first.
        for n in 0..1000 {
            a.add(format!("made up {n}"), t + Duration::from_millis(n));
        }
        assert_eq!(a.due(false, t + ToAsk::WAIT).len(), ToAsk::MOST);
        a.add("D".into(), t);
        assert_eq!(a.due(true, t), ["D"]);
        // All let go: the next one's wait starts anew.
        a.add("E".into(), t);
        a.forget("E");
        a.add("F".into(), t + ToAsk::WAIT);
        assert!(a.due(false, t + ToAsk::WAIT).is_empty());
    }
}
