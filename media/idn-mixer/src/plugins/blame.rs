//! What the stops of the plugin host are put down to: a plugin, set aside from then on
//! ([`Blame`]), or none, counted toward turning the plugins off.

use super::faults::{Fault, Place};
use super::{Built, Plugins, strip_name};
use crate::desk::Insert;
use idn_common::sync::LockOk as _;
use idn_plugin_host::Host;
use idn_plugin_host::protocol::Running;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

/// Why a plugin host stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    /// It crashed in one plugin.
    Blamed,
    /// It crashed, not tied to one plugin.
    Crashed,
    /// It ended while no plugin was in use.
    Idle,
}

/// Why the plugins are off after repeated crashes (crashes not put down to one plugin).
pub(super) const GIVEN_UP: &str = "the plugin host crashed 3 times within a minute: the plugins are off (the sound passes without them) until the desk's plugins change — remove or replace the one added last";

/// How far back crashes count toward giving up (and an earlier crash's suspects are
/// kept, to tell which plugin of several did it).
pub(super) const CRASH_WINDOW: Duration = Duration::from_secs(60);

/// Host crashes in a minute after which the plugins stay off.
const CRASHES_TO_GIVE_UP: usize = 3;

/// A plugin that crashed the plugin host while it processed sound: built
/// bypassed (loaded, not run) while it stays in its chain and the strip doesn't bypass it
/// itself; the strip's other plugins run.
#[derive(Clone, Debug, PartialEq)]
struct Blamed {
    /// Its plugin key, and which of the chain's plugins with that key it is (0: the
    /// first): it stays blamed when others are added or moved around it.
    key: String,
    nth: usize,
    /// For messages: its name (its key if it has none).
    name: String,
}

/// A plugin in a chain, as blame keeps it: (chain, key, which of that key).
type Who = (u32, String, usize);

/// Plugin `index` of chain `chain` as built, as blame keeps it, with its name.
fn who(built: &BTreeMap<u32, Built>, chain: u32, index: usize) -> Option<(Who, String)> {
    let ins = &built.get(&chain)?.inserts;
    let p = ins.get(index)?;
    let nth = ins[..index].iter().filter(|q| q.key == p.key).count();
    let name = if p.name.is_empty() {
        p.key.clone()
    } else {
        p.name.clone()
    };
    Some(((chain, p.key.clone(), nth), name))
}

/// What one of the host's threads was in, in words (for the log and the state).
fn ran(r: &Running, built: &BTreeMap<u32, Built>) -> String {
    let what = if r.main {
        "its window, loading or saving"
    } else {
        "processing sound"
    };
    match r.plugin.and_then(|i| Some((i, who(built, r.chain, i)?.1))) {
        Some((i, name)) => format!(
            "{}'s plugin {} ({name}), {what}",
            strip_name(r.chain),
            i + 1
        ),
        None => format!("{}'s plugins, {what}", strip_name(r.chain)),
    }
}

/// What a plugin set aside after a crash shows with its strip's errors.
fn blamed_note(name: &str) -> String {
    format!(
        "{name} crashed the plugin host while processing sound: bypassed (loaded, not run) until removed, replaced, or bypassed and back; the strip's other plugins run"
    )
}

/// What crashes of the host are put down to: the plugins blamed, and the
/// suspects of the last crash that couldn't be put down to one plugin (several were
/// processing at once).
#[derive(Default)]
pub(super) struct Blame {
    blamed: BTreeMap<u32, Vec<Blamed>>,
    suspects: Option<(std::time::Instant, Vec<Who>)>,
}

impl Blame {
    /// A crash, with what the host's threads were in when it stopped (`built`: the chains
    /// as they were built in it): the plugin it is put down to, now blamed, if it can be.
    /// That is one plugin processing sound alone, or the only one of several that was
    /// processing at the crash before too (within `window`). A thread in a plugin's
    /// window, loading it, or in a chain's other work (or nothing noted) leaves the crash
    /// not tied to a plugin: counted toward giving up, as before.
    fn crashed(
        &mut self,
        running: &[Running],
        built: &BTreeMap<u32, Built>,
        now: std::time::Instant,
        window: Duration,
    ) -> Option<(u32, Blamed)> {
        let main = running.iter().any(|r| r.main);
        let suspects: Vec<(Who, String)> = running
            .iter()
            .filter(|r| !r.main)
            .filter_map(|r| who(built, r.chain, r.plugin?))
            .collect();
        if main || suspects.is_empty() || suspects.len() != running.len() {
            return None;
        }
        let one = if suspects.len() == 1 {
            suspects.into_iter().next()
        } else {
            let before: Vec<Who> = self
                .suspects
                .take()
                .filter(|(at, _)| now.saturating_duration_since(*at) <= window)
                .map(|(_, w)| w)
                .unwrap_or_default();
            let both: Vec<(Who, String)> = suspects
                .iter()
                .filter(|(w, _)| before.contains(w))
                .cloned()
                .collect();
            if both.len() == 1 {
                both.into_iter().next()
            } else {
                // Not told apart yet: the next crash may (the narrower list kept).
                let keep = if both.is_empty() { suspects } else { both };
                self.suspects = Some((now, keep.into_iter().map(|(w, _)| w).collect()));
                None
            }
        };
        let ((chain, key, nth), name) = one?;
        self.suspects = None;
        let b = Blamed { key, nth, name };
        let list = self.blamed.entry(chain).or_default();
        if !list.contains(&b) {
            list.push(b.clone());
        }
        Some((chain, b))
    }

    /// Sets the blamed plugins bypassed in `want` (the chains the settings ask for), and
    /// lets go of those no longer blamed: gone from their chain (removed, replaced, the
    /// chain gone) or bypassed by the strip itself (so bypassing one and back tries it
    /// again). What to show, by chain and place.
    pub(super) fn apply_to(
        &mut self,
        want: &mut BTreeMap<u32, (u16, Vec<Insert>)>,
    ) -> BTreeMap<(u32, usize), Fault> {
        let mut notes = BTreeMap::new();
        self.blamed.retain(|chain, list| {
            let Some((_, inserts)) = want.get_mut(chain) else {
                return false;
            };
            list.retain(|b| {
                let mut same = (0..inserts.len()).filter(|&i| inserts[i].key == b.key);
                let Some(index) = same.nth(b.nth) else {
                    return false;
                };
                if inserts[index].bypass {
                    return false;
                }
                inserts[index].bypass = true;
                let fault = Fault {
                    why: blamed_note(&b.name),
                    place: Some(Place::of(inserts, index)),
                };
                notes.insert((*chain, index), fault);
                true
            });
            !list.is_empty()
        });
        notes
    }
}

impl Plugins {
    /// A host that stopped let go of. With no plugin in use that is all: no failure, and no
    /// restart counted (nothing is started until the next plugin). Else it crashed: put down
    /// to a plugin if it can be (that plugin blamed: set aside at the next build) or else
    /// counted: three in a minute and the plugins stay off ([`GIVEN_UP`]). Done first in an apply, while what
    /// was built in it is still known.
    pub(super) fn reap(&self) -> Result<(), String> {
        self.reap_locked(&mut self.host.lock_ok())
    }

    /// [`Self::reap`] with `host` held. (Locks: `host`, then `built`, `blame`.)
    pub(super) fn reap_locked(&self, h: &mut Option<Arc<Host>>) -> Result<(), String> {
        if h.as_ref().is_none_or(|h| h.alive()) {
            return Ok(());
        }
        let Some(dead) = h.take() else {
            return Ok(());
        };
        // (Counted before it is let go of: an export never finds neither.)
        if self.in_use.load(Ordering::SeqCst) {
            self.lost.fetch_add(1, Ordering::SeqCst);
        }
        *self.current.lock_ok() = Weak::new();
        let why = self.why_stopped(&dead);
        if why == Stop::Idle {
            return Ok(());
        }
        *self.restarts.lock_ok() += 1;
        if why == Stop::Blamed {
            return Ok(());
        }
        let mut c = self.crashes.lock_ok();
        let now = std::time::Instant::now();
        c.push_back(now);
        while c
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > CRASH_WINDOW)
        {
            c.pop_front();
        }
        if c.len() >= CRASHES_TO_GIVE_UP {
            drop(c);
            self.drop_built();
            self.host_gone();
            self.stuck_since.lock_ok().clear();
            return Err(GIVEN_UP.into());
        }
        Ok(())
    }

    /// Reads what the stopped host `dead` was in (its chains' notes in the shared memory)
    /// and puts the crash down to a plugin if it can; says what it found in the log and in
    /// `last_crash`.
    pub(super) fn why_stopped(&self, dead: &Host) -> Stop {
        let running = dead.running_plugins();
        let (said, blamed) = {
            let built = self.built.lock_ok();
            let said: Vec<String> = running.iter().map(|r| ran(r, &built)).collect();
            let blamed = self.blame.lock_ok().crashed(
                &running,
                &built,
                std::time::Instant::now(),
                CRASH_WINDOW,
            );
            (said.join("; "), blamed)
        };
        let (why, text) = match &blamed {
            Some((chain, b)) => (
                Stop::Blamed,
                format!(
                    "the plugin host crashed while {}'s plugin {} processed sound: that plugin is bypassed (loaded, not run) until it is removed, replaced, or bypassed and back; the other plugins start again",
                    strip_name(*chain),
                    b.name
                ),
            ),
            None if said.is_empty() && !self.in_use.load(Ordering::SeqCst) => (
                Stop::Idle,
                "the plugin host stopped with no plugin in use; it starts again with the next one"
                    .to_owned(),
            ),
            None if said.is_empty() => (
                Stop::Crashed,
                "the plugin host crashed with no plugin noted as running (not tied to a plugin)"
                    .to_owned(),
            ),
            None => (
                Stop::Crashed,
                format!("the plugin host crashed in: {said} (not tied to one plugin)"),
            ),
        };
        idn_open_protocol::log::log(&format!("mixer: {text}"));
        *self.last_crash.lock_ok() = Some(text);
        why
    }

    /// What the host was in when it last crashed, in words.
    pub fn last_crash(&self) -> Option<String> {
        self.last_crash.lock_ok().clone()
    }
}

#[cfg(test)]
mod tests;
