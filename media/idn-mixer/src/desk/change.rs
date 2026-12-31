//! New settings taken by the desk: what of a change is made before the desk takes it, the
//! change itself, and which levels go over the short ramp.

use super::*;

/// What the desk lacks for a settings change ([`Desk::needed_into`]): asked for first, made
/// by whoever changes it ([`Prepared::make`]), then taken in with the change. With its room
/// made ([`Needed::with_room`]) the desk's thread takes no memory to say it.
pub struct Needed {
    denoise: Vec<DenoiserNeed>,
    /// The FX buses whose effect changes to another kind.
    fx: Vec<usize>,
    /// The output patch read, and the outputs whose last stage is missing (the first, how
    /// many).
    patch: Vec<Tap>,
    last: Vec<(usize, usize)>,
    /// Longer delay lines' rings.
    rings: Rings,
}

impl Needed {
    /// Nothing noted yet, with room for all that `s` may need on a desk of `outputs`
    /// outputs.
    pub fn with_room(s: &Settings, outputs: usize) -> Needed {
        let channels = s.channels.len();
        Needed {
            denoise: Vec::with_capacity(channels + 2 * BUS_STRIPS),
            fx: Vec::with_capacity(s.fx.len()),
            patch: patch_of(s, outputs),
            last: Vec::with_capacity(outputs),
            rings: Rings::with_room(channels + outputs),
        }
    }
}

/// What a settings change needs, made before the desk takes it: noise suppressors, effect
/// units, delay lines' rings, the outputs' last stages, the output patch and the IEM lanes.
/// Empty (the default): each made as the desk comes to it, which is not for the clock
/// thread.
#[derive(Default)]
pub struct Prepared {
    /// Suppressors for channels and buses turning it on.
    denoise: Vec<MadeDenoiser>,
    /// Units for FX buses whose effect changes kind.
    fx: Vec<(usize, crate::fx::MadeFx)>,
    /// The output patch read.
    patch: Option<Vec<Tap>>,
    /// The outputs' last stages.
    last: last::MadeStages,
    /// The delay lines' rings.
    rings: Rings,
    /// The IEM flow's channels, and the talkback microphone's lane among them.
    iem: Option<(Arc<Vec<usize>>, Option<usize>)>,
}

impl Prepared {
    /// All of it for `s`, on a desk at `hz` ([`Desk::rate_hz`]): what the desk said it needs
    /// ([`Desk::needed_into`], with the same `s`). Not on the desk's thread.
    pub fn make(s: &Settings, hz: u32, needed: Needed) -> Prepared {
        let Needed {
            denoise,
            fx,
            patch,
            last,
            mut rings,
        } = needed;
        rings.make();
        Prepared {
            denoise: denoise
                .into_iter()
                .map(|n| MadeDenoiser::new(n, hz))
                .collect(),
            fx: fx
                .into_iter()
                .filter_map(|k| {
                    let e = &s.fx.get(k)?.effect;
                    Some((k, crate::fx::MadeFx::new(e, hz as f32)))
                })
                .collect(),
            last: last::MadeStages::new(s.last_stage, &last, patch.len(), hz),
            patch: Some(patch),
            rings,
            iem: Some((
                Arc::new(crate::iem::marked(s)),
                crate::iem::talkback_lane(s),
            )),
        }
    }

    /// The effect units, and the suppressors, made.
    #[cfg(test)]
    pub(crate) fn units(&self) -> usize {
        self.fx.len()
    }

    #[cfg(test)]
    pub(crate) fn denoisers(&self) -> usize {
        self.denoise.len()
    }
}

/// What a settings change replaced ([`Desk::set_normalised_with`]): the settings before, and
/// all else it let go or was handed and didn't take, freed where the caller drops it (not on
/// the desk's thread).
pub struct Replaced {
    /// The settings before.
    pub settings: Arc<Settings>,
    /// (Held only to be freed where the caller drops it.)
    _rest: ReplacedRest,
}

/// What [`Replaced`] holds to be freed: the suppressors not taken, the effect units, the
/// delay lines' rings, the output patch, the IEM list, the outputs' last stages.
type ReplacedRest = (
    Vec<MadeDenoiser>,
    Vec<(usize, crate::fx::MadeFx)>,
    Rings,
    Vec<Tap>,
    Arc<Vec<usize>>,
    (Vec<last::OutStage>, last::MadeStages),
);

/// Whether channel settings `a` and `b` differ in a level the desk ramps (its trim, mute,
/// fader, pan, sends and where it goes; as `channel_mix` and the trim take them).
pub(super) fn channel_levels_moved(a: &Channel, b: &Channel) -> bool {
    (a.trim, a.polarity, a.mute, a.fader, a.pan, a.link, a.main)
        != (b.trim, b.polarity, b.mute, b.fader, b.pan, b.link, b.main)
        || a.sends != b.sends
        || a.fx_sends != b.fx_sends
        || a.stream != b.stream
        || a.iem_only != b.iem_only
        || a.groups != b.groups
        || a.dca != b.dca
        || a.mute_groups != b.mute_groups
}

/// Whether bus settings `a` and `b` differ in a level the desk ramps (its mute, fader,
/// dim and mono, a matrix mix's sources, whether it goes into the main bus).
pub(super) fn bus_levels_moved(a: &Bus, b: &Bus) -> bool {
    (a.mute, a.fader, a.dim, a.dim_db, a.mono) != (b.mute, b.fader, b.dim, b.dim_db, b.mono)
        || a.sources != b.sources
        || a.aux_sends != b.aux_sends
        || a.to_main != b.to_main
}

impl Desk {
    /// The next slow change (a snapshot's recall) ramped over `secs` (§M.28).
    pub fn next_fade(&mut self, secs: f32) {
        self.ramps.fade = Some(secs.clamp(0.0, 10.0));
    }

    /// How long the levels of the slow change being made take, seconds: a recall's own fade
    /// (§M.28), else 0.2.
    pub(super) fn take_fade(&mut self) -> f32 {
        self.ramps.fade.take().unwrap_or(0.2)
    }

    /// The next slow change's ramp, if one was set and not used yet.
    #[cfg(test)]
    pub(crate) fn fade_pending(&self) -> Option<f32> {
        self.ramps.fade
    }

    /// New settings: filters retuned in place, EQ bands gliding to theirs (no click);
    /// levels go to theirs over `level_ramp_ms`, or over 0.2 s with `slow` (a snapshot
    /// recall), from the next block's first sample.
    pub fn set(&mut self, s: Settings, slow: bool) {
        let (n, outputs) = self.shape();
        drop(self.set_normalised(s.normalised(n, outputs), slow));
    }

    /// The settings' shape, for [`Settings::normalised`] done before [`Desk::set_normalised`].
    pub fn shape(&self) -> (usize, usize) {
        (self.settings.channels.len(), self.outputs)
    }

    /// The settings as they are now, shared: cloned or serialised by the caller with the
    /// desk let go.
    pub fn settings_arc(&self) -> Arc<Settings> {
        self.settings.clone()
    }

    /// As [`Desk::set`], for settings normalised already to [`Desk::shape`] (the work of it
    /// done by the caller, with the desk let go). The settings before, to be dropped there
    /// too.
    pub fn set_normalised(&mut self, s: Settings, slow: bool) -> Arc<Settings> {
        self.set_normalised_with(s, slow, Prepared::default())
            .settings
    }

    /// What `s` needs that the desk doesn't have ([`Desk::needed_into`]).
    pub fn needed(&self, s: &Settings) -> Needed {
        let mut needed = Needed::with_room(s, self.outputs);
        self.needed_into(s, &mut needed);
        needed
    }

    /// What `s` needs that the desk doesn't have, into `needed`, made for the same `s`
    /// ([`Needed::with_room`]): no memory is taken here. A change that still waits for its
    /// sample comes first and may take what is there now, so what it changes is needed
    /// again.
    pub fn needed_into(&self, s: &Settings, needed: &mut Needed) {
        self.denoisers_needed_into(s, &mut needed.denoise);
        let before = || self.events.waiting();
        needed.fx.clear();
        needed.fx.extend(
            (self.bus.fx.iter().zip(&s.fx).enumerate())
                .filter(|(k, (st, f))| {
                    let other = |w: &Settings| {
                        let there = w.fx.get(*k).map(|f| f.effect.kind);
                        there != Some(f.effect.kind)
                    };
                    st.fx.needs(&f.effect) || before().any(|(w, _)| other(w))
                })
                .map(|(k, _)| k),
        );
        let patch = &needed.patch[..];
        let all = before()
            .any(|(w, made)| w.last_stage != s.last_stage || made.patch.as_deref() != Some(patch));
        (self.patching.last).needed(s.last_stage, patch, all, &mut needed.last);
        let rings = &mut needed.rings;
        rings.clear();
        for (i, st) in (self.chans.strips.iter().enumerate()).take(s.channels.len()) {
            rings.want(&st.delay, strip_delay(&s.channels[s.lead_of(i)], self.hz));
        }
        for (d, &ms) in self.patching.out_delay.iter().zip(&s.output_delay) {
            rings.want(d, output_delay(ms, self.rate()));
        }
    }

    /// [`Desk::set_normalised`] with all it needs made already (suppressors made as the desk
    /// took them, a snapshot turning it on for 16 channels at 96 kHz held the clock thread
    /// 10–20 ms). What it replaced comes back, for the caller to free.
    pub fn set_normalised_with(&mut self, s: Settings, slow: bool, made: Prepared) -> Replaced {
        self.set_shared_with(Arc::new(s), slow, made)
    }

    /// [`Desk::set_normalised_with`] for settings shared already: whoever hands them over
    /// keeps a hold of them too (a change handed to the desk's own thread, which may be
    /// asked for again should that thread end with it in hand).
    /// (At the next block's first sample; [`Desk::set_shared_at`] for another. Changes still
    /// waiting for theirs are let go: they are in what is said of the settings, which every
    /// change is made from.)
    pub fn set_shared_with(&mut self, s: Arc<Settings>, slow: bool, made: Prepared) -> Replaced {
        self.events.forget();
        let over = slow.then(|| self.take_fade());
        let old = self.put_in_place(s.clone(), over, made);
        // (Those before are held in `old`: only a count goes down here.)
        drop(self.said.put_settings(s));
        old
    }

    /// `s` in force from the sample the desk is at, its levels on their way from there:
    /// `over` so many seconds (a recall), or over the desk's `level_ramp_ms`.
    ///
    /// On the clock thread, so with all of it `made` no memory is taken here, and none is
    /// given back: what is replaced, and what of `made` isn't taken, is in what it returns.
    pub(super) fn put_in_place(
        &mut self,
        s: Arc<Settings>,
        over: Option<f32>,
        made: Prepared,
    ) -> Replaced {
        let Prepared {
            denoise: mut made_nr,
            fx: mut made_fx,
            patch: made_patch,
            last: mut made_last,
            mut rings,
            iem: made_iem,
        } = made;
        let (hz, rate) = (self.hz, self.rate());
        self.take_denoisers(&s, &mut made_nr);
        self.settle_denoisers(&s);
        // A linked pair's filters are its first channel's, as the rest of its strip (each
        // side took its own: an 80 Hz cut set on the pair filtered one side; a bug
        // round).
        for (i, st) in self
            .chans
            .strips
            .iter_mut()
            .enumerate()
            .take(s.channels.len())
        {
            let c = &s.channels[s.lead_of(i)];
            st.hpf.tune(Shape::HighPass, rate, c.hpf, c.hpf_slope);
            st.lpf.tune(Shape::LowPass, rate, c.lpf, c.lpf_slope);
            // Room in its delay lines for what the settings ask.
            st.delay.reserve_from(strip_delay(c, hz), &mut rings);
        }
        for (d, &ms) in self.patching.out_delay.iter_mut().zip(&s.output_delay) {
            d.reserve_from(output_delay(ms, rate), &mut rings);
        }
        // (EQ changes glide there in the blocks that follow: see `glide`.)
        let short = level_ramp(s.level_ramp_ms, hz);
        let moved = self.events.moved();
        match over {
            // (Every level follows a new fade.)
            Some(secs) => moved.recall(short.max((secs * rate) as u32)),
            // (While a recall's fade runs, the levels this change moves go over the short
            // way, the rest keep fading: a mute took the rest of a 10 s fade, the feedback
            // with it.)
            None => moved.by_hand(short, &self.settings, &s),
        }
        // Effects of a new kind, the units they replace handed back.
        for (k, (st, f)) in self.bus.fx.iter_mut().zip(&s.fx).enumerate() {
            let ahead = made_fx.iter_mut().find(|(i, _)| *i == k).map(|(_, m)| m);
            st.fx.prepare_with(&f.effect, rate, ahead);
        }
        self.patching.settings_gen += 1;
        // The IEM flow's channels (§M.26), each linked pair's two sides.
        let (iem, talkback) = match made_iem {
            Some(m) => m,
            None => (
                Arc::new(crate::iem::marked(&s)),
                crate::iem::talkback_lane(&s),
            ),
        };
        // (The list not taken, new or old, goes back to be freed.)
        let old_iem = if *self.patching.iem != *iem {
            std::mem::replace(&mut self.patching.iem, iem)
        } else {
            iem
        };
        self.patching.iem_talkback = talkback;
        // The output patch, read by the caller.
        let patch = match made_patch {
            Some(p) if p.len() == self.outputs => p,
            _ => patch_of(&s, self.outputs),
        };
        // The outputs' last stages for it: those that still fit go on as they are.
        let old_last = (self.patching.last).set(s.last_stage, &patch, hz, &mut made_last);
        let old_patch = std::mem::replace(
            &mut self.patching.patch,
            (self.patching.settings_gen, patch),
        )
        .1;
        Replaced {
            settings: std::mem::replace(&mut self.settings, s),
            _rest: (
                made_nr,
                made_fx,
                rings,
                old_patch,
                old_iem,
                (old_last, made_last),
            ),
        }
    }
}

/// An output's delay of `ms`, in samples at `rate`.
fn output_delay(ms: f32, rate: f32) -> usize {
    (ms * rate / 1000.0).round() as usize
}

/// The samples a level takes to its new value: `ms` at `hz`, one at the least.
pub(super) fn level_ramp(ms: f32, hz: u32) -> u32 {
    ((ms * hz as f32 / 1000.0).round() as u32).max(1)
}
