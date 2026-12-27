//! What is wrong with the strips' plugins, as the state lists it ([`Plugins::errors`]), and
//! how much of its strip each takes out ([`Scope`]).

use super::faults::{Fault, Place};
use super::{Plugins, SILENT_SAID, strip_name};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

/// What a fault takes out of the sound: `scope` in the state's `plugins.errors` and in the
/// event and problem `plugin_failed`; none where every plugin of the strip still runs (its
/// settings couldn't be read, or a change of it was refused).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Scope {
    /// That plugin alone: the strip's others run.
    Plugin,
    /// The whole strip plays without its plugins (every strip, for the host's own).
    Strip,
}

impl Scope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Scope::Plugin => "plugin",
            Scope::Strip => "strip",
        }
    }
}

/// A chain's fault as the state lists it (chain 0: the host itself).
pub(super) fn listed(id: u32, f: &Fault, scope: Option<Scope>) -> Value {
    let mut v = if id == 0 {
        f.listed("host")
    } else {
        f.listed(&strip_name(id))
    };
    if let Some(s) = scope {
        v["scope"] = json!(s.as_str());
    }
    v
}

impl Plugins {
    /// The plugins left out of chains that play without them, and why, by chain.
    fn out_alone(&self) -> Vec<(u32, Fault)> {
        let built = self.built.lock_ok();
        let left_out = self.left_out.lock_ok();
        built
            .iter()
            .flat_map(|(&id, b)| b.empty.iter().map(move |&i| (id, i)))
            .filter_map(|at| Some((at.0, left_out.fault(at)?.clone())))
            .collect()
    }

    /// Why chains couldn't be built (chain 0: the host itself), the plugins left out of
    /// chains that play without them, those set aside after crashing the host, and those that
    /// couldn't be started again: one entry a
    /// strip and plugin (`index`, `name`, `key`, where one plugin is known; `scope`: `plugin`
    /// where it alone is out, `strip` where the whole strip is, absent where all still run).
    pub fn errors(&self) -> Vec<Value> {
        type Said = (Fault, Option<Scope>);
        let mut all: BTreeMap<(u32, Option<usize>), Said> = BTreeMap::new();
        let mut add = |id: u32, f: Fault, scope: Option<Scope>| match all
            .entry((id, f.place.as_ref().map(|p| p.index)))
        {
            Entry::Occupied(mut e) => {
                let (fault, had) = e.get_mut();
                fault.why.push_str("; ");
                fault.why.push_str(&f.why);
                *had = scope.max(*had);
            }
            Entry::Vacant(e) => {
                e.insert((f, scope));
            }
        };
        // The strips without any of their plugins now.
        let mut out = BTreeSet::new();
        for (id, f, scope) in self.not_built() {
            if scope == Some(Scope::Strip) {
                out.insert(id);
            }
            add(id, f, scope);
        }
        for (id, f) in self.out_alone() {
            add(id, f, Some(Scope::Plugin));
        }
        for ((id, _), f) in self.notes.lock_ok().clone() {
            add(id, f, Some(Scope::Plugin));
        }
        let not_started = self.not_started.lock_ok().clone();
        let built = self.built.lock_ok();
        for ((id, index), why) in not_started {
            let inserts = built.get(&id).map_or(&[][..], |b| b.inserts.as_slice());
            let place = Some(Place::of(inserts, index));
            add(id, Fault { why, place }, Some(Scope::Plugin));
        }
        for (&(id, index), u) in self.unread.lock_ok().iter() {
            let inserts = built.get(&id).map_or(&[][..], |b| b.inserts.as_slice());
            let place = Some(Place::of(inserts, index));
            let why = format!(
                "its settings couldn't be saved: the desk keeps those it last saved: {}",
                u.why
            );
            add(id, Fault { why, place }, None);
        }
        drop(built);
        for (&id, _) in self
            .silent
            .lock_ok()
            .iter()
            .filter(|(_, s)| s.times >= SILENT_SAID)
        {
            let why = "a plugin doesn't answer the desk: its sound goes on, but its settings \
                       can't be read or changed";
            add(id, why.into(), None);
        }
        // (A plugin out alone, of a strip that is out whole: no other of it runs.)
        all.iter()
            .map(|((id, _), (f, scope))| {
                let whole = out.contains(id) || out.contains(&0);
                listed(*id, f, if whole { Some(Scope::Strip) } else { *scope })
            })
            .collect()
    }

    /// The chains that couldn't be built or are stuck, and why; each out whole, but for one
    /// that plays on as it was, a change of it refused.
    fn not_built(&self) -> Vec<(u32, Fault, Option<Scope>)> {
        let errors = self.errors.lock_ok().clone();
        let stuck: BTreeSet<u32> = self.stuck_since.lock_ok().keys().copied().collect();
        let built = self.built.lock_ok();
        errors
            .into_iter()
            .map(|(id, f)| {
                let plays = built.contains_key(&id) && !stuck.contains(&id);
                (id, f, (!plays).then_some(Scope::Strip))
            })
            .collect()
    }

    /// Why chains couldn't be built and which plugins were left out of one, only (not
    /// plugins set aside after a crash, nor those that couldn't be started again or saved):
    /// a plugin just added to a strip with one of these is taken out again.
    pub fn load_errors(&self) -> Vec<Value> {
        let alone = self.out_alone().into_iter();
        self.not_built()
            .into_iter()
            .chain(alone.map(|(id, f)| (id, f, Some(Scope::Plugin))))
            .map(|(id, f, scope)| listed(id, &f, scope))
            .collect()
    }
}
