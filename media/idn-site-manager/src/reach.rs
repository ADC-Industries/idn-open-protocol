//! The two ways a machine reaches its Site Manager, behind one layer (E9,
//! idn-site-manager.md §SM.7.6): the LAN trust connection (its Node's report and
//! `idn_node_set`, idn-node.md §N.11.2) and the link (its record, its values and its
//! items, idn-link.md). What the site reaches now is one list ([`presence`], joined by
//! fingerprint), and which way an operation takes is decided in one place
//! ([`Reach::way_for`]). A feature that reaches machines is written once on top of it,
//! never twice (once per way).

use crate::site_settings::Scope;
use std::collections::BTreeMap;
use std::time::Duration;

/// A way a machine reaches the Site Manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// The LAN trust connection, where its Node reports.
    Trust,
    /// The link.
    Link,
}

impl Way {
    /// Its name as the API and the audit say it (`via`): `lan` or `link`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Way::Trust => "lan",
            Way::Link => "link",
        }
    }
}

/// What goes to a machine, for choosing its way ([`Reach::way_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// Its settings (§SM.5.3): the link first (its `idn.config` also carries the CRL, the
    /// site's options and the link's addresses, which a change of the tunnel's address
    /// must reach); the trust connection for a Node with no link (`site_settings`).
    Settings,
    /// An update or a rollback (§SM.9): the trust connection first (its pieces come from
    /// the LAN API's port, and the machine says there how it goes), else the link, where
    /// it is held until the machine connects (a machine with a link record need not be
    /// connected now).
    Update,
    /// A command (identify, restart a service; `crate::machine_ops`): the trust
    /// connection first (on the LAN, its answer straight back), else the link.
    Command,
    /// Its logs (`crate::machine_ops`): the trust connection first (the Site Manager keeps
    /// them as a snapshot there), else the link.
    Logs,
}

/// One machine as the site reaches it now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reach {
    /// Its fingerprint.
    pub fingerprint: String,
    /// Its name: the link record's, else as enrolled.
    pub name: String,
    /// Its tags (the link record's; none without one).
    pub tags: BTreeMap<String, String>,
    /// Its Node reports on the trust connection now (it takes `idn_node_set`).
    pub trust: bool,
    /// Connected on the link now.
    pub link: bool,
    /// It has a link record (not revoked): what goes on the link can wait there until it
    /// connects (an update), connected now or not.
    pub held: bool,
}

impl Reach {
    /// Whether it is reached `way` now.
    pub(crate) fn on(&self, way: Way) -> bool {
        match way {
            Way::Trust => self.trust,
            Way::Link => self.link,
        }
    }

    /// The way `purpose` takes to it now (see [`Purpose`]); `None`: not reached.
    pub(crate) fn way_for(&self, purpose: Purpose) -> Option<Way> {
        self.ways_for(purpose).first().copied()
    }

    /// The ways `purpose` may take to it now, in the order they are tried ([`deliver`]:
    /// the first that answers decides, one that doesn't answer passes it to the next;
    /// a lab check). An update is held for the link of a machine the link knows but
    /// doesn't reach now only when no other way reaches it: held there after the LAN gave
    /// no answer, a machine that took it on the LAN (its answer lost) would be offered it
    /// twice.
    pub(crate) fn ways_for(&self, purpose: Purpose) -> Vec<Way> {
        let order = match purpose {
            Purpose::Settings => [Way::Link, Way::Trust],
            Purpose::Update | Purpose::Command | Purpose::Logs => [Way::Trust, Way::Link],
        };
        let mut ways: Vec<Way> = order.into_iter().filter(|w| self.on(*w)).collect();
        if ways.is_empty() && purpose == Purpose::Update && self.held {
            ways.push(Way::Link);
        }
        ways
    }

    /// Whether a settings scope applies to it (the site: every machine; a tag; itself),
    /// by the one settings store's rule ([`Scope::applies_to`]).
    pub(crate) fn in_scope(&self, scope: &Scope) -> bool {
        scope.applies_to(&self.fingerprint, &self.tags)
    }
}

/// What the trust connection knows of a machine, for [`presence_of`].
#[derive(Debug, Clone, Default)]
pub(crate) struct TrustSeen {
    /// Its fingerprint.
    pub fingerprint: String,
    /// Its name as enrolled (or as its report says).
    pub name: String,
    /// Its Node reports on the trust connection now.
    pub reporting: bool,
    /// Revoked (never reached, on either way).
    pub revoked: bool,
}

/// What the link knows of a machine, for [`presence`].
#[derive(Debug, Clone, Default)]
pub(crate) struct LinkSeen {
    /// Its fingerprint.
    pub fingerprint: String,
    /// Its record's name.
    pub name: String,
    /// Its record's tags.
    pub tags: BTreeMap<String, String>,
    /// Connected on the link now.
    pub online: bool,
    /// Revoked (never reached).
    pub revoked: bool,
}

/// Every machine of the site the Site Manager reaches now or can hold things for, once, by
/// fingerprint ([`presence_of`]): the site authority's devices, reporting on the trust
/// connection when their Node does (`node_online`), and the link's machines (`link`: its
/// records, connected now or not).
pub(crate) fn presence(
    devices: &[idn_authority::EnrolledDevice],
    node_online: impl Fn(&str) -> bool,
    link: &[LinkSeen],
) -> Vec<Reach> {
    let trust: Vec<TrustSeen> = devices
        .iter()
        .map(|d| TrustSeen {
            fingerprint: d.fingerprint.clone(),
            name: d.name.clone(),
            reporting: d.online && node_online(&d.fingerprint),
            revoked: d.revoked,
        })
        .collect();
    presence_of(&trust, link)
}

/// The one join of the two ways, by fingerprint: each machine (not revoked on either side)
/// that reports on the trust connection or has a link record, once, with both ways; its
/// name and tags the link record's when it has one. In the trust side's order, then the
/// link's own. A machine on neither now (a record of a machine offline) is listed with
/// `held` only: no way but an update's ([`Reach::way_for`]) takes it.
pub(crate) fn presence_of(trust: &[TrustSeen], link: &[LinkSeen]) -> Vec<Reach> {
    let seen = |fp: &str| link.iter().find(|l| l.fingerprint == fp && !l.revoked);
    let revoked = |fp: &str| {
        trust.iter().any(|t| t.fingerprint == fp && t.revoked)
            || link.iter().any(|l| l.fingerprint == fp && l.revoked)
    };
    let mut out: Vec<Reach> = Vec::new();
    for t in trust.iter().filter(|t| !revoked(&t.fingerprint)) {
        if out.iter().any(|r| r.fingerprint == t.fingerprint) {
            continue;
        }
        let l = seen(&t.fingerprint);
        let r = Reach {
            fingerprint: t.fingerprint.clone(),
            name: l
                .map(|l| l.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| t.name.clone()),
            tags: l.map(|l| l.tags.clone()).unwrap_or_default(),
            trust: t.reporting,
            link: l.is_some_and(|l| l.online),
            held: l.is_some(),
        };
        if r.trust || r.held {
            out.push(r);
        }
    }
    for l in link.iter().filter(|l| !revoked(&l.fingerprint)) {
        if out.iter().any(|r| r.fingerprint == l.fingerprint) {
            continue;
        }
        out.push(Reach {
            fingerprint: l.fingerprint.clone(),
            name: l.name.clone(),
            tags: l.tags.clone(),
            trust: false,
            link: l.online,
            held: true,
        });
    }
    out
}

/// How long a Node's trust connection may go without a report and still count as reaching
/// it, by default, seconds (`IDN_NODE_SILENT_S`): a Node reports at least every 30 s, so
/// two reports missed and some.
pub const NODE_SILENT_DEFAULT_S: u64 = 75;

/// How long a Node's trust connection may go without a report and still count as reaching
/// it: `IDN_NODE_SILENT_S` (at least 10), else [`NODE_SILENT_DEFAULT_S`].
pub(crate) fn node_silent_limit() -> Duration {
    let secs = idn_common::switches::value("IDN_NODE_SILENT_S")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s >= 10)
        .unwrap_or(NODE_SILENT_DEFAULT_S);
    Duration::from_secs(secs)
}

/// Whether machine `fp`'s Node reports on its trust connection now: a session open and a
/// report on it within [`node_silent_limit`]. A session that has said nothing for longer
/// doesn't count: a LAN cut one way or both kept its session listed for minutes (TCP holds
/// it while what was sent on it waits to be acknowledged), and every offer and setting
/// waited out its time there first, again and again (a lab check: 198 s since its last
/// report).
pub(crate) fn node_reporting(a: &idn_authority::Authority, fp: &str) -> bool {
    a.node_report_age(fp)
        .is_some_and(|age| age <= node_silent_limit())
}

/// How one try on one way went ([`deliver`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tried<T> {
    /// The machine took it (with its answer).
    Taken(T),
    /// The machine answered no (why): the other way would be told the same.
    Refused(String),
    /// No answer that way (why): not reached on it (`sent` false), or sent and no answer
    /// in time (`sent` true: it may have taken it, its answer lost).
    NoAnswer { why: String, sent: bool },
}

/// A way's error as a try: no answer. None in time means it went out (the machine may
/// have it); not connected, or a connection that failed, means it is tried the other way
/// as one that never arrived.
pub fn no_answer<T>(e: &std::io::Error) -> Tried<T> {
    Tried::NoAnswer {
        why: e.to_string(),
        sent: e.kind() == std::io::ErrorKind::TimedOut,
    }
}

/// Delivers by `ways` in order (a machine's [`Reach::ways_for`]), `on` trying one: the
/// first way that answers (taken or refused) decides, and is returned with how it went; one
/// that doesn't answer passes it to the next (a link that doesn't answer before it is
/// declared dead, a LAN cut off: a lab check). No way answered: `None`, and no
/// answer with every way's why, `sent` if it went out on any (then it may have been taken,
/// its answer lost: unanswered, not refused).
pub fn deliver<W: Clone, T>(
    ways: &[W],
    mut on: impl FnMut(&W) -> Tried<T>,
) -> (Option<W>, Tried<T>) {
    let mut why: Vec<String> = Vec::new();
    let mut sent = false;
    for w in ways {
        match on(w) {
            Tried::NoAnswer { why: y, sent: s } => {
                why.push(y);
                sent |= s;
            }
            answered => return (Some(w.clone()), answered),
        }
    }
    let why = if why.is_empty() {
        "not reached either way now".to_owned()
    } else {
        why.join("; ")
    };
    (None, Tried::NoAnswer { why, sent })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(fp: &str, online: bool, revoked: bool) -> idn_authority::EnrolledDevice {
        idn_authority::EnrolledDevice {
            fingerprint: fp.into(),
            name: format!("dev-{fp}"),
            kind: "output".into(),
            revoked,
            online,
            relay: false,
        }
    }

    fn seen(fp: &str, online: bool) -> LinkSeen {
        LinkSeen {
            fingerprint: fp.into(),
            name: format!("link-{fp}"),
            tags: BTreeMap::from([("plant".to_owned(), "PD".to_owned())]),
            online,
            revoked: false,
        }
    }

    /// One list of who is reached which way, and one rule for each purpose's way.
    #[test]
    fn one_presence_and_one_rule() {
        let devices = [
            device("both", true, false),
            device("lan", true, false),
            device("app", true, false),
            device("gone", true, true),
            device("off", false, false),
        ];
        // `app` is connected but no Node reports there.
        let node = |fp: &str| fp != "app";
        let link = [
            seen("both", true),
            seen("only", true),
            seen("gone", true),
            seen("away", false),
        ];
        let r = presence(&devices, node, &link);
        let fps: Vec<&str> = r.iter().map(|m| m.fingerprint.as_str()).collect();
        assert_eq!(fps, ["both", "lan", "only", "away"]);
        let both = &r[0];
        assert!(both.on(Way::Trust) && both.on(Way::Link));
        assert_eq!(both.name, "link-both", "the link record's name");
        assert_eq!(both.way_for(Purpose::Settings), Some(Way::Link));
        let lan = &r[1];
        assert_eq!((lan.name.as_str(), lan.tags.len()), ("dev-lan", 0));
        assert_eq!(lan.way_for(Purpose::Settings), Some(Way::Trust));
        assert_eq!(r[2].way_for(Purpose::Settings), Some(Way::Link));
        // Updates, commands and logs: the trust connection first; an update waits on the
        // link for a machine it knows but doesn't reach now, nothing else does.
        for p in [Purpose::Update, Purpose::Command, Purpose::Logs] {
            assert_eq!(both.way_for(p), Some(Way::Trust), "{p:?}");
            assert_eq!(r[2].way_for(p), Some(Way::Link), "{p:?}");
        }
        let away = &r[3];
        assert!(away.held && !away.link && !away.trust);
        assert_eq!(away.way_for(Purpose::Update), Some(Way::Link));
        for p in [Purpose::Settings, Purpose::Command, Purpose::Logs] {
            assert_eq!(away.way_for(p), None, "{p:?}");
        }
        assert_eq!(lan.way_for(Purpose::Update), Some(Way::Trust));
        // Scopes.
        let scope = |t: &str| Scope::parse(t).unwrap();
        assert!(both.in_scope(&scope("site")) && both.in_scope(&scope("tag:plant=PD")));
        assert!(both.in_scope(&scope("machine:both")) && !both.in_scope(&scope("machine:lan")));
        assert!(!lan.in_scope(&scope("tag:plant=PD")));
        assert!(
            !lan.in_scope(&scope("output:Program")),
            "an output isn't a machine"
        );
    }

    /// The ways in order, each tried until one answers (a lab check): no answer on
    /// one passes it to the next; a take or a refusal decides; none answering says whether
    /// it went out.
    #[test]
    fn delivered_the_other_way_when_one_doesnt_answer() {
        let both = Reach {
            fingerprint: "m".into(),
            trust: true,
            link: true,
            held: true,
            ..Default::default()
        };
        assert_eq!(both.ways_for(Purpose::Settings), [Way::Link, Way::Trust]);
        assert_eq!(both.ways_for(Purpose::Update), [Way::Trust, Way::Link]);
        // A link record not connected: an update waits there only when nothing else
        // reaches the machine.
        let lan_held = Reach {
            link: false,
            ..both.clone()
        };
        assert_eq!(lan_held.ways_for(Purpose::Update), [Way::Trust]);
        let held = Reach {
            trust: false,
            link: false,
            ..both.clone()
        };
        assert_eq!(held.ways_for(Purpose::Update), [Way::Link]);
        assert!(held.ways_for(Purpose::Settings).is_empty());

        let mut tried = Vec::new();
        let (way, t) = deliver(&both.ways_for(Purpose::Settings), |w| {
            tried.push(*w);
            match w {
                Way::Link => Tried::NoAnswer {
                    why: "no answer in time".into(),
                    sent: true,
                },
                Way::Trust => Tried::Taken(7),
            }
        });
        assert_eq!((way, t), (Some(Way::Trust), Tried::Taken(7)));
        assert_eq!(tried, [Way::Link, Way::Trust]);
        // A refusal decides: the other way isn't tried.
        let (way, t) = deliver(&[Way::Trust, Way::Link], |w| match w {
            Way::Trust => Tried::<()>::Refused("installed already".into()),
            Way::Link => unreachable!("tried after a refusal"),
        });
        assert_eq!(way, Some(Way::Trust));
        assert_eq!(t, Tried::Refused("installed already".into()));
        // No way answered: whether it went out on one is said.
        let (way, t) = deliver(&[Way::Trust, Way::Link], |w| Tried::<()>::NoAnswer {
            why: format!("{w:?}"),
            sent: *w == Way::Trust,
        });
        assert_eq!(way, None);
        assert_eq!(
            t,
            Tried::NoAnswer {
                why: "Trust; Link".into(),
                sent: true
            }
        );
        let (way, t) = deliver::<Way, ()>(&[], |_| unreachable!("no way to try"));
        assert!(way.is_none() && matches!(t, Tried::NoAnswer { sent: false, .. }));
        // An error's kind: none in time went out, not connected didn't.
        let timed = std::io::Error::new(std::io::ErrorKind::TimedOut, "no answer");
        assert!(matches!(
            no_answer::<()>(&timed),
            Tried::NoAnswer { sent: true, .. }
        ));
        let gone = std::io::Error::new(std::io::ErrorKind::NotConnected, "not online");
        assert!(matches!(
            no_answer::<()>(&gone),
            Tried::NoAnswer { sent: false, .. }
        ));
    }
}
