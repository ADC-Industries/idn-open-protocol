//! How the program is mixed, chosen by the frame clock (spec/extensions/idn-switcher.md §S.9):
//! linear mixing tried on the compositor's GPU before the first frame, the choice followed from
//! frame to frame ([`crate::mixing::Chooser`]), and what goes with it: the inputs ask their
//! sources for all their bits while the mix takes them, and an HDR program is sent from the GPU.

use super::*;
#[cfg(feature = "gpu")]
use crate::mixing::{Change, MixingPrefs, MixingSetting, Trial};
use crate::mixing::{Chooser, Mode};
#[cfg(feature = "gpu")]
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

/// The mixing from frame to frame.
#[derive(Default)]
pub(super) struct MixRun {
    pub(super) chooser: Chooser,
    /// What composes is known: the GPU was tried, or there is none.
    settled: bool,
    /// A trial under way beside the program (the setting was changed to one that needs it).
    #[cfg(feature = "gpu")]
    trying: Option<Receiver<Tried>>,
}

impl MixRun {
    /// Whether the inputs ask their sources for more than 8 bits, with `prefs` and a GPU asked
    /// for (`gpu`): while the program is mixed in linear light, and while it may turn out to be.
    fn deep(&self, prefs: &crate::mixing::MixingPrefs, gpu: bool) -> bool {
        match self.settled {
            true => self.chooser.mode() == Mode::Linear,
            false => gpu && prefs.setting != crate::mixing::MixingSetting::Coded,
        }
    }
}

/// Whether an input that connects now asks its source for more than 8 bits.
pub(super) fn asks_deep(sh: &Shared) -> bool {
    let prefs = sh.state.lock_ok().mixing;
    sh.comp.mixing.lock_ok().deep(&prefs, sh.cfg.gpu)
}

/// Whether the program is mixed in linear light now: an input's picture then keeps what its
/// source sent beside its 8 bits.
pub(super) fn mixes_light(sh: &Shared) -> bool {
    sh.comp.linear.load(Ordering::Relaxed)
}

/// The mode is what it is now: the inputs that asked their sources for other pictures than it
/// takes connect again, each at a moment nobody sees. (One that asked for more bits than are
/// taken now stays as it is where its source has no more than 8.)
fn ask_inputs(sh: &Shared) {
    let deep = asks_deep(sh);
    for slot in sh.inputs.lock_ok().values() {
        ask(slot, deep);
    }
}

/// As [`ask_inputs`], for one that has just been seen to send what it does: the mode may have
/// changed as it connected.
pub(super) fn ask_input(sh: &Shared, slot: &Slot) {
    ask(slot, asks_deep(sh));
}

fn ask(slot: &Slot, deep: bool) {
    let link = &slot.link;
    if link.input_cfg.get().is_some()
        && link.active.load(Ordering::Relaxed)
        && link.asked_deep.load(Ordering::Relaxed) != deep
        && (deep || link.comes_deep.load(Ordering::Relaxed))
    {
        link.reopen_unseen.store(true, Ordering::Relaxed);
    }
}

/// The CPU composes from the start, or since the frame clock was started again: it mixes the
/// samples as they are.
pub(super) fn without_gpu(sh: &Shared, rs: &State) {
    let (first, change) = {
        let mut run = sh.comp.mixing.lock_ok();
        let first = !std::mem::replace(&mut run.settled, true);
        let change = match run.chooser.mode() {
            Mode::Linear => run.chooser.lost(nothing_on_air(rs)),
            Mode::Coded => None,
        };
        (first, change)
    };
    sh.comp.linear.store(false, Ordering::Relaxed);
    if let Some(c) = &change {
        idn_open_protocol::log::log(&format!(
            "switcher: the program is mixed on its coded samples ({})",
            c.why.text()
        ));
        bump(&mut sh.state.lock_ok(), &sh.changed);
    }
    if first || change.is_some() {
        ask_inputs(sh);
    }
}

/// Whether nothing is on the program, so that no one sees how it is mixed: it is empty with no
/// transition or clip over it, or faded to black.
pub(super) fn nothing_on_air(s: &State) -> bool {
    s.ftb_level >= 1.0 || (s.program.is_none() && !blending(s) && clip_of(s).is_none())
}

/// What a trial gives: what it found, and the passes it made for the compositor to take.
#[cfg(feature = "gpu")]
pub(super) type Tried = (Trial, Option<crate::gpu::MixPasses>);

/// A trial of linear mixing on a compositor's GPU.
#[cfg(feature = "gpu")]
pub(super) struct Trying {
    size: (usize, usize),
    hdr: idn_open_protocol::color::Transfer,
    /// How long a frame may take there: its length, or how long it is looked for where it goes
    /// out in its own turn ([`SwitcherConfig::same_frame`]).
    period: Duration,
    /// The frames measured; 0: only whether it works.
    frames: u32,
}

#[cfg(feature = "gpu")]
impl Trying {
    /// The trial `prefs` ask for; `None`: they need none.
    pub(super) fn of(cfg: &SwitcherConfig, prefs: &MixingPrefs) -> Option<Trying> {
        let frames = match prefs.setting {
            MixingSetting::Coded => return None,
            MixingSetting::Linear => 0,
            MixingSetting::Auto => prefs.trial_frames.clamp(1, 600),
        };
        let (num, den) = (cfg.fps.0.max(1) as u64, cfg.fps.1.max(1) as u64);
        let period = Duration::from_nanos(1_000_000_000 * den / num);
        Some(Trying {
            size: (cfg.width, cfg.height),
            hdr: cfg.hdr,
            period: match same_frame_set(cfg) {
                true => gpu_wait_of(cfg, period),
                false => period,
            },
            frames,
        })
    }

    /// Run on `seed`'s device, by a compositor of its own (one that fails leaves the program's
    /// as it is).
    pub(super) fn run(self, seed: &crate::gpu::GpuSeed) -> Tried {
        let (w, h) = self.size;
        let mut g = crate::gpu::Gpu::from_seed(seed, w, h);
        if self.hdr != idn_open_protocol::color::Transfer::Sdr {
            g.set_hdr(self.hdr);
        }
        let trial = g.try_linear(self.size, self.period, self.frames);
        let works = matches!(trial, Trial::Took { .. } | Trial::Works);
        let passes = works.then(|| g.into_mix()).flatten();
        (trial, passes)
    }
}

/// Before the clock's first frame on `g`: linear mixing tried there and the first choice made;
/// for a clock started again, the choice as it was.
#[cfg(feature = "gpu")]
pub(super) fn begin(sh: &Shared, g: &mut crate::gpu::Gpu) {
    let prefs = sh.state.lock_ok().mixing;
    if !sh.comp.mixing.lock_ok().chooser.decided() {
        // (Not under the lock: it takes as long as the shaders take to compile.)
        let (trial, passes) = match Trying::of(&sh.cfg, &prefs) {
            Some(t) => {
                let (trial, passes) = t.run(&g.seed());
                (Some(trial), passes)
            }
            None => (None, None),
        };
        if let Some(p) = passes {
            g.give_mix(p);
        }
        let said = {
            let mut run = sh.comp.mixing.lock_ok();
            let mode = run.chooser.start(&prefs, trial);
            format!("{} ({})", in_words(mode), run.chooser.why())
        };
        idn_open_protocol::log::log(&format!("switcher: the program is mixed {said}"));
    }
    sh.comp.mixing.lock_ok().settled = true;
    follow(sh, g);
    ask_inputs(sh);
    bump(&mut sh.state.lock_ok(), &sh.changed);
}

/// A compositor made again after the GPU failed, with what trying it found: linear mixing comes
/// back once nothing is on the program.
#[cfg(feature = "gpu")]
pub(super) fn again(sh: &Shared, g: &mut crate::gpu::Gpu, tried: Option<Tried>) {
    let mut run = sh.comp.mixing.lock_ok();
    run.trying = None;
    if let Some((trial, passes)) = tried {
        run.chooser.tried(trial);
        if let Some(p) = passes {
            g.give_mix(p);
        }
    }
}

/// How this frame is mixed, set on `g`: `late` when the frame is left out, as the GPU is still
/// busy. A change (only while nothing is on the program) is said in the log and the state.
#[cfg(feature = "gpu")]
pub(super) fn choose_mixing(sh: &Shared, rs: &State, g: &mut crate::gpu::Gpu, late: bool) {
    let off_air = nothing_on_air(rs);
    let change = {
        let mut run = sh.comp.mixing.lock_ok();
        let got = run.trying.as_ref().map(Receiver::try_recv);
        match got {
            None | Some(Err(TryRecvError::Empty)) => {}
            Some(Ok((trial, passes))) => {
                run.trying = None;
                run.chooser.tried(trial);
                if let Some(p) = passes {
                    g.give_mix(p);
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                run.trying = None;
                (run.chooser).tried(Trial::Failed("its trial stopped".into()));
            }
        }
        // (It takes the GPU's time: begun only while nothing is on the program either.)
        if off_air
            && run.trying.is_none()
            && run.chooser.needs_trial(&rs.mixing)
            && let Some(t) = Trying::of(&sh.cfg, &rs.mixing)
        {
            run.trying = Some(beside(sh, t, g.seed()));
        }
        run.chooser.next(&rs.mixing, late, off_air)
    };
    g.shoulder = rs.mixing.shoulder;
    if let Some(c) = change {
        say(&c);
        follow(sh, g);
        ask_inputs(sh);
        bump(&mut sh.state.lock_ok(), &sh.changed);
    }
}

/// The trial `t` on a thread of its own, on `seed`'s device, beside the program. What tells of
/// it (a thread that can't start: nothing ever, it is gone).
#[cfg(feature = "gpu")]
fn beside(sh: &Shared, t: Trying, seed: crate::gpu::GpuSeed) -> Receiver<Tried> {
    let (tx, rx) = sync_channel(1);
    let alive = sh.alive.clone();
    let spawned = std::thread::Builder::new()
        .name("idn-switcher-gt".into())
        .spawn(move || {
            // (Let go last: what it made first.)
            let (_alive, tx, seed) = (alive, tx, seed);
            let tried = t.run(&seed);
            idn_common::memory::trim();
            // (The switcher ended meanwhile, or has another GPU: let go here.)
            let _ = tx.send(tried);
        });
    if let Err(e) = spawned {
        idn_open_protocol::log::log(&format!("switcher: no thread to try linear mixing ({e})"));
    }
    rx
}

/// The GPU failed: the CPU composes, on the coded samples, whatever is on the program.
#[cfg(feature = "gpu")]
pub(super) fn gpu_failed(sh: &Shared, rs: &State) {
    sh.comp.mixing.lock_ok().trying = None;
    without_gpu(sh, rs);
    // (The next GPU is tried again, also where this one mixed coded samples.)
    sh.comp.mixing.lock_ok().chooser.lost(true);
}

/// `g` mixes as was chosen, and the rest goes with it.
#[cfg(feature = "gpu")]
fn follow(sh: &Shared, g: &mut crate::gpu::Gpu) {
    let linear = sh.comp.mixing.lock_ok().chooser.mode() == Mode::Linear;
    g.mixing = match linear {
        true => crate::gpu::Mixing::Linear,
        false => crate::gpu::Mixing::Coded,
    };
    sh.comp.linear.store(linear, Ordering::Relaxed);
    // An HDR program goes out from the GPU too, and only from there where all that takes it does
    // so. (Not the outputs on a GPU made after one failed.)
    if sh.outs.program_hdr.is_some() && !sh.comp.gpu_lost.load(Ordering::Relaxed) {
        let there = hdr_is_there(linear, g.hdr_pass_runs());
        sh.outs.program_out.use_gpu(there.then(|| g.hand_in()));
    }
}

/// Whether an HDR program's 16 bits are made on the GPU, mixed in linear light (`linear`) or on
/// its coded samples by the pass for them (`pass`): else the CPU makes it HDR from its 8, and it
/// goes out from memory.
#[cfg(feature = "gpu")]
fn hdr_is_there(linear: bool, pass: bool) -> bool {
    linear || pass
}

/// The HDR program's output has the GPU while its pictures are made there, and not while the CPU
/// makes them (they are too large for the GPU's 16-bit pass): what takes them on the GPU would
/// wait for pictures that come from memory. Asked each frame; a change is said in the log.
#[cfg(feature = "gpu")]
pub(super) fn hdr_output(sh: &Shared, g: &crate::gpu::Gpu) {
    if sh.outs.program_hdr.is_none() || sh.comp.gpu_lost.load(Ordering::Relaxed) {
        return;
    }
    let out = &sh.outs.program_out;
    let there = hdr_is_there(mixes_light(sh), g.hdr_pass_runs());
    if there == out.gpu().is_some() {
        return;
    }
    out.use_gpu(there.then(|| g.hand_in()));
    idn_open_protocol::log::log(match there {
        true => "switcher: the HDR program goes out from the GPU again",
        false => {
            "switcher: the HDR program goes out from memory, to recordings and streams too: the CPU makes it HDR"
        }
    });
}

/// A mode as the log has it.
#[cfg(feature = "gpu")]
fn in_words(mode: Mode) -> &'static str {
    match mode {
        Mode::Coded => "on its coded samples",
        Mode::Linear => "in linear light",
    }
}

#[cfg(feature = "gpu")]
fn say(c: &Change) {
    idn_open_protocol::log::log(&format!(
        "switcher: the program is mixed {} from now on ({})",
        in_words(c.to),
        c.why.text()
    ));
}
