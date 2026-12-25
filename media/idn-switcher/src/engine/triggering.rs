//! Triggers (vMix F11): watched and fired.

use super::*;
use idn_common::sync::CondvarOk as _;

/// On-air triggers whose actions put a scene on air that has on-air triggers of its own: at
/// most this many one after the other (two that call each other went on for ever).
const TRIGGER_DEPTH: u32 = 8;

/// What the triggers' watcher last saw. It starts from the state the switcher starts with
/// (nothing on program, no transition), not whatever it is when the thread first runs:
/// under load that can be after the first changes, which would then never be seen.
#[derive(Default)]
pub(super) struct Seen {
    program: Option<u32>,
    preview: Option<u32>,
    running: bool,
    chain: Chain,
}

/// How deep a change of program is in triggers set off by triggers.
#[derive(Default)]
pub(super) struct Chain {
    /// The depth of the change last seen (0: not a trigger's).
    depth: u32,
    /// What the last triggers run put on program, if they changed it.
    put: Option<u32>,
}

impl Chain {
    /// Program changed to `program`: whether its on-air triggers may run (not more than
    /// [`TRIGGER_DEPTH`] deep).
    pub(super) fn on_air(&mut self, program: Option<u32>) -> bool {
        let by_trigger = program.is_some() && self.put.take() == program;
        self.depth = if by_trigger { self.depth + 1 } else { 0 };
        self.depth < TRIGGER_DEPTH
    }

    /// Triggers ran: program was `before` and is `after`.
    pub(super) fn ran(&mut self, before: Option<u32>, after: Option<u32>) {
        self.put = after.filter(|_| before != after);
    }
}

/// Watches the state for trigger events (an input going on air, a transition finishing) and
/// runs the matching triggers' actions. Its own thread, off the frame clock. `seen` is what
/// it last saw: a run after a panic goes on from there.
pub(super) fn triggers_watch(sh: &Arc<Shared>, seen: &mut Seen) {
    // The tally message as last sent, and when (sent again every 2 s for receivers that
    // connect later: metadata isn't kept for them).
    let mut tally_sent: (String, Option<Instant>) = (String::new(), None);
    while !sh.stop.load(Ordering::Relaxed) {
        let (program, preview, running, triggers) = {
            let s = sh.state.lock_ok();
            let (s, _) = sh.changed.wait_timeout_ok(s, Duration::from_millis(200));
            (s.program, s.preview, s.running, s.triggers.clone())
        };
        if sh.stop.load(Ordering::Relaxed) {
            break;
        }
        // (Noted before anything is done about it: a run that panics over it isn't
        // started again over the same change.)
        let now = Seen {
            program,
            preview,
            running,
            chain: std::mem::take(&mut seen.chain),
        };
        let last = std::mem::replace(seen, now);
        // On air by the one rule, for the tally message and the PTZ presets.
        let snap = sh.state.lock_ok().clone();
        let inputs = sh.inputs.lock_ok().clone();
        let scenes = sh.layers.scenes.lock_ok().clone();
        let facts = facts_of(sh, &inputs);
        let (on_air, _) = on_air_and_preview(&snap, &scenes, &facts);
        {
            let xml = tally_xml(&snap, &inputs, &on_air);
            if xml != tally_sent.0
                || tally_sent
                    .1
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                let _ = sh.outs.program_out.send_metadata(&xml);
                tally_sent = (xml, Some(Instant::now()));
            }
        }
        // PTZ presets (§S.21): a preset input in a scene put on preview moves its camera
        // there, unless the camera is on air through another input; one cut straight to
        // program moves it (the move shows).
        if preview != last.preview || program != last.program {
            let shown = |id: Option<u32>| -> Vec<u32> {
                shown_by(id, &scenes, &facts).into_iter().collect()
            };
            let on_air: Vec<u32> = on_air.iter().copied().collect();
            if preview != last.preview {
                for p in shown(preview) {
                    recall_for(sh, p, &on_air, false);
                }
            }
            if program != last.program {
                for p in shown(program) {
                    recall_for(sh, p, &on_air, true);
                }
            }
        }
        let mut events: Vec<TriggerEvent> = Vec::new();
        if program != last.program {
            let may = seen.chain.on_air(program);
            if let Some(p) = program {
                if may {
                    events.push(TriggerEvent::OnAir(p));
                } else {
                    idn_open_protocol::log::log(&format!(
                        "switcher: triggers that put each other's scene on air stopped after {TRIGGER_DEPTH}"
                    ));
                }
                // Its desk snapshot, recalled as it goes live.
                let snap = sh
                    .inputs
                    .lock_ok()
                    .get(&p)
                    .and_then(|s| s.on_air_snapshot.lock_ok().clone());
                if let Some((desk, name)) = snap
                    && let Err(e) = super::api_program::send_desk_snapshot(sh, &desk, &name)
                {
                    idn_open_protocol::log::log(&format!(
                        "switcher: the desk snapshot {name:?} for the scene on air: {e}"
                    ));
                }
            }
        }
        if last.running && !running {
            events.push(TriggerEvent::TransitionEnd);
        }
        for ev in &events {
            for t in triggers.iter().filter(|t| &t.on == ev) {
                fire(sh, &t.action);
            }
        }
        if !events.is_empty() {
            let after = sh.state.lock_ok().program;
            seen.chain.ran(program, after);
        }
    }
}

/// Runs one trigger action: an internal state change, bumping the version.
pub(super) fn fire(sh: &Arc<Shared>, action: &TriggerAction) {
    if let TriggerAction::Slide { input, action } = action {
        let _ = slide(sh, *input, *action);
    }
    // A scene removed since the trigger was made, or not a scene: nothing (it put a
    // missing input on air, black; a bug round; only scenes go on the buses, §S.3).
    if let TriggerAction::Program(id) | TriggerAction::Preview(id) = action
        && !sh
            .inputs
            .lock_ok()
            .get(id)
            .is_some_and(|sl| matches!(sl.source(), Source::Scene))
    {
        return;
    }
    if let TriggerAction::LayerVisible { scene, layer, on } = action {
        if layer_visible(sh, *scene, *layer, *on, None).is_ok() {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
        return;
    }
    let mut s = sh.state.lock_ok();
    match action {
        TriggerAction::Slide { .. } => {}
        TriggerAction::Cut => complete(&mut s),
        TriggerAction::Ftb { on } => s.ftb = *on,
        TriggerAction::Program(id) => {
            if s.preview == Some(*id) {
                s.preview = s.program;
            }
            s.program = Some(*id);
            s.running = false;
            s.position = 0.0;
            // As `Switcher::program`: a stinger's swap ends with it (left set, the next
            // transition played out and snapped back).
            s.cut_done = false;
        }
        TriggerAction::Preview(id) => s.preview = Some(*id),
        TriggerAction::LayerVisible { .. } => {}
    }
    bump(&mut s, &sh.changed);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenes whose on-air triggers put each other on air: stopped after so many, and a
    /// scene someone else puts on air starts anew.
    #[test]
    fn triggers_that_call_each_other_stop() {
        let mut chain = Chain::default();
        let (mut program, mut ran) = (1u32, 0);
        while chain.on_air(Some(program)) {
            ran += 1;
            assert!(ran < 100, "they go on for ever");
            let next = 3 - program;
            chain.ran(Some(program), Some(next));
            program = next;
        }
        assert_eq!(ran, TRIGGER_DEPTH);
        assert!(chain.on_air(Some(5)), "an operator's cut");
        // A trigger that changes nothing on program isn't a step.
        chain.ran(Some(5), Some(5));
        assert!(chain.on_air(Some(6)));
        assert_eq!(chain.depth, 0);
    }
}
