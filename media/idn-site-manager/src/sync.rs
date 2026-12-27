//! The site's sync groups: receivers of the same transmitters, on any machine, play in line
//! at the largest need among them (idn-routing.md §A.14), and displays of one sync group fed
//! by several machines show at one delay (idn-extensions.md §E.14). Every 2 s the machines'
//! reports are read ([`group_floors`], [`picture_group_floors`]), and each receiver or
//! machine whose floor should change is told: a rise at once (a member needs more now), a
//! fall once it has held for [`FALL_AFTER`] (the group's need came down, not a moment's dip).

use idn_authority::Authority;
use idn_open_protocol::node::routing::{group_floors, picture_group_floors, sync_members};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const FALL_AFTER: Duration = Duration::from_secs(10);

/// Falls waiting: (machine, receiver or group) → (the largest lower floor wanted since the
/// fall began, since when).
type Falling = BTreeMap<(String, String), (Option<u32>, Instant)>;

/// What was told, and falls waiting.
#[derive(Default)]
pub struct Sync {
    /// The receivers'.
    falling: Falling,
    /// The displays' groups' (apart: a receiver and a group may have one name).
    falling_groups: Falling,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    log_name: Option<String>,
}

/// The floor to send `key` now (`Some(None)`: clear it), when it holds `have` and should hold
/// `want`; `None` when there is nothing to send, or a fall still waits. A fall sent is taken
/// off `falling` by the caller, once its machine is asked.
fn due(
    falling: &mut Falling,
    key: &(String, String),
    have: Option<u32>,
    want: Option<u32>,
    now: Instant,
) -> Option<Option<u32>> {
    match want {
        _ if have == want => {
            falling.remove(key);
            None
        }
        // Up (or a first floor): at once.
        Some(w) if have.is_none_or(|h| w > h) => {
            falling.remove(key);
            Some(want)
        }
        // Down (or none): to the largest wanted over the last FALL_AFTER, then again: an
        // adapting need walking down 1 ms each 5 s is followed in steps (restarting the
        // wait at each lower value held it up until the need stopped, then dropped it all
        // at once: a skip on every member).
        _ => {
            let e = falling.entry(key.clone()).or_insert((want, now));
            e.0 = e.0.max(want);
            (now.duration_since(e.1) >= FALL_AFTER).then_some(e.0)
        }
    }
}

impl Sync {
    /// Nothing told yet; its log lines after `log_name` when there is one.
    pub fn new(log_name: Option<String>) -> Sync {
        Sync {
            log_name,
            ..Default::default()
        }
    }

    /// One round: the floors to send, then sent (each answer waited for, briefly).
    pub fn tick(&mut self, a: &Authority) {
        let reports = a.node_reports();
        let read = || reports.iter().map(|r| (r.fingerprint.as_str(), &*r.report));
        let members = sync_members(read());
        let floors = group_floors(&members);
        let now = Instant::now();
        // Machines that didn't answer this tick: their other receivers and groups wait for
        // the next (2 s for each, one after another, held every other machine's rise up for
        // seconds).
        let mut stalled = BTreeSet::new();
        let mut keep = BTreeSet::new();
        for (m, want) in members.iter().zip(floors) {
            let key = (m.fingerprint.clone(), m.receiver.clone());
            if let Some(ms) = due(&mut self.falling, &key, m.floor_ms, want, now)
                && !stalled.contains(&m.fingerprint)
            {
                self.falling.remove(&key);
                if let Err(e) =
                    a.floor_node(&m.fingerprint, &m.receiver, ms, Duration::from_secs(2))
                {
                    stalled.insert(m.fingerprint.clone());
                    self.not_set(&m.receiver, &m.fingerprint, &e);
                }
            }
            keep.insert(key);
        }
        self.falling.retain(|k, _| keep.contains(k));
        // The displays' groups, by the same rule.
        let mut keep = BTreeSet::new();
        for p in picture_group_floors(read()) {
            let key = (p.fingerprint, p.group);
            let (machine, group) = (&key.0, &key.1);
            if let Some(ms) = due(&mut self.falling_groups, &key, p.have, p.want, now)
                && !stalled.contains(machine)
            {
                self.falling_groups.remove(&key);
                if let Err(e) = a.sync_floor_node(machine, group, ms, Duration::from_secs(2)) {
                    stalled.insert(machine.clone());
                    self.not_set(&format!("sync group {group}"), machine, &e);
                }
            }
            keep.insert(key);
        }
        self.falling_groups.retain(|k, _| keep.contains(k));
    }

    /// Logs that a floor couldn't be set.
    fn not_set(&self, what: &str, machine: &str, e: &std::io::Error) {
        crate::link::server::log_as(
            self.log_name.as_deref(),
            &format!("sync: {what} on {machine}: floor not set ({e})"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rise is sent at once; a fall once it has held for 10 s, to the largest wanted
    /// meanwhile; back where it was, the fall is forgotten.
    #[test]
    fn a_rise_at_once_a_fall_after_a_while() {
        let key = ("A".to_owned(), "stage".to_owned());
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut f = Falling::new();
        assert_eq!(due(&mut f, &key, None, None, t), None);
        assert_eq!(due(&mut f, &key, None, Some(40), t), Some(Some(40)));
        assert_eq!(due(&mut f, &key, Some(40), Some(50), t), Some(Some(50)));
        assert!(f.is_empty());
        // Down, by way of a lower value still.
        assert_eq!(due(&mut f, &key, Some(50), Some(30), at(0)), None);
        assert_eq!(due(&mut f, &key, Some(50), Some(35), at(4)), None);
        assert_eq!(due(&mut f, &key, Some(50), None, at(8)), None);
        assert_eq!(
            due(&mut f, &key, Some(50), None, at(10)),
            Some(Some(35)),
            "the largest wanted in the 10 s"
        );
        // Not taken off (its machine wasn't asked): still due at the next round.
        assert_eq!(due(&mut f, &key, Some(50), None, at(12)), Some(Some(35)));
        // Back up before the 10 s: the next fall waits its own.
        f.clear();
        assert_eq!(due(&mut f, &key, Some(50), None, at(20)), None);
        assert_eq!(due(&mut f, &key, Some(50), Some(50), at(25)), None);
        assert_eq!(due(&mut f, &key, Some(50), None, at(31)), None);
        assert_eq!(due(&mut f, &key, Some(50), None, at(41)), Some(None));
    }
}
