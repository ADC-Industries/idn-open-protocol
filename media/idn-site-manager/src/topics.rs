//! Each machine's own level in the site's MQTT topics (`idn/<machine>/…`,
//! idn-site-manager.md §SM.6), kept in the site's store by fingerprint: one table for the
//! machines on the link and those on the LAN only. A machine keeps the level it was first
//! given, whatever its name becomes, whichever way it connects and over restarts, so
//! programs that subscribe by topic never get another machine's. (A LAN machine's was kept
//! in memory only: two of one name could swap topics at a restart, and one got another
//! when it first used the link.)

use crate::link::server::{MACHINES, Machine};
use idn_common::sync::LockOk as _;
use idn_mqtt::{Broker, topic};
use idn_store::{Store, Table};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Machines' topic levels by fingerprint.
pub(crate) const TOPICS: Table<str, str> = Table::new("machine_topics");

/// How long a level just given is its machine's whatever the site's lists say: its record
/// or its place in them may still be on the way.
const JUST_GIVEN: Duration = Duration::from_secs(60);

/// A machine's level, and when it was given (`None`: before this start).
#[derive(Clone, Debug)]
struct Kept {
    level: String,
    given: Option<Instant>,
}

/// The machines' topic levels. Cheap to clone: the clones are one, and a store has one.
#[derive(Clone)]
pub(crate) struct Topics(Arc<Inner>);

impl std::fmt::Debug for Topics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Topics")
    }
}

struct Inner {
    store: Store,
    /// The table as it is in the store: looking one up reads no store.
    kept: Mutex<BTreeMap<String, Kept>>,
    /// Held while levels are given: two at once never get the same one.
    giving: Mutex<()>,
}

impl Topics {
    /// The levels kept in the site's store `store` (its table made at the first start),
    /// with those of the link's records.
    pub(crate) fn open(store: &Store) -> io::Result<Topics> {
        let mut kept = BTreeMap::new();
        let mut new = Vec::new();
        store.read(|r| {
            r.scan(TOPICS, .., false, |fp, level| {
                kept.insert(fp, Kept { level, given: None });
                Ok(true)
            })?;
            r.scan(MACHINES, .., false, |fp, b| {
                let record = serde_json::from_slice::<Machine>(&b).ok();
                if let Some(m) = record.filter(|m| !m.topic.is_empty() && !kept.contains_key(&fp)) {
                    new.push((fp, m.topic));
                }
                Ok(true)
            })
        })?;
        store.write(|w| {
            w.create_table(TOPICS)?;
            for (fp, level) in &new {
                w.insert(TOPICS, fp.as_str(), level.as_str())?;
            }
            Ok(())
        })?;
        kept.extend(
            new.into_iter()
                .map(|(fp, level)| (fp, Kept { level, given: None })),
        );
        Ok(Topics(Arc::new(Inner {
            store: store.clone(),
            kept: Mutex::new(kept),
            giving: Mutex::new(()),
        })))
    }

    /// The machines of the list `broker` keeps ([`topic::SITE_MACHINES`]) that have no
    /// level here keep the one they are published under, unless another machine of the
    /// site has it. Before any level is given.
    pub(crate) fn take_published(&self, broker: &Broker) -> io::Result<()> {
        let listed: Vec<serde_json::Value> = broker
            .retained_matching(topic::SITE_MACHINES)
            .into_iter()
            .find_map(|m| serde_json::from_slice(&m.payload).ok())
            .unwrap_or_default();
        let _one = self.0.giving.lock_ok();
        let kept = self.0.kept.lock_ok().clone();
        let mut taken = BTreeSet::new();
        let mut new = Vec::new();
        for m in &listed {
            let (Some(fp), Some(level)) = (m["fingerprint"].as_str(), m["topic"].as_str()) else {
                continue;
            };
            if level.is_empty() || kept.contains_key(fp) {
                continue;
            }
            let other = kept
                .iter()
                .any(|(o, k)| k.level == level && !self.off_site(o));
            if !other && taken.insert(level) {
                new.push((fp, level));
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        self.0.store.write(|w| {
            for (fp, level) in &new {
                w.insert(TOPICS, fp, level)?;
            }
            Ok(())
        })?;
        self.0
            .kept
            .lock_ok()
            .extend(new.into_iter().map(|(fp, level)| {
                let level = level.to_owned();
                (fp.to_owned(), Kept { level, given: None })
            }));
        Ok(())
    }

    /// Whether the link's record of machine `fp` says it is revoked or has left.
    fn off_site(&self, fp: &str) -> bool {
        self.record(fp)
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_slice::<Machine>(&b).ok())
            .is_some_and(|m| m.revoked || m.left)
    }

    /// Machine `fp`'s record at the link, as stored.
    fn record(&self, fp: &str) -> io::Result<Option<Vec<u8>>> {
        self.0.store.read(|r| r.get(MACHINES, fp))
    }

    /// Machine `fp`'s level, if it was given one.
    pub(crate) fn level_of(&self, fp: &str) -> Option<String> {
        self.0.kept.lock_ok().get(fp).map(|k| k.level.clone())
    }

    /// The machines with the level `level`, by fingerprint: one, but for a machine revoked
    /// or gone whose level another had already.
    pub(crate) fn holders(&self, level: &str) -> Vec<String> {
        self.0
            .kept
            .lock_ok()
            .iter()
            .filter(|(_, k)| k.level == level)
            .map(|(fp, _)| fp.clone())
            .collect()
    }

    /// The level of each of `machines` (fingerprint, name), in their order: the one it
    /// has, else one given now for its name ([`topic::unique_machine_level`]) and kept.
    /// Another machine's is never given, but for one that is gone: not `on_site`, and
    /// without a record at the link (a record keeps its machine's level for good). A
    /// machine gone keeps its level until another is given it.
    pub(crate) fn give(
        &self,
        machines: &[(&str, &str)],
        on_site: &dyn Fn(&str) -> bool,
    ) -> io::Result<Vec<String>> {
        let has = || -> Option<Vec<String>> {
            let kept = self.0.kept.lock_ok();
            machines
                .iter()
                .map(|(fp, _)| kept.get(*fp).map(|k| k.level.clone()))
                .collect()
        };
        if let Some(all) = has() {
            return Ok(all);
        }
        let _one = self.0.giving.lock_ok();
        let mut kept = self.0.kept.lock_ok().clone();
        let mut new = Vec::new();
        let mut gone = Vec::new();
        for (fp, name) in machines {
            if kept.contains_key(*fp) {
                continue;
            }
            // (A record that can't be read: there.)
            let is_gone = |o: &str, k: &Kept| {
                k.given.is_none_or(|t| t.elapsed() >= JUST_GIVEN)
                    && !on_site(o)
                    && matches!(self.record(o), Ok(None))
            };
            let level = topic::unique_machine_level(name, fp, |t| {
                kept.iter().any(|(o, k)| k.level == t && !is_gone(o, k))
            });
            let before: Vec<String> = kept
                .iter()
                .filter(|(o, k)| k.level == level && is_gone(o, k))
                .map(|(o, _)| o.clone())
                .collect();
            for o in before {
                kept.remove(&o);
                gone.push(o);
            }
            new.push(((*fp).to_owned(), level.clone()));
            let given = Some(Instant::now());
            kept.insert((*fp).to_owned(), Kept { level, given });
        }
        if !new.is_empty() {
            self.0.store.write(|w| {
                for fp in &gone {
                    w.remove(TOPICS, fp.as_str())?;
                }
                for (fp, level) in &new {
                    w.insert(TOPICS, fp.as_str(), level.as_str())?;
                }
                Ok(())
            })?;
            *self.0.kept.lock_ok() = kept;
        }
        Ok(has().unwrap_or_default())
    }

    /// [`give`](Self::give) for one machine.
    pub(crate) fn give_one(
        &self,
        fp: &str,
        name: &str,
        on_site: &dyn Fn(&str) -> bool,
    ) -> io::Result<String> {
        self.give(&[(fp, name)], on_site)?
            .pop()
            .ok_or_else(|| idn_common::err::other(format_args!("no topic for machine {fp}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;
    use idn_mqtt::{Msg, Role};

    const A: &str = "aa11bb22cc33";
    const B: &str = "ff99ee88dd77";
    const C: &str = "0123456789ab";

    fn store(d: &TempDir) -> Store {
        Store::open_redb(&d.join("site.redb")).unwrap()
    }

    fn record(store: &Store, fp: &str, name: &str, level: &str, revoked: bool) {
        let m = serde_json::json!({ "fingerprint": fp, "name": name, "topic": level,
            "tags": {}, "enrolled_ms": 1, "last_seen_ms": 1, "revoked": revoked });
        let b = serde_json::to_vec(&m).unwrap();
        store
            .write(|w| w.insert(MACHINES, fp, b.as_slice()))
            .unwrap();
    }

    /// The levels names give, letter for letter: programs subscribe by them.
    #[test]
    fn the_levels_are_these() {
        let d = TempDir::new("idn-topics-pinned");
        let t = Topics::open(&store(&d)).unwrap();
        let machines = [
            ("01", "Sanctuary PC"),
            ("02", "Booth/2"),
            ("03", "a/b+c#"),
            ("04", "PLC_3.local"),
            ("05", "Café"),
            (A, "Booth 2"),
            (B, "Booth 2"),
            ("aabbccddeeff", " / "),
            ("ddeeff001122", "site"),
        ];
        assert_eq!(
            t.give(&machines, &|_| true).unwrap(),
            [
                "sanctuary-pc",
                "booth-2",
                "a-b-c",
                "plc_3.local",
                "caf",
                "booth-2-aa11bb",
                "booth-2-ff99ee",
                "machine-aabbccdd",
                "machine-ddeeff00",
            ]
        );
    }

    /// Two machines of one name keep their levels over a restart, a rename and the going
    /// of the other; a gone one's is free for a new machine, and then not its own again.
    #[test]
    fn a_machine_keeps_its_level() {
        let d = TempDir::new("idn-topics-kept");
        let s = store(&d);
        let t = Topics::open(&s).unwrap();
        let both = [(A, "Booth 2"), (B, "Booth 2")];
        let levels = ["booth-2", "booth-2-ff99ee"];
        assert_eq!(t.give(&both, &|_| true).unwrap(), levels);
        // Just given: not free, though no list has its machine yet.
        assert_eq!(
            t.give_one(C, "Booth 2", &|_| false).unwrap(),
            "booth-2-012345"
        );
        // Started again, the first gone, the other under a new name.
        let t = Topics::open(&s).unwrap();
        assert_eq!(t.level_of(A).as_deref(), Some("booth-2"));
        assert_eq!(t.give_one(B, "Stage", &|o| o == B).unwrap(), levels[1]);
        let new = "9876543210fe";
        let here = |o: &str| o == B || o == C;
        assert_eq!(t.give_one(new, "Booth 2", &here).unwrap(), "booth-2");
        assert_eq!(t.holders("booth-2"), [new]);
        let t = Topics::open(&s).unwrap();
        assert_eq!(t.level_of(A), None);
        assert_eq!(t.level_of(new).as_deref(), Some("booth-2"));
    }

    /// The levels machines have already are taken over: the link's records', and those
    /// the machines were last published under.
    #[test]
    fn levels_from_before_are_kept() {
        let d = TempDir::new("idn-topics-before");
        let s = store(&d);
        record(&s, A, "Stage", "booth-2", false);
        record(&s, C, "Old", "old", true);
        let t = Topics::open(&s).unwrap();
        assert_eq!(t.level_of(A).as_deref(), Some("booth-2"));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let broker = {
            let _in = rt.enter();
            Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap().0
        };
        t.take_published(&broker).unwrap();
        let list = serde_json::json!([
            { "fingerprint": A, "topic": "stage" },
            { "fingerprint": B, "topic": "lobby-ff99ee" },
            { "fingerprint": "01", "topic": "booth-2" },
            { "fingerprint": "02", "topic": "old" },
        ]);
        let list = serde_json::to_vec(&list).unwrap();
        broker
            .publish(&Msg::new(topic::SITE_MACHINES, list, 1, true))
            .unwrap();
        t.take_published(&broker).unwrap();
        assert_eq!(t.level_of(A).as_deref(), Some("booth-2"));
        assert_eq!(t.level_of(B).as_deref(), Some("lobby-ff99ee"));
        // (Another machine's of the site, and one whose machine is revoked.)
        assert_eq!(t.level_of("01"), None);
        assert_eq!(t.level_of("02").as_deref(), Some("old"));
        // In the store too.
        let t = Topics::open(&s).unwrap();
        assert_eq!(t.level_of(B).as_deref(), Some("lobby-ff99ee"));
        // A record's level is its machine's for good, revoked too.
        assert_eq!(
            t.give_one("ddeeff001122", "Booth 2", &|_| false).unwrap(),
            "booth-2-ddeeff"
        );
        assert_eq!(t.holders("old"), [C, "02"]);
    }
}
