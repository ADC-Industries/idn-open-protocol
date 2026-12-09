//! The two ways a machine reaches its Site Manager, behind one layer (E9,
//! idn-site-manager.md §SM.7.6): the LAN trust connection (its Node's report and
//! `idn_node_set`, idn-node.md §N.11.2) and the link (its record, its values and its
//! items, idn-link.md). What the site reaches now is one list ([`presence`], joined by
//! fingerprint), and which way an operation takes is decided in one place
//! ([`Reach::way_for`]). A feature that reaches machines is written once on top of it,
//! never twice (once per way).

use crate::site_settings::Scope;
use std::collections::BTreeMap;

/// A way a machine reaches the Site Manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// The LAN trust connection, where its Node reports.
    Trust,
    /// The link.
    Link,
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
        let order = match purpose {
            Purpose::Settings => [Way::Link, Way::Trust],
            Purpose::Update | Purpose::Command | Purpose::Logs => [Way::Trust, Way::Link],
        };
        // (An update may wait for a machine the link knows but doesn't reach now.)
        let reached = |w: Way| self.on(w) || (purpose == Purpose::Update && w == Way::Link && self.held);
        order.into_iter().find(|w| reached(*w))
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
    devices: &[idn_open_protocol::trust::EnrolledDevice],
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

#[cfg(test)]
mod tests {
    use super::*;

    fn device(fp: &str, online: bool, revoked: bool) -> idn_open_protocol::trust::EnrolledDevice {
        idn_open_protocol::trust::EnrolledDevice {
            fingerprint: fp.into(),
            name: format!("dev-{fp}"),
            kind: "output".into(),
            admin: false,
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
        assert!(!lan.in_scope(&scope("output:Program")), "an output isn't a machine");
    }
}
