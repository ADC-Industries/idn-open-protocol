//! The plugins' own states: read from the host when they changed ([`Plugins::refresh`]),
//! and written into the settings ([`store_states`]).

use super::errors::listed;
use super::faults::{Fault, Place};
use super::{Built, Plugins, QUICK, READ_AGAIN, Unread};
use crate::desk::{MAIN_CHAIN, PluginState, Settings, chain_strip};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// What [`Plugins::refresh`] read.
#[derive(Debug, Default)]
pub struct Refreshed {
    /// The states that are new.
    pub new: Vec<ReadState>,
    /// The plugins whose state couldn't be read: the settings keep the one they have.
    pub old: Vec<StateOld>,
}

/// A plugin whose state in the settings may be older than what it plays, and why.
#[derive(Clone, Debug)]
pub struct StateOld {
    pub chain: u32,
    fault: Fault,
}

impl StateOld {
    fn new(chain: u32, place: Place, why: String) -> StateOld {
        let place = Some(place);
        StateOld {
            chain,
            fault: Fault { why, place },
        }
    }

    /// As the state's `plugins.errors` lists a plugin: `strip`, `index`, `name`, `key`,
    /// `error`.
    pub fn json(&self) -> Value {
        listed(self.chain, &self.fault, None)
    }
}

/// A plugin's state read by [`Plugins::refresh`].
#[derive(Clone, Debug)]
pub struct ReadState {
    pub chain: u32,
    pub index: usize,
    pub key: String,
    pub state: PluginState,
    /// The state the plugin had (as the settings had it) before.
    pub before: PluginState,
}

impl Plugins {
    /// Reads the state of plugins whose parameters changed (all of them with `all`): those
    /// whose state is new, and those whose state couldn't be read (the settings keep the
    /// one they have, and it is asked for again, ever more seldom). `within`: the longest
    /// it takes over all of them; those not answered by then are read later (`None`: each
    /// has its time to answer).
    pub fn refresh(&self, all: bool, within: Option<Duration>) -> Refreshed {
        let end = within.and_then(|w| Instant::now().checked_add(w));
        let mut read = Refreshed::default();
        let Ok(h) = self.running_host() else {
            // (What changed since went with the host: it starts again with the old states.)
            read.old = self.changed_since("the plugin host isn't running");
            self.dirty.lock_ok().clear();
            return read;
        };
        let todo: Vec<(u32, usize)> = if all {
            self.built
                .lock_ok()
                .iter()
                .flat_map(|(&id, b)| (0..b.inserts.len()).map(move |i| (id, i)))
                .collect()
        } else {
            let now = Instant::now();
            let changed = self.dirty.lock_ok().clone();
            let unread = self.unread.lock_ok();
            changed
                .into_iter()
                .filter(|at| unread.get(at).is_none_or(|u| u.next <= now) && self.ask_now(at.0))
                .collect()
        };
        for at in todo {
            // (A plugin left out has no state to read: the settings keep the one it had.)
            let left_out = |b: &Built| b.empty.contains(&at.1);
            if self.built.lock_ok().get(&at.0).is_some_and(left_out) {
                self.dirty.lock_ok().remove(&at);
                self.unread.lock_ok().remove(&at);
                continue;
            }
            // (Its mark taken first: a knob turned from here on marks it again.)
            self.dirty.lock_ok().remove(&at);
            let Some(place) = self.place(at) else {
                continue;
            };
            let left = end.map_or(QUICK, |e| {
                e.saturating_duration_since(Instant::now()).min(QUICK)
            });
            if left.is_zero() {
                self.dirty.lock_ok().insert(at);
                let why = "there was no time left to ask for it".to_owned();
                read.old.push(StateOld::new(at.0, place, why));
                continue;
            }
            let (chain, index) = at;
            let asked = h
                .request(
                    json!({"cmd": "state", "chain": chain, "index": index}),
                    left,
                )
                .and_then(|r| match r["state"].as_str() {
                    Some(s) => Ok(s.to_owned()),
                    None => Err("no state in its answer".to_owned()),
                });
            let state = match asked {
                Ok(s) => s,
                Err(why) => {
                    // (Kept marked: it was forgotten, and what the plugin was changed to
                    // was never saved.)
                    self.dirty.lock_ok().insert(at);
                    self.not_read(at, &why);
                    read.old.push(StateOld::new(chain, place, why));
                    continue;
                }
            };
            self.unread.lock_ok().remove(&at);
            let mut built = self.built.lock_ok();
            if let Some(c) = built.get_mut(&chain)
                && let Some(b) = c.inserts.get_mut(index)
                && b.state != state.as_str()
            {
                let before = std::mem::replace(&mut b.state, PluginState::from(state.as_str()));
                c.fresh.insert(index);
                read.new.push(ReadState {
                    chain,
                    index,
                    key: b.key.clone(),
                    state: b.state.clone(),
                    before,
                });
            }
        }
        read
    }

    /// Plugin `at`'s place in its chain as built now, if it is there.
    fn place(&self, (chain, index): (u32, usize)) -> Option<Place> {
        let built = self.built.lock_ok();
        let inserts = &built.get(&chain)?.inserts;
        (index < inserts.len()).then(|| Place::of(inserts, index))
    }

    /// The state of plugin `at` couldn't be read, `why`: asked for again after a while.
    pub(super) fn not_read(&self, at: (u32, usize), why: &str) {
        let mut unread = self.unread.lock_ok();
        let u = unread.entry(at).or_insert_with(|| Unread {
            why: String::new(),
            waits: Backoff::new(READ_AGAIN.0, READ_AGAIN.1),
            next: Instant::now(),
        });
        why.clone_into(&mut u.why);
        u.next = Instant::now() + u.waits.next();
    }

    /// The plugins changed since their state was last read, not asked now, `why`.
    pub(crate) fn changed_since(&self, why: &str) -> Vec<StateOld> {
        let changed = self.dirty.lock_ok().clone();
        changed
            .into_iter()
            .filter_map(|at| Some(StateOld::new(at.0, self.place(at)?, why.to_owned())))
            .collect()
    }

    /// The settings have these states now: no longer kept over a change (left
    /// marked, the next snapshot recall kept the plugin's own state instead of the snapshot's).
    pub fn committed(&self, states: &[ReadState]) {
        let mut built = self.built.lock_ok();
        for r in states {
            if let Some(c) = built.get_mut(&r.chain)
                && c.inserts.get(r.index).is_some_and(|b| b.state == r.state)
            {
                c.fresh.remove(&r.index);
            }
        }
    }

    /// The settings couldn't take these states, `why`: read again later (they were taken
    /// for stored, and never came into the settings). Those plugins.
    pub(crate) fn not_stored(&self, states: &[ReadState], why: &str) -> Vec<StateOld> {
        let mut old = Vec::new();
        for r in states {
            if let Some(c) = self.built.lock_ok().get_mut(&r.chain)
                && let Some(b) = c.inserts.get_mut(r.index).filter(|b| b.state == r.state)
            {
                b.state = r.before.clone();
                c.fresh.remove(&r.index);
            }
            let at = (r.chain, r.index);
            if let Some(place) = self.place(at) {
                self.dirty.lock_ok().insert(at);
                old.push(StateOld::new(r.chain, place, why.to_owned()));
            }
        }
        old
    }
}

/// Writes states read by [`Plugins::refresh`] into the settings (where the same plugin is
/// still in that place, and the settings still have the state it had before: one
/// recalled since then is not written over). Those written.
pub fn store_states(s: &mut Settings, states: &[ReadState]) -> Vec<ReadState> {
    let mut stored = Vec::new();
    for r in states {
        let (chain, index, key, state) = (&r.chain, &r.index, &r.key, &r.state);
        let list = match *chain {
            c if c < MAIN_CHAIN => s.channels.get_mut(c as usize - 1).map(|c| &mut c.inserts),
            c => chain_strip(c)
                .and_then(|k| s.bus_mut(k))
                .map(|b| &mut b.inserts),
        };
        if let Some(ins) = list
            .and_then(|l| l.get_mut(*index))
            .filter(|i| &i.key == key && i.state == r.before)
        {
            ins.state = state.clone();
            stored.push(r.clone());
        }
    }
    stored
}
