//! Which machines are connected: one `online` with the first connection, one `offline` with the
//! last, across a restart too.

use super::*;

/// Where [`STREAM_META`] keeps that the machine `fp` was told `online`.
fn here_key(fp: &str) -> String {
    format!("here/{fp}")
}

impl Journal {
    /// The machine `fp` is connected (`now`) or not on its `way`: `ev`, its `online` or
    /// `offline`, is written with its first connection and when its last is gone, whatever
    /// the way; one told `online` before a restart isn't again. Whether it was.
    ///
    /// Nothing is written of a machine no longer `on_site`, asked while the machines are
    /// held: what marks one gone (its certificate, its record) is done before
    /// [`gone`](Self::gone), so however late this is told, the machine isn't put back
    /// after its `revoked` or `left`.
    pub(crate) fn connected(
        &self,
        fp: &str,
        way: Way,
        now: bool,
        on_site: impl FnOnce() -> bool,
        ev: impl FnOnce() -> Value,
    ) -> bool {
        let mut here = self.0.here.lock_ok();
        let mut c = here.get(fp).copied().unwrap_or_default();
        let was = c.told();
        match way {
            Way::Trust => c.trust = now,
            Way::Link => c.link = now,
        }
        c.before &= !now;
        let is = c.told();
        if was == is {
            if is {
                here.insert(fp.to_owned(), c);
            }
            return false;
        }
        let kept_as = here_key(fp);
        if !on_site() {
            if here.remove(fp).is_some() {
                self.forget(vec![kept_as]);
            }
            return false;
        }
        if is {
            here.insert(fp.to_owned(), c);
            let at = idn_common::epoch::secs().to_string();
            self.add_with(ev(), vec![(kept_as, Some(at))]);
        } else {
            here.remove(fp);
            self.add_with(ev(), vec![(kept_as, None)]);
        }
        true
    }

    /// How long until the machines connected before this start should be back; zero: past.
    pub(crate) fn back_in(&self) -> Duration {
        self.0.back_within.saturating_sub(self.0.opened.elapsed())
    }

    /// The machines told `online` before this start that haven't come back in the time they
    /// have: each told by its `offline` (`ev`, of its fingerprint) once, one no longer
    /// `on_site` let go without. Those told, by fingerprint; none before that time.
    pub(crate) fn not_back(
        &self,
        on_site: impl Fn(&str) -> bool,
        ev: impl Fn(&str) -> Value,
    ) -> Vec<String> {
        if !self.back_in().is_zero() {
            return Vec::new();
        }
        let mut here = self.0.here.lock_ok();
        let mut away: Vec<String> = here
            .iter()
            .filter(|(_, c)| c.before)
            .map(|(fp, _)| fp.clone())
            .collect();
        away.retain(|fp| {
            here.remove(fp);
            let kept_as = here_key(fp);
            if !on_site(fp) {
                self.forget(vec![kept_as]);
                return false;
            }
            self.add_with(ev(fp), vec![(kept_as, None)]);
            true
        });
        away
    }

    /// The trust connections of the machines `member` doesn't know (gone from the site) let
    /// go of, without an event: their `left` or `revoked` says it.
    pub(crate) fn only_members(&self, member: impl Fn(&str) -> bool) {
        let mut let_go = Vec::new();
        let mut here = self.0.here.lock_ok();
        here.retain(|fp, c| {
            if (c.trust || c.before) && !member(fp) {
                (c.trust, c.before) = (false, false);
            }
            if !c.told() {
                let_go.push(here_key(fp));
            }
            c.told()
        });
        self.forget(let_go);
    }

    /// The machine `fp` is gone from the site (revoked, left): its connections, outages and
    /// version are forgotten, without an event.
    pub(crate) fn gone(&self, fp: &str) {
        let mut here = self.0.here.lock_ok();
        let was_here = here.remove(fp).is_some();
        let of_it = format!("/{fp}");
        let mut known = self.0.known.lock_ok();
        let mut keys: Vec<String> = known
            .outages
            .keys()
            .filter(|k| k.ends_with(&of_it))
            .map(|k| format!("outage/{k}"))
            .collect();
        if known.versions.contains_key(fp) {
            keys.push(format!("version/{fp}"));
        }
        if was_here {
            keys.push(here_key(fp));
        }
        known.outages.retain(|k, _| !k.ends_with(&of_it));
        known.versions.remove(fp);
        self.forget(keys);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{BACK_WITHIN, journal, names};
    use super::*;
    use serde_json::json;

    /// A machine on the LAN and on the link: one `online` with its first connection, one
    /// `offline` when its last is gone, whichever comes and goes first.
    #[test]
    fn a_machine_connected_two_ways_comes_and_goes_once() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let set = |way, on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", Some("lobby"));
            j.connected("ab", way, on, || true, ev)
        };
        assert!(!set(Way::Trust, false), "never here: nothing");
        assert!(set(Way::Trust, true));
        assert!(!set(Way::Trust, true));
        assert!(!set(Way::Link, true));
        assert!(!set(Way::Trust, false), "still on the link");
        // The link taken over by a newer one.
        assert!(!set(Way::Link, true));
        assert!(set(Way::Link, false));
        assert!(!set(Way::Link, false));
        assert_eq!(names(&j), ["online", "offline"]);
        let all = j.after(0, 10).unwrap();
        assert_eq!(
            (&all[0]["level"], &all[1]["level"]),
            (&json!("ok"), &json!("warning"))
        );
        assert_eq!(all[0]["text"], "Lobby is connected");
        assert_eq!(
            (&all[0]["machine"], &all[0]["name"]),
            (&json!("lobby"), &json!("Lobby"))
        );
        // Gone from the site: no `offline` beside its `left`, and `online` when it is back.
        assert!(set(Way::Trust, true));
        j.only_members(|_| false);
        assert!(!set(Way::Trust, false));
        assert!(set(Way::Link, true));
        j.gone("ab");
        assert!(!set(Way::Link, false));
        assert!(set(Way::Link, true));
    }

    /// What is told of a connection once its machine is gone from the site changes nothing: no
    /// `online` puts it back, and no `offline` stands beside its `revoked`.
    #[test]
    fn a_machine_gone_from_the_site_isnt_put_back() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let set = |on: bool, on_site: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", None);
            j.connected("ab", Way::Link, on, || on_site, ev)
        };
        j.gone("ab");
        assert!(!set(true, false));
        assert!(!set(false, false));
        assert!(names(&j).is_empty());
        // Marked gone, its link ending before `gone`: no `offline` either.
        assert!(set(true, true));
        assert!(!set(false, false));
        assert_eq!(names(&j), ["online"]);
        assert!(set(true, true), "back on the site: told again");
    }

    /// The machines connected are known across a restart: one that comes back isn't `online`
    /// again, one that doesn't is `offline` once its time is over, one gone from the site
    /// meanwhile is let go quietly.
    #[test]
    fn who_is_connected_survives_a_restart() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-here");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open = |back_within| {
            Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, back_within, None).unwrap()
        };
        let set = |j: &Journal, fp: &str, on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, fp, "", None);
            j.connected(fp, Way::Trust, on, || true, ev)
        };
        let away = |j: &Journal| {
            j.not_back(
                |fp| fp != "left",
                |fp| machine_event("offline", fp, "", None),
            )
        };
        let j = open(BACK_WITHIN);
        for fp in ["stays", "goes", "left", "went"] {
            assert!(set(&j, fp, true));
        }
        assert!(set(&j, "went", false));
        assert!(away(&j).is_empty());
        drop(j);

        let j = open(BACK_WITHIN);
        assert!(!set(&j, "stays", false), "not seen yet: nothing told");
        assert!(!set(&j, "stays", true), "told before the restart");
        assert!(set(&j, "went", true));
        assert!(away(&j).is_empty(), "their time isn't over");
        assert!(set(&j, "stays", false));
        assert!(set(&j, "stays", true));
        drop(j);

        let j = open(Duration::ZERO);
        assert!(!set(&j, "stays", true) && !set(&j, "went", true));
        assert_eq!(away(&j), ["goes"]);
        assert!(away(&j).is_empty(), "once");
        let last = &j.newest(1)[0];
        assert_eq!(
            (&last["event"], &last["fingerprint"]),
            (&json!("offline"), &json!("goes"))
        );
        assert!(set(&j, "goes", true), "back later: online");
        j.only_members(|fp| fp != "went");
        j.gone("goes");
        drop(j);

        let j = open(Duration::ZERO);
        assert_eq!(away(&j), ["stays"], "the others were let go");
    }
}
