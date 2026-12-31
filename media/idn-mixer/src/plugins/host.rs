//! The plugin host's life: started when it is wanted, let go of when a plugin hangs, and
//! made to wait for its plugins while an export runs ([`Patient`]).

use super::Plugins;
use super::apply::chain_signature;
use super::faults::Kind;
use idn_common::sync::LockOk as _;
use idn_plugin_host::Host;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

impl Plugins {
    /// The host, started if it isn't running (what was built in a stopped one is gone).
    /// (Locks: `host`, then `built`; nothing takes `host` while holding `built`.)
    pub(super) fn host(&self) -> Result<Arc<Host>, String> {
        let mut h = self.host.lock_ok();
        if let Some(host) = h.as_ref().filter(|h| h.alive()) {
            return Ok(host.clone());
        }
        // (Stopped since the apply's own `reap`: let go of and counted here.)
        self.reap_locked(&mut h)?;
        self.drop_built();
        self.host_gone();
        // A chain said stuck by the old host isn't stuck in the new one, which never says
        // it runs again: kept, it would be set aside (and the host ended) ten seconds on.
        self.stuck_since.lock_ok().clear();
        let host = Arc::new(
            Host::spawn(&self.program).map_err(|e| format!("the plugin host didn't start: {e}"))?,
        );
        // The host's events: a knob turned in a plugin's window (its state is read again,
        // as after a change from the panel), a window closed by the user.
        let events = host.events();
        let heard = self.heard();
        std::thread::Builder::new()
            .name("idn-plugins-events".into())
            .spawn(move || {
                while let Ok(e) = events.recv() {
                    heard.event(&e);
                }
            })
            .map_err(|e| e.to_string())?;
        // (Started for a mix move of the export under way.)
        if let Some(wait) = *self.patience.lock_ok() {
            tell_patience(&host, wait);
        }
        *h = Some(host.clone());
        *self.current.lock_ok() = Arc::downgrade(&host);
        // (Once it is the current one: a share set meanwhile is told by one or the other.)
        self.ask_costs(&host);
        Ok(host)
    }

    pub(super) fn running_host(&self) -> Result<Arc<Host>, String> {
        self.host
            .lock_ok()
            .clone()
            .filter(|h| h.alive())
            .ok_or_else(|| "the plugin host isn't running".into())
    }

    /// A chain stuck for over ten seconds, if any.
    pub fn stuck_too_long(&self) -> Option<u32> {
        self.stuck_since
            .lock_ok()
            .iter()
            .find(|(_, t)| t.elapsed() > std::time::Duration::from_secs(10))
            .map(|(c, _)| *c)
    }

    /// Sets chain `chain` aside (not built again until it changes) and lets the host go,
    /// to be started again without it. The desk must have let go of the host first.
    /// (It doesn't wait for an apply under way: that one's answers from the old host are
    /// thrown away, `epoch` having moved.)
    pub fn set_aside(&self, chain: u32) {
        self.lost.fetch_add(1, Ordering::SeqCst);
        {
            let mut built = self.built.lock_ok();
            if let Some(b) = built.get(&chain) {
                self.failed.lock_ok().failed(
                    chain,
                    chain_signature(b.channels, &b.inserts),
                    Kind::SetAside,
                    "a plugin stopped answering for 10 s: this strip plays without its plugins until they change".into(),
                    Instant::now(),
                );
            }
            built.clear();
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.host_gone();
        self.stuck_since.lock_ok().clear();
        // (Dropped here, by the desk and by an apply under way once it ends: the process
        // is ended.)
        let mut h = self.host.lock_ok();
        *self.current.lock_ok() = Weak::new();
        h.take();
    }

    /// The host waits up to `wait` for each block's plugins until the answer is dropped (an
    /// export has no clock to keep), instead of leaving a late one out.
    pub(crate) fn patient(&self, wait: Duration) -> Patient<'_> {
        *self.patience.lock_ok() = Some(wait);
        if let Ok(h) = self.running_host() {
            tell_patience(&h, wait);
        }
        Patient {
            plugins: self,
            lost: self.lost.load(Ordering::SeqCst),
        }
    }

    /// Whether the host was running and has stopped (crashed). (Also with nothing built
    /// in it: a crash while the first chains were being built leaves the others to be
    /// built in a new host.) Never waits for a host being started, which isn't one that
    /// stopped.
    pub fn stopped(&self) -> bool {
        self.current.lock_ok().upgrade().is_some_and(|h| !h.alive())
    }

    /// The host's process id, while it runs.
    pub fn host_pid(&self) -> Option<u32> {
        self.host
            .lock_ok()
            .as_ref()
            .filter(|h| h.alive())
            .map(|h| h.pid())
    }

    /// Whether the host runs. Never waits: one being started doesn't run yet.
    pub fn running(&self) -> bool {
        self.current.lock_ok().upgrade().is_some_and(|h| h.alive())
    }

    /// Whether plugins are wanted and there is no host for them: one couldn't be started.
    /// Not while an apply is under way (it may be starting one), nor when the plugins were
    /// given up.
    pub fn host_missing(&self) -> bool {
        let Ok(_turn) = self.applying.try_lock() else {
            return false;
        };
        self.in_use.load(Ordering::SeqCst)
            && self.given_up.lock_ok().is_none()
            && self.current.lock_ok().upgrade().is_none()
    }
}

/// Tells `h` how long it waits for a block's plugins (nothing: as a live desk needs it).
fn tell_patience(h: &Host, wait: Duration) {
    let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
    h.tell(json!({"cmd": "patient", "wait_ms": ms}));
}

/// A host waiting for its plugins ([`Plugins::patient`]), until dropped.
pub(crate) struct Patient<'a> {
    plugins: &'a Plugins,
    /// The hosts lost before.
    lost: u64,
}

impl Patient<'_> {
    /// Refused once a host was lost since, or has stopped: what was played since is without
    /// its plugins.
    pub(crate) fn check(&self) -> Result<(), String> {
        let p = self.plugins;
        let stopped = p.stopped() && p.in_use.load(Ordering::SeqCst);
        if stopped || p.lost.load(Ordering::SeqCst) != self.lost {
            return Err(
                "the plugin host stopped while the export was made (a plugin crashed or hung)"
                    .into(),
            );
        }
        Ok(())
    }
}

impl Drop for Patient<'_> {
    fn drop(&mut self) {
        *self.plugins.patience.lock_ok() = None;
        if let Ok(h) = self.plugins.running_host() {
            tell_patience(&h, Duration::ZERO);
        }
    }
}
