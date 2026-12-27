//! The chains in the plugin host made to match the settings ([`Plugins::apply`]): built,
//! changed in place, removed, and tried again when it is their turn.

use super::blame::GIVEN_UP;
use super::faults::{Fault, Kind, Place};
use super::{BUILD, Built, HostIo, Plugins, QUICK, tails_of, wanted};
use crate::desk::{Insert, Inserts, Settings};
use idn_common::sync::LockOk as _;
use idn_plugin_host::{Host, Refused};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// A signature of what is to be built (to tell when it changed).
fn signature<T: std::hash::Hash>(t: &T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

pub(super) fn chain_signature(channels: u16, inserts: &[Insert]) -> u64 {
    let parts: Vec<(&str, &str, bool)> = inserts
        .iter()
        .map(|p| (p.key.as_str(), p.state.as_str(), p.bypass))
        .collect();
    signature(&(channels, parts))
}

/// As [`chain_signature`], for one plugin left out of a chain that plays.
fn place_signature(channels: u16, p: &Insert) -> u64 {
    signature(&(channels, p.key.as_str(), p.state.as_str()))
}

/// Why a plugin the desk may not load isn't.
fn not_allowed(p: &Place) -> String {
    format!(
        "{}: not a plugin of this machine's plugin folders (look again for plugins)",
        p.called()
    )
}

/// Writes an in-place change into chain `live` as it is now: `before` is the chain as the
/// apply read it, `next` as the apply made it, its first `done` plugins changed; `latency`
/// the host's last answer, if any. What was changed in between by others is kept: a
/// state read from the plugin (`refresh`) stays with its mark (it is newer than the
/// apply's copy), and a mark taken off (`committed`) isn't put back; the apply only takes
/// marks off.
pub(super) fn merge_in_place(
    live: &mut Built,
    before: &Built,
    next: &Built,
    done: usize,
    latency: Option<u32>,
) {
    let n = done.min(live.inserts.len()).min(next.inserts.len());
    for i in 0..n {
        if !next.empty.contains(&i) {
            live.empty.remove(&i);
        }
        let read_meanwhile = before
            .inserts
            .get(i)
            .is_none_or(|b| b.state != live.inserts[i].state);
        if read_meanwhile {
            let state = std::mem::take(&mut live.inserts[i].state);
            live.inserts[i] = next.inserts[i].clone();
            live.inserts[i].state = state;
        } else {
            live.inserts[i] = next.inserts[i].clone();
            if !next.fresh.contains(&i) {
                live.fresh.remove(&i);
            }
        }
    }
    if let Some(l) = latency {
        live.latency = l;
    }
}

impl Plugins {
    /// Whether a chain that couldn't be built, or a plugin left out of one, is to be tried
    /// again now: the next [`Plugins::apply`] does. While the failed plugin's file isn't
    /// there, it isn't.
    pub fn retry_due(&self) -> bool {
        let now = Instant::now();
        let chains = self.failed.lock_ok().due(now, |key| self.on_disk(key));
        let places = self.left_out.lock_ok().due(now, |key| self.on_disk(key));
        if places {
            // (The same settings again: not taken for done.)
            *self.applied.lock_ok() = None;
        }
        chains || places
    }

    /// Builds, changes and removes chains in the host to match `s`; what the desk is to
    /// send to (`None` when there are no chains) and the chains built, with their latency.
    /// `recall`: a whole-desk load (snapshot, preset): its plugin states are loaded even over
    /// one just read from a plugin's window.
    ///
    /// How it shares `built`. Requests to the host take up to 30 s a chain (a
    /// big plugin loads its samples), and the panel's calls (`check`, `chains`, `levels`,
    /// `set`) and the desk's own (`refresh`, `poll_latency`, `set_aside`) read and change
    /// `built` meanwhile. So applies take turns on `applying` instead, and `built` is
    /// locked only for a moment: to read a chain before its requests and to write the
    /// result after them. Nothing changed in between is lost: the result is merged into
    /// the chain as it is by then (`merge_in_place`), not written over it from the older
    /// copy; and if everything built was dropped in between (`epoch` moved: the host was
    /// set aside or started again) the result is thrown away, as it was the old host's.
    pub fn apply(
        &self,
        s: &Settings,
        recall: bool,
    ) -> (Option<Arc<dyn Inserts>>, BTreeMap<u32, u32>) {
        let _turn = self.applying.lock_ok();
        // A host that crashed: its crash put down to a plugin (or counted) first, so that a
        // plugin blamed now is built bypassed already.
        let reaped = self.reap();
        let mut want = wanted(s);
        // (After `reap`: a host that stopped is described by what it had in use.)
        self.in_use.store(!want.is_empty(), Ordering::SeqCst);
        *self.applied.lock_ok() = None;
        let leave_out = s.plugins_run_without_failed;
        if self.leaves_out.swap(leave_out, Ordering::SeqCst) != leave_out && leave_out {
            // (Strips out for one plugin: their others play from now on.)
            self.failed.lock_ok().ask_refused();
        }
        let (asked, began) = (want.clone(), self.epoch.load(Ordering::SeqCst));
        *self.notes.lock_ok() = self.blame.lock_ok().apply_to(&mut want);
        let mut errors: BTreeMap<u32, Fault> = BTreeMap::new();
        // Given up after repeated crashes: off until the plugins change.
        let want_sig = signature(
            &want
                .iter()
                .map(|(id, (ch, ins))| (*id, chain_signature(*ch, ins)))
                .collect::<Vec<_>>(),
        );
        {
            let mut g = self.given_up.lock_ok();
            match *g {
                Some(sig) if sig == want_sig => {
                    for id in want.keys() {
                        errors.insert(*id, GIVEN_UP.into());
                    }
                    *self.errors.lock_ok() = errors;
                    return (None, BTreeMap::new());
                }
                Some(_) => {
                    *g = None;
                    self.crashes.lock_ok().clear();
                }
                None => {}
            }
        }
        let host = if want.is_empty() {
            // Nothing wanted: whatever is built goes (the host stays, idle).
            let gone = std::mem::take(&mut *self.built.lock_ok());
            for id in gone.keys() {
                self.chain_gone(*id);
            }
            let running = self.host.lock_ok().clone().filter(|h| h.alive());
            if let Some(h) = running {
                for id in gone.keys() {
                    let _ = h.request(json!({"cmd": "remove", "chain": id}), QUICK);
                }
            }
            None
        } else {
            match reaped.and_then(|()| self.host()) {
                Ok(h) => Some(h),
                Err(e) if e == GIVEN_UP => {
                    *self.given_up.lock_ok() = Some(want_sig);
                    for id in want.keys() {
                        errors.insert(*id, e.as_str().into());
                    }
                    None
                }
                Err(e) => {
                    errors.insert(0, e.into());
                    None
                }
            }
        };
        if let Some(h) = &host {
            // (Read after `host()`: a host started just now has already dropped what was
            // built in the old one.)
            let epoch = self.epoch.load(Ordering::SeqCst);
            // (A host started for this apply: what was built before went with the old one.)
            let new_host = epoch != began;
            let gone = {
                let mut built = self.built.lock_ok();
                let gone: Vec<u32> = built
                    .keys()
                    .filter(|id| !want.contains_key(id))
                    .copied()
                    .collect();
                built.retain(|id, _| want.contains_key(id));
                gone
            };
            for id in gone {
                self.chain_gone(id);
                let _ = h.request(json!({"cmd": "remove", "chain": id}), QUICK);
            }
            self.failed.lock_ok().keep(|id| want.contains_key(&id));
            for (&id, (channels, inserts)) in &want {
                // Everything built was dropped meanwhile (a chain set aside): this host's
                // answers no longer count; the apply that follows builds in the new one.
                if self.epoch.load(Ordering::SeqCst) != epoch {
                    break;
                }
                let sig = chain_signature(*channels, inserts);
                let have = self.built.lock_ok().get(&id).cloned();
                // Failed as it is now: not tried again before its turn (said again below).
                let now = Instant::now();
                if have.is_none() && !self.failed.lock_ok().may_try(id, sig, new_host, now) {
                    continue;
                }
                let r = self.build(h, epoch, id, have, *channels, inserts, recall, leave_out);
                let current = self.epoch.load(Ordering::SeqCst) == epoch;
                let Err(e) = r else {
                    if current {
                        self.failed.lock_ok().built(id);
                    }
                    continue;
                };
                let died = !h.alive();
                // The plugin its main thread was in then, if the answer doesn't say.
                let loading = (died || e.late)
                    .then(|| h.running_plugins())
                    .into_iter()
                    .flatten()
                    .find(|r| r.main && r.chain == id);
                // The host stopped: put down to this chain only if its own thread was
                // in its plugins then (loading one; without shared memory, nothing
                // noted: as before, this chain). A crash elsewhere (another chain's
                // sound) is the next apply's to put down (`reap`), and this chain and
                // those after it are built in the new host, not set aside with it
                // (every chain after a crash while loading stayed off).
                if died && h.shared_memory() && loading.is_none() {
                    break;
                }
                let place = e
                    .index
                    .or(loading.and_then(|r| r.plugin))
                    .map(|i| Place::of(inserts, i));
                let why = if died {
                    let which = place.as_ref().map_or("one of its plugins", Place::called);
                    format!(
                        "{} (the plugin host stopped while it was being loaded: {which} crashed it)",
                        e.error
                    )
                } else {
                    e.error
                };
                let mut fault = Fault { why, place };
                // (A chain set aside meanwhile keeps the reason it was set aside.)
                if current {
                    let kind = if died {
                        Kind::TookDown
                    } else if self.built.lock_ok().contains_key(&id) {
                        Kind::Playing
                    } else if e.late {
                        Kind::TookDown
                    } else {
                        Kind::Refused
                    };
                    let now = Instant::now();
                    fault = self.failed.lock_ok().failed(id, sig, kind, fault, now);
                }
                errors.insert(id, fault);
                if died {
                    break;
                }
            }
        }
        // Those that failed before and weren't tried now, or not come to (the host didn't
        // start, or stopped): still failed.
        {
            let failed = self.failed.lock_ok();
            for (&id, (channels, inserts)) in &want {
                if let Some(f) = failed.why(id, || chain_signature(*channels, inserts)) {
                    errors.entry(id).or_insert_with(|| f.clone());
                }
            }
        }
        // A chain no longer wanted isn't stuck any more (it would end the host later).
        let mut stuck = self.stuck_since.lock_ok();
        stuck.retain(|id, _| want.contains_key(id));
        // (A chain still stuck stays said so: the next apply erased it.)
        for c in stuck.keys() {
            errors.entry(*c).or_insert_with(|| {
                "a plugin stopped answering: this strip plays without its plugins".into()
            });
        }
        // (Plugins left out aside: they have their turn, `retry_due`.)
        let whole = errors.is_empty() && (host.is_some() || asked.is_empty());
        drop(stuck);
        *self.errors.lock_ok() = errors;
        if whole && self.epoch.load(Ordering::SeqCst) == began {
            *self.applied.lock_ok() = Some((began, leave_out, asked));
        }
        // Only plugins still left out are tried again.
        let empty: BTreeSet<(u32, usize)> = {
            let built = self.built.lock_ok();
            built
                .iter()
                .flat_map(|(&id, b)| b.empty.iter().map(move |&i| (id, i)))
                .collect()
        };
        self.left_out.lock_ok().keep(|at| empty.contains(&at));
        // (Built just now, however long that took: their latencies settle.)
        *self.moved.lock_ok() = Instant::now();
        let chains = self.chains();
        let io = host
            .filter(|_| !chains.is_empty())
            .map(|h| Arc::new(HostIo(h)) as Arc<dyn Inserts>);
        (io, chains)
    }

    /// Whether `s` wants of the plugins exactly what the last apply was asked for and did
    /// whole, with the host it did it in still running: an apply would change nothing. A
    /// host that stopped with nothing in it is still an apply's to let go of.
    /// Cheap (a plugin's saved state is compared by its shared pointer first): a fader's
    /// step asked for an apply, which hashed every plugin's state, hundreds of kB each.
    pub fn as_applied(&self, s: &Settings) -> bool {
        let applied = self.applied.lock_ok();
        let Some((epoch, leave_out, asked)) = applied.as_ref() else {
            return false;
        };
        *epoch == self.epoch.load(Ordering::SeqCst)
            && *leave_out == s.plugins_run_without_failed
            && !self.stopped()
            && (asked.is_empty() || self.running_host().is_ok())
            && self.stuck_since.lock_ok().is_empty()
            && *asked == wanted(s)
    }

    /// One chain, `have` as it was built when the apply read it: changed in place where
    /// the same plugins are in the same order (bypass, a recalled state, a plugin left out
    /// tried again in its turn), built afresh otherwise. With `leave_out`, a plugin that
    /// can't be loaded leaves its place empty and the others play; else the chain is
    /// refused for it. Holds no lock while it waits for the host (see [`Plugins::apply`]).
    #[allow(clippy::too_many_arguments)]
    fn build(
        &self,
        h: &Host,
        epoch: u64,
        id: u32,
        have: Option<Built>,
        channels: u16,
        inserts: &[Insert],
        recall: bool,
        leave_out: bool,
    ) -> Result<(), Refused> {
        let had = have.is_some();
        // (A new plugin, a state or a bypass is taken as the chain runs.)
        if recall
            || have.as_ref().is_none_or(|b| {
                b.channels != channels || b.inserts != inserts || !b.empty.is_empty()
            })
        {
            self.changed.lock_ok().insert(id);
        }
        if let Some(before) = have.filter(|b| {
            (leave_out || b.empty.is_empty())
                && b.channels == channels
                && b.inserts.len() == inserts.len()
                && b.inserts.iter().zip(inserts).all(|(a, b)| a.key == b.key)
        }) {
            let mut next = before.clone();
            let mut latency = None;
            // Plugins changed so far: on an error, those before it stay changed.
            let mut done = 0;
            let mut result = Ok(());
            for (i, (have, want)) in next.inserts.iter_mut().zip(inserts).enumerate() {
                if next.empty.contains(&i) {
                    match self.fit(h, (id, i), channels, inserts) {
                        Ok(Some(l)) => {
                            next.empty.remove(&i);
                            latency = Some(l);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            result = Err(Refused {
                                index: Some(i),
                                ..e
                            });
                            break;
                        }
                    }
                    *have = want.clone();
                    done = i + 1;
                    continue;
                }
                if want.state == have.state {
                    next.fresh.remove(&i);
                }
                let keep = !recall && next.fresh.contains(&i) && want.state != have.state;
                if recall {
                    next.fresh.remove(&i);
                }
                if !keep && want.state != have.state && !want.state.is_empty() {
                    match h.request_told(
                        json!({"cmd": "load", "chain": id, "index": i, "state": want.state}),
                        QUICK,
                    ) {
                        Ok(r) => latency = r["latency"].as_u64().map(|l| l as u32).or(latency),
                        Err(e) => {
                            result = Err(Refused {
                                index: Some(i),
                                ..e
                            });
                            break;
                        }
                    }
                }
                if want.bypass != have.bypass {
                    match h.request_told(
                        json!({"cmd": "bypass", "chain": id, "index": i, "on": want.bypass}),
                        QUICK,
                    ) {
                        Ok(r) => latency = r["latency"].as_u64().map(|l| l as u32).or(latency),
                        Err(e) => {
                            result = Err(Refused {
                                index: Some(i),
                                ..e
                            });
                            break;
                        }
                    }
                }
                let state = keep.then(|| have.state.clone());
                *have = want.clone();
                if let Some(st) = state {
                    have.state = st;
                }
                done = i + 1;
            }
            let mut built = self.built.lock_ok();
            if self.epoch.load(Ordering::SeqCst) == epoch
                && let Some(live) = built.get_mut(&id)
            {
                merge_in_place(live, &before, &next, done, latency);
            }
            return result;
        }
        self.built.lock_ok().remove(&id);
        self.chain_gone(id);
        // The places to be empty, and why.
        let mut empty: BTreeMap<usize, String> = (0..inserts.len())
            .filter(|&i| !self.allowed(&inserts[i].key))
            .map(|i| (i, not_allowed(&Place::of(inserts, i))))
            .collect();
        if !leave_out && let Some((i, error)) = empty.pop_first() {
            // The chain it had is no longer the desk's: removed in the host too (
            // it stayed loaded, its audio thread and window with it, until the
            // host ended), as after a failed request below.
            if had {
                h.tell(json!({"cmd": "remove", "chain": id}));
            }
            return Err(Refused {
                error,
                index: Some(i),
                late: false,
            });
        }
        let plugins: Vec<Value> = inserts
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if empty.contains_key(&i) {
                    json!({"empty": true, "bypass": p.bypass})
                } else {
                    json!({"key": p.key, "state": p.state, "bypass": p.bypass})
                }
            })
            .collect();
        let r = h
            .request_told(
                json!({"cmd": "chain", "chain": id, "channels": channels, "rate": self.rate as f32, "block": self.block, "leave_out": leave_out, "plugins": plugins}),
                BUILD,
            )
            .inspect_err(|_| {
                // Not built, as far as the desk knows; the host may still finish building
                // it (past the wait): removed there too once it has (left
                // loaded, its audio thread running, until the host ended).
                h.tell(json!({"cmd": "remove", "chain": id}));
            })?;
        for f in r["failed"].as_array().into_iter().flatten() {
            if let Some(i) = f["index"].as_u64().map(|i| i as usize) {
                let why = f["error"].as_str().unwrap_or("it couldn't be loaded");
                empty.insert(i, why.to_owned());
            }
        }
        // (Before `built` says they are out: `errors` looks here for why.)
        for (&i, why) in empty.iter().filter(|(i, _)| **i < inserts.len()) {
            self.out((id, i), channels, inserts, Kind::Refused, why.clone());
        }
        let mut built = self.built.lock_ok();
        // (Built in a host since let go: not the desk's any more.)
        if self.epoch.load(Ordering::SeqCst) == epoch {
            built.insert(
                id,
                Built {
                    channels,
                    inserts: inserts.to_vec(),
                    fresh: BTreeSet::new(),
                    empty: empty.into_keys().collect(),
                    latency: r["latency"].as_u64().unwrap_or(0) as u32,
                    tails: tails_of(&r),
                },
            );
        }
        Ok(())
    }

    /// The plugin of the empty place `at` tried again if it is its turn, its chain playing
    /// on: the chain's latency with it in; `None`: not its turn, or refused again. An error
    /// where the host stopped.
    fn fit(
        &self,
        h: &Host,
        at: (u32, usize),
        channels: u16,
        inserts: &[Insert],
    ) -> Result<Option<u32>, Refused> {
        let (chain, index) = at;
        let p = &inserts[index];
        let (sig, now) = (place_signature(channels, p), Instant::now());
        if !self.left_out.lock_ok().may_try(at, sig, false, now) {
            return Ok(None);
        }
        let why = if self.allowed(&p.key) {
            // (Within less than is waited for: one put in after that would play unknown to
            // the desk.)
            let within = u64::try_from((BUILD - QUICK).as_millis()).unwrap_or(u64::MAX);
            match h.request_told(
                json!({"cmd": "fit", "chain": chain, "index": index, "key": p.key, "state": p.state, "bypass": p.bypass, "within_ms": within}),
                BUILD,
            ) {
                Ok(r) => return Ok(Some(r["latency"].as_u64().unwrap_or(0) as u32)),
                Err(e) if !h.alive() => return Err(e),
                Err(e) if e.late => {
                    // (Its chain's main thread is still in it: not asked again in this host.)
                    let why = format!("{}; tried again with a later start of the plugin host", e.error);
                    self.out(at, channels, inserts, Kind::Playing, why);
                    return Ok(None);
                }
                Err(e) => e.error,
            }
        } else {
            not_allowed(&Place::of(inserts, index))
        };
        self.out(at, channels, inserts, Kind::Refused, why);
        Ok(None)
    }

    /// The plugin at `at` of a chain asked for as `inserts` is left out, `why`; tried again
    /// as `kind` says.
    pub(super) fn out(
        &self,
        at: (u32, usize),
        channels: u16,
        inserts: &[Insert],
        kind: Kind,
        why: String,
    ) {
        let sig = place_signature(channels, &inserts[at.1]);
        let place = Some(Place::of(inserts, at.1));
        let fault = Fault { why, place };
        let mut left_out = self.left_out.lock_ok();
        left_out.failed(at, sig, kind, fault, Instant::now());
    }
}
