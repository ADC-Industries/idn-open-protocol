//! Several commands as one change of the settings: a control's packet, what a client has sent
//! by the time the desk looks, a starter.
//!
//! While they are run ([`Console::together`]) each command that only changes settings
//! ([`Console::joins`]) changes a copy, which the ones after it on this thread see
//! ([`settings`]). At the end the copy goes to the desk as one change. Where the settings have
//! moved meanwhile the commands are done again on the newest: they take effect on the settings
//! as they are when they go to the desk, and what others changed is neither put back nor
//! lost. A command that does more than change settings (a recall, a preset, a recording)
//! finds all before it in force, and those after it go together anew.

use super::*;
use std::cell::RefCell;

/// How often commands are done again beside the others' changes; after that with the others
/// waiting, so that it ends.
const FREELY: usize = 2;

/// Why a command isn't done again: what it does was changed meanwhile.
const MOVED: &str = "changed by another at the same moment: try again";

/// One command of those run together.
struct Step {
    cmd: String,
    body: Value,
    /// Which call it came with ([`Console::counted`]).
    call: usize,
    /// Whose it is, to be written in the audit once it is in force.
    who: Option<idn_web::Who>,
    /// Why it couldn't be done again on the settings as they had become.
    refused: Option<String>,
}

/// What the commands run together have changed so far.
struct Together {
    /// The desk they are for (its address: a thread may have several desks).
    of: usize,
    /// The settings before them, and with them.
    changed: Option<(Arc<Settings>, Arc<Settings>)>,
    /// The commands that made that of them.
    steps: Vec<Step>,
    /// One of them runs now.
    stepping: bool,
    /// The calls counted.
    calls: usize,
    /// Those that were taken but are not in force after all, and why.
    failed: Vec<(usize, String)>,
}

impl Together {
    fn of(sh: &Shared) -> Together {
        Together {
            of: address(sh),
            changed: None,
            steps: Vec::new(),
            stepping: false,
            calls: 0,
            failed: Vec::new(),
        }
    }
}

thread_local! {
    static TOGETHER: RefCell<Option<Together>> = const { RefCell::new(None) };
}

fn address(sh: &Shared) -> usize {
    std::ptr::from_ref(sh).addr()
}

/// `f` on what this thread runs together for this desk, if it does.
fn with<T>(sh: &Shared, f: impl FnOnce(&mut Together) -> T) -> Option<T> {
    TOGETHER.with_borrow_mut(|t| t.as_mut().filter(|t| t.of == address(sh)).map(f))
}

/// Put in place of what this thread ran together, which comes back when this is dropped.
pub(super) struct Until(Option<Together>);

impl Until {
    fn begin(t: Option<Together>) -> Until {
        Until(TOGETHER.replace(t))
    }
}

impl Drop for Until {
    fn drop(&mut self) {
        drop(TOGETHER.replace(self.0.take()));
    }
}

/// Whether this thread runs commands together for this desk now.
fn open(sh: &Shared) -> bool {
    with(sh, |_| ()).is_some()
}

/// Whether this thread is in one of the commands run together for this desk: what it changes
/// is in force once they all are.
pub(super) fn stepping(sh: &Shared) -> bool {
    with(sh, |t| t.stepping).unwrap_or(false)
}

/// The settings with what this thread's commands run together have changed, if they have.
fn settings(sh: &Shared) -> Option<Arc<Settings>> {
    with(sh, |t| t.changed.as_ref().map(|(_, s)| s.clone())).flatten()
}

/// One more change by the command that runs ([`stepping`]), `change` made on the settings the
/// ones before it left.
pub(super) fn add(
    sh: &Shared,
    change: impl FnOnce(&Arc<Settings>) -> Result<Arc<Settings>, String>,
) -> Result<(), String> {
    if sh.render.running() {
        return Err(render::BUSY.into());
    }
    let now = settings(sh).unwrap_or_else(|| sh.said.settings());
    let s = change(&now)?;
    with(sh, |t| {
        if let Some((_, last)) = &mut t.changed {
            *last = s;
        }
    });
    Ok(())
}

impl Console {
    /// Runs `run`, the settings its commands change ([`Console::joins`]) in force together,
    /// from one sample, when this returns. With what `run` gave: the commands that were taken
    /// but are not in force after all, by their number ([`Console::counted`]), and why.
    /// (Within another: with that one's.)
    pub(crate) fn together<T>(&self, run: impl FnOnce() -> T) -> (T, Vec<(usize, String)>) {
        let sh = &*self.shared;
        if open(sh) {
            return (run(), Vec::new());
        }
        let _until = Until::begin(Some(Together::of(sh)));
        let out = run();
        // (Why it failed is said of each command.)
        let _ = self.flush();
        let failed = with(sh, |t| std::mem::take(&mut t.failed));
        (out, failed.unwrap_or_default())
    }

    /// Counts the next command run together, for [`Console::together`] to tell of it: from 0.
    pub(crate) fn counted(&self) {
        with(&self.shared, |t| t.calls += 1);
    }

    /// Whether command `cmd` with body `v` changes settings and does nothing else, so that
    /// several of them can be one change, and be done again.
    pub(crate) fn joins(&self, cmd: &str, v: &Value) -> bool {
        match cmd {
            "bus" | "group" | "matrix" | "fx" | "dca" | "mute_group" | "send" | "talkback"
            | "button" | "clear_solo" | "output" | "iem_mix" => true,
            // (Shown or hidden by hand: told to the switchers' inputs too.)
            "channel" | "channels" => v.get("shown").is_none(),
            // (Heard by the edit list that is open.)
            "desk" => v.get("edit_cut_fade_ms").is_none(),
            "press" => {
                let s = self.newest_settings();
                let k = v["button"].as_u64().and_then(|k| usize::try_from(k).ok());
                let b = k.and_then(|k| s.buttons.get(k.wrapping_sub(1)));
                b.is_none_or(|b| !b.action.starts_with("snapshot"))
            }
            _ => false,
        }
    }

    /// What is held while command `cmd` runs: for one that can't go together with others
    /// those before it are put in force first, and it runs by itself.
    pub(super) fn apart(&self, cmd: &str, v: &Value) -> Result<Option<Until>, String> {
        // (These have nothing to do with the settings.)
        let beside = matches!(cmd, "preamp" | "loudness_reset");
        if !open(&self.shared) || beside || self.joins(cmd, v) {
            return Ok(None);
        }
        self.flush()?;
        Ok(Some(Until::begin(None)))
    }

    /// Command `cmd` run together with those before it; `None`: it isn't ([`Console::joins`]).
    /// Refused, it changes nothing.
    pub(super) fn step(&self, cmd: &str, v: &Value) -> Option<Result<(), String>> {
        let sh = &*self.shared;
        if !open(sh) || stepping(sh) || !self.joins(cmd, v) {
            return None;
        }
        // (Read from the first on as the settings it is done on: what it looks at is what
        // they are put in place of.)
        if settings(sh).is_none() {
            let now = sh.editing.newest(sh);
            with(sh, |t| t.changed = Some((now.clone(), now)));
        }
        let before = with(sh, |t| {
            t.stepping = true;
            t.changed.clone()
        });
        let done = self.command_now(cmd, v);
        with(sh, |t| {
            t.stepping = false;
            if done.is_ok() {
                t.steps.push(Step {
                    cmd: cmd.to_owned(),
                    body: v.clone(),
                    call: t.calls.saturating_sub(1),
                    who: None,
                    refused: None,
                });
            } else {
                t.changed = before.flatten();
            }
        });
        Some(done)
    }

    /// `cmd`, just taken from `who`, is written in the audit once it is in force; false: it is
    /// already, not being one of several run together.
    pub(super) fn audited_later(&self, who: &idn_web::Who, cmd: &str, v: &Value) -> bool {
        let last = |t: &mut Together| t.steps.last_mut().map(|s| s.who = Some(who.clone()));
        self.joins(cmd, v) && with(&self.shared, last).flatten().is_some()
    }

    /// What this thread's commands run together have changed so far is in force when this
    /// returns: a command done on another thread finds it. (Where it can't be, that is said
    /// of each of them.)
    pub(crate) fn settle(&self) {
        let _ = self.flush();
    }

    /// What was changed together so far put in force, as one change, and written in the
    /// audit. `Err`: none of it is.
    fn flush(&self) -> Result<(), String> {
        let sh = &*self.shared;
        let taken = with(sh, |t| (t.changed.take(), std::mem::take(&mut t.steps)));
        let Some((changed, mut steps)) = taken else {
            return Ok(());
        };
        let done = match changed {
            Some((base, s)) if !Arc::ptr_eq(&base, &s) => self.put_steps(base, s, &mut steps),
            _ => Ok(()),
        };
        for step in steps {
            let refused = done.as_ref().err().cloned().or(step.refused);
            if let Some(who) = &step.who {
                self.audit
                    .record(who, &step.cmd, &step.body, refused.as_deref());
            }
            if let Some(e) = refused {
                with(sh, |t| t.failed.push((step.call, e)));
            }
        }
        done
    }

    /// `s`, made of `base` by `steps`, put in force; made again where the settings have moved.
    fn put_steps(
        &self,
        mut base: Arc<Settings>,
        mut s: Arc<Settings>,
        steps: &mut [Step],
    ) -> Result<(), String> {
        let sh = &*self.shared;
        for _ in 0..FREELY {
            let now = sh.editing.newest(sh);
            if Arc::ptr_eq(&now, &base) {
                break;
            }
            s = self.again(&now, steps);
            base = now;
        }
        sh.editing.join(sh, |now| {
            if !Arc::ptr_eq(now, &base) {
                s = self.again(now, steps);
                base = now.clone();
            }
            Ok(s.clone())
        })?;
        sync_plugins(sh, false);
        sh.version.bump();
        Ok(())
    }

    /// `steps` done again, on the settings `now`: what they make of them. One that can't be
    /// done on them says why, and changes nothing. (It takes no turn at the settings: it may
    /// run in one.)
    fn again(&self, now: &Arc<Settings>, steps: &mut [Step]) -> Arc<Settings> {
        let sh = &*self.shared;
        let _until = Until::begin(Some(Together {
            changed: Some((now.clone(), now.clone())),
            stepping: true,
            ..Together::of(sh)
        }));
        for step in steps {
            let before = with(sh, |t| t.changed.clone()).flatten();
            let done = if self.joins(&step.cmd, &step.body) {
                self.command_now(&step.cmd, &step.body)
            } else {
                Err(MOVED.into())
            };
            step.refused = done.err();
            if step.refused.is_some() {
                with(sh, |t| t.changed = before);
            }
        }
        settings(sh).unwrap_or_else(|| now.clone())
    }

    /// The settings now, shared; for a command run together with others, with what those
    /// before it changed.
    pub(super) fn newest_settings(&self) -> Arc<Settings> {
        settings(&self.shared).unwrap_or_else(|| self.shared.said.settings())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command that goes together can be done again within a turn at the settings (it
    /// takes none itself), and one that no longer does the same is refused, changing nothing.
    #[test]
    fn commands_are_done_again_within_a_turn() {
        let c = pretend::desk("again in a turn", 4, 128);
        let _clock = pretend::Clock::begin(&c);
        for (cmd, v) in [
            ("iem_mix_add", json!({"name": "A", "id": "a"})),
            ("button", json!({"button": 1, "action": "talkback"})),
            ("button", json!({"button": 2, "action": "snapshot:None"})),
        ] {
            c.command(cmd, &v).unwrap();
        }
        let list = [
            ("channel", json!({"n": 1, "fader": -5.0})),
            ("channels", json!({"n": [2, 3], "mute": true})),
            ("bus", json!({"bus": "main", "fader": -1.0})),
            ("group", json!({"group": 1, "fader": -2.0})),
            ("matrix", json!({"matrix": 1, "fader": -3.0})),
            ("fx", json!({"fx": 1, "fader": -4.0})),
            ("dca", json!({"dca": 1, "fader": -5.0})),
            ("mute_group", json!({"group": 1, "on": true})),
            ("send", json!({"n": 1, "bus": 1, "level": -6.0})),
            ("button", json!({"button": 3, "action": "clear_solo"})),
            ("output", json!({"out": 1, "source": "bus:0", "delay": 20})),
            ("iem_mix", json!({"id": "a", "master_db": -8.0})),
            ("desk", json!({"automix": true})),
            ("press", json!({"button": 1})),
            ("clear_solo", json!({})),
            ("talkback", json!({"iem_db": -9.0})),
            ("press", json!({"button": 2})),
            ("iem_mix", json!({"id": "gone", "master_db": -8.0})),
        ];
        let mut steps = list.map(|(cmd, body)| Step {
            cmd: cmd.into(),
            body,
            call: 0,
            who: None,
            refused: None,
        });
        let sh = &*c.shared;
        sh.editing
            .join(sh, |now| Ok(c.again(now, &mut steps)))
            .unwrap();
        let refused = steps.iter().filter(|s| s.refused.is_some());
        let refused: Vec<_> = refused.map(|s| (s.cmd.as_str(), &s.body)).collect();
        assert_eq!(
            refused,
            [
                ("press", &json!({"button": 2})),
                ("iem_mix", &json!({"id": "gone", "master_db": -8.0}))
            ]
        );
        let s = sh.said.settings();
        assert_eq!((s.channels[0].fader, s.main.fader), (-5.0, -1.0));
        assert!(s.channels[1].mute && s.channels[2].mute && s.talkback.on && s.automix);
        assert_eq!((s.outputs[0].as_str(), s.output_delay[0]), ("bus:0", 20.0));
        assert_eq!(s.iem_mixes[0].master_db, -8.0);
    }
}
