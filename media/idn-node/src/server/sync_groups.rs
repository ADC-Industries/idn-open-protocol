//! Displays' sync groups (idn-extensions.md §E.14): what this machine's sending programs
//! need for each, and the floors that keep displays fed by several programs, here or on
//! other machines, at one delay.

use super::requests::Req;
use super::*;
use idn_open_protocol::node::sync_groups::{floors_element, needs_of};

/// A program's needs are forgotten this long after it last said them (it says them every
/// 5 s).
const FORGET_AFTER: Duration = Duration::from_secs(15);

/// The most groups taken from a program, and carried for the machine: the first by name.
const GROUPS_MOST: usize = 64;

/// The longest need or floor, ms.
const MOST_MS: u32 = 10_000;

/// The groups' needs and floors.
#[derive(Default)]
pub(super) struct SyncGroups {
    /// Each program's needs by group, ms, and when it last said them; by connection.
    needs: BTreeMap<u64, (BTreeMap<String, f64>, Instant)>,
    /// The site's floors, ms: kept while the Node runs (not saved: the site sends them
    /// again).
    site: BTreeMap<String, u32>,
    /// The floors programs were last told.
    told: BTreeMap<String, f64>,
}

impl SyncGroups {
    /// A program's needs as it says them now, in place of those before. A need less than
    /// 1 ms under the one before stays as it was: moving by fractions, it made a new
    /// report to the site and new floors each time.
    fn take(&mut self, cid: u64, said: Vec<(String, f64)>, now: Instant) {
        let was = self.needs.remove(&cid).map(|(n, _)| n).unwrap_or_default();
        let mut needs: BTreeMap<String, f64> = BTreeMap::new();
        for (name, ms) in said {
            if name.is_empty() || !ms.is_finite() || ms < 0.0 {
                continue;
            }
            let mut ms = ms.min(f64::from(MOST_MS));
            if let Some(&before) = was.get(&name)
                && ms < before
                && before - ms < 1.0
            {
                ms = before;
            }
            let e = needs.entry(name).or_insert(ms);
            *e = (*e).max(ms);
        }
        if !needs.is_empty() {
            let needs = needs.into_iter().take(GROUPS_MOST).collect();
            self.needs.insert(cid, (needs, now));
        }
    }

    /// Forgets the needs of programs that stopped saying them.
    fn expire(&mut self, now: Instant) {
        self.needs
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < FORGET_AFTER);
    }

    /// The site's floor for a group (`None` or 0 clears it).
    fn set_site(&mut self, group: &str, ms: Option<u32>) {
        match ms.filter(|&m| m > 0) {
            Some(m) if !group.is_empty() => {
                self.site.insert(group.to_owned(), m.min(MOST_MS));
            }
            _ => {
                self.site.remove(group);
            }
        }
    }

    /// Each group: the largest need among the programs, and the site's floor.
    fn groups(&self) -> BTreeMap<&str, (Option<f64>, Option<u32>)> {
        let mut out: BTreeMap<&str, (Option<f64>, Option<u32>)> = BTreeMap::new();
        for (name, &ms) in self.needs.values().flat_map(|(n, _)| n) {
            let e = out.entry(name.as_str()).or_default();
            e.0 = Some(e.0.map_or(ms, |v| v.max(ms)));
        }
        for (name, &ms) in &self.site {
            out.entry(name.as_str()).or_default().1 = Some(ms);
        }
        out.into_iter().take(GROUPS_MOST).collect()
    }

    /// Each group's floor here: the larger of the site's and the largest need.
    fn floors(&self) -> BTreeMap<String, f64> {
        self.groups()
            .into_iter()
            .map(|(name, (need, site))| {
                let site = site.map_or(0.0, f64::from);
                (name.to_owned(), need.unwrap_or(0.0).max(site))
            })
            .filter(|(_, ms)| *ms > 0.0)
            .collect()
    }

    /// The message telling programs the floors, when they changed since the last.
    fn news(&mut self) -> Option<String> {
        let now = self.floors();
        if now == self.told {
            return None;
        }
        self.told = now;
        Some(floors_element(&self.told).to_xml())
    }

    /// `<sync_group name need_ms? floor_ms?/>` per group: the largest need among the
    /// programs, and the site's floor.
    fn elements(&self) -> Vec<Element> {
        self.groups()
            .into_iter()
            .map(|(name, (need, site))| {
                let mut e = Element::new("sync_group").with_attr("name", name);
                if let Some(n) = need {
                    e = e.with_attr("need_ms", &n.to_string());
                }
                if let Some(f) = site {
                    e = e.with_attr("floor_ms", &f.to_string());
                }
                e
            })
            .collect()
    }
}

impl NodeCore {
    /// Makes a change to the sync groups, and tells every program the floors when they
    /// changed with it (under one hold: two changes at once are told in their order).
    fn change_sync_groups(&self, change: impl FnOnce(&mut SyncGroups)) {
        let mut g = self.sync_groups.lock_ok();
        change(&mut g);
        if let Some(x) = g.news() {
            let _ = self.events.send(x);
        }
    }

    /// The site's floor for a displays' sync group (`None` clears it): kept while the Node
    /// runs.
    pub fn set_sync_floor(&self, group: &str, ms: Option<u32>) {
        self.change_sync_groups(|g| g.set_site(group, ms));
    }

    /// The site's floors go: another site is the active one, or none.
    pub(super) fn drop_sync_floors(&self) {
        self.change_sync_groups(|g| g.site.clear());
    }

    /// Once a second: the needs of programs that stopped saying them go, and in no site
    /// its floors (nobody would clear them).
    pub(super) fn sync_groups_tick(&self) {
        let in_site = self.enrollment().is_some();
        self.change_sync_groups(|g| {
            g.expire(Instant::now());
            if !in_site {
                g.site.clear();
            }
        });
    }

    /// Program `cid` is gone, its needs with it (after its entry is gone, so that a
    /// request of it still running sets none).
    pub(super) fn sync_needs_gone(&self, cid: u64) {
        self.change_sync_groups(|g| {
            g.needs.remove(&cid);
        });
    }

    /// The groups as the report and the status carry them.
    pub(super) fn sync_group_elements(&self) -> Vec<Element> {
        self.sync_groups.lock_ok().elements()
    }

    /// `<sync_floors><group name ms/>…</sync_floors>`: each group's floor on this machine.
    pub(super) fn sync_floors_element(&self) -> Element {
        floors_element(&self.sync_groups.lock_ok().floors())
    }

    /// What a sending program's displays need, by group.
    pub(super) fn req_sync_needs(&self, rq: &Req<'_>) -> Element {
        let clients = self.clients.lock_ok();
        if clients.contains_key(&rq.cid) {
            self.change_sync_groups(|g| g.take(rq.cid, needs_of(rq.m), Instant::now()));
        }
        rq.ok()
    }

    pub(super) fn req_sync_floors(&self, rq: &Req<'_>) -> Element {
        self.sync_floors_element().with_attr("id", &rq.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::node::sync_groups::{floors_of, needs_element};

    fn need(name: &str, ms: f64) -> (String, f64) {
        (name.to_owned(), ms)
    }

    /// The floor is the larger of the site's and the largest need among the programs; what
    /// is reported keeps the two apart (a need holding a floor would never come down).
    #[test]
    fn a_groups_floor_is_the_largest_of_its_needs_and_the_sites() {
        let t = Instant::now();
        let mut g = SyncGroups::default();
        g.take(1, vec![need("stage", 42.5), need("wall", 10.0)], t);
        g.take(2, vec![need("stage", 30.0)], t);
        assert_eq!(
            g.floors(),
            BTreeMap::from([need("stage", 42.5), need("wall", 10.0)])
        );
        g.set_site("stage", Some(50));
        g.set_site("lobby", Some(20));
        assert_eq!(
            g.floors(),
            BTreeMap::from([need("lobby", 20.0), need("stage", 50.0), need("wall", 10.0)])
        );
        let said: Vec<String> = g.elements().iter().map(Element::to_xml).collect();
        assert_eq!(
            said,
            [
                r#"<sync_group name="lobby" floor_ms="20"/>"#,
                r#"<sync_group name="stage" need_ms="42.5" floor_ms="50"/>"#,
                r#"<sync_group name="wall" need_ms="10"/>"#,
            ]
        );
        g.set_site("stage", None);
        assert_eq!(g.floors()["stage"], 42.5);
    }

    /// Needs go 15 s after they were last said; a new list takes the place of the last.
    #[test]
    fn needs_are_forgotten() {
        let t = Instant::now();
        let mut g = SyncGroups::default();
        g.take(1, vec![need("stage", 40.0)], t);
        g.take(2, vec![need("wall", 10.0)], t + Duration::from_secs(5));
        g.expire(t + Duration::from_secs(14));
        assert_eq!(g.floors().len(), 2);
        g.expire(t + Duration::from_secs(15));
        assert_eq!(g.floors(), BTreeMap::from([need("wall", 10.0)]));
        g.take(2, Vec::new(), t + Duration::from_secs(16));
        assert!(g.floors().is_empty() && g.elements().is_empty());
    }

    /// Fractions of a millisecond down change nothing; up they count, and so does a whole
    /// one down. The floors are told once per change.
    #[test]
    fn small_moves_are_not_told() {
        let t = Instant::now();
        let mut g = SyncGroups::default();
        assert!(g.news().is_none());
        g.take(1, vec![need("stage", 40.0)], t);
        assert!(g.news().is_some());
        assert!(g.news().is_none());
        g.take(1, vec![need("stage", 39.5)], t);
        assert!(g.news().is_none());
        g.take(1, vec![need("stage", 40.25)], t);
        assert_eq!(g.floors()["stage"], 40.25);
        assert!(g.news().is_some());
        g.take(1, vec![need("stage", 39.25)], t);
        assert_eq!(g.floors()["stage"], 39.25);
    }

    /// Values that are none are left out, one past the limit is held to it, and the first
    /// 64 groups by name are carried.
    #[test]
    fn needs_out_of_range() {
        let t = Instant::now();
        let mut g = SyncGroups::default();
        let said = vec![
            need("", 5.0),
            need("a", f64::NAN),
            need("b", -1.0),
            need("c", 99_999.0),
        ];
        g.take(1, said, t);
        assert_eq!(g.floors(), BTreeMap::from([need("c", 10_000.0)]));
        let many = |p: &str| (0..80).map(|i| need(&format!("{p}{i:02}"), 5.0)).collect();
        g.take(1, many("m"), t);
        g.take(2, many("k"), t);
        let e = g.elements();
        assert_eq!(e.len(), 64);
        assert!(e.iter().all(|e| e.attr("name").unwrap().starts_with('k')));
    }

    /// A program's needs reach the other programs as floors, answer `sync_floors`, and go
    /// with its connection; one whose connection has ended sets none.
    #[test]
    fn programs_are_told_each_others_needs() {
        let dir = idn_common::testing::TempDir::new("idn-node-sync-groups");
        let mut s = Settings::defaults();
        s.auto_site = false;
        s.save(&dir.join(SETTINGS_FILE)).unwrap();
        let core = NodeCore::start(dir.path()).unwrap();
        let mut events = core.events.subscribe();
        let mut told = || loop {
            match events.try_recv() {
                Ok(x) if x.starts_with("<sync_floors") => {
                    return Some(floors_of(&idn_open_protocol::xml::parse(&x).unwrap()));
                }
                Ok(_) => {}
                Err(_) => return None,
            }
        };
        let cid = 9_000;
        core.clients.lock_ok().insert(
            cid,
            Client {
                app: "Player".into(),
                pid: 1,
                user: String::new(),
                admin: false,
                uid: None,
                owner: None,
                exe: String::new(),
                since: SystemTime::now(),
                regs: BTreeMap::new(),
                out: None,
                services: None,
                faults: BTreeMap::new(),
            },
        );
        let m = needs_element(&[need("stage", 42.5)]).with_attr("id", "7");
        let r = core.handle(cid, &m);
        assert_eq!((r.name.as_str(), r.attr("id")), ("ok", Some("7")));
        let want = BTreeMap::from([need("stage", 42.5)]);
        assert_eq!(told(), Some(want.clone()));
        let r = core.handle(cid, &Element::new("sync_floors").with_attr("id", "8"));
        assert_eq!((r.name.as_str(), r.attr("id")), ("sync_floors", Some("8")));
        assert_eq!(floors_of(&r), want);
        assert_eq!(core.report().children_named("sync_group").count(), 1);
        assert_eq!(core.status().children_named("sync_group").count(), 1);
        core.clients.lock_ok().remove(&cid);
        core.sync_needs_gone(cid);
        assert_eq!(told(), Some(BTreeMap::new()));
        assert_eq!(core.handle(cid, &m).name, "ok");
        assert_eq!(told(), None);
        assert!(core.sync_group_elements().is_empty());
        core.shutdown();
    }
}
