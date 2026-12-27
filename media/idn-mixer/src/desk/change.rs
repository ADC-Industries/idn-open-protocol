//! New settings taken by the desk: what of a change is made with the desk let go, the
//! change itself, and which levels go over the short ramp.

use super::*;

/// What a settings change needs that can be made with the desk let go:
/// noise suppressors, effect units, the output patch and the IEM lanes. Empty (the
/// default): all made under the desk's lock, as before.
#[derive(Default)]
pub struct Prepared {
    /// Suppressors for channels and buses turning it on ([`Desk::denoisers_needed`]).
    pub denoise: Vec<MadeDenoiser>,
    /// Units for FX buses whose effect changes kind ([`Desk::fx_needed`]).
    pub fx: Vec<(usize, crate::fx::MadeFx)>,
    /// The output patch read.
    patch: Option<Vec<Tap>>,
    /// The IEM flow's channels, and the talkback microphone's lane among them.
    iem: Option<(Arc<Vec<usize>>, Option<usize>)>,
}

impl Prepared {
    /// All of it for `s`, on a desk of `outputs` outputs at `hz` ([`Desk::rate_hz`]), with
    /// the desk let go: the suppressors `denoise` and the units for FX buses `fx`, as the
    /// desk said it needs them.
    pub fn make(
        s: &Settings,
        outputs: usize,
        hz: u32,
        denoise: Vec<DenoiserNeed>,
        fx: Vec<usize>,
    ) -> Prepared {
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
            patch: Some(patch_of(s, outputs)),
            iem: Some((
                Arc::new(crate::iem::marked(s)),
                crate::iem::talkback_lane(s),
            )),
        }
    }
}

/// What a settings change replaced ([`Desk::set_normalised_with`]): the settings before,
/// and the effect units, output patch and IEM list let go, all freed where the caller
/// drops it (with the desk let go).
pub struct Replaced {
    /// The settings before.
    pub settings: Arc<Settings>,
    /// (Held only to be freed where the caller drops it.)
    _rest: ReplacedRest,
}

/// What [`Replaced`] holds to be freed: the effect units, the output patch, the IEM list.
type ReplacedRest = (Vec<(usize, crate::fx::MadeFx)>, Vec<Tap>, Arc<Vec<usize>>);

/// Whether channel settings `a` and `b` differ in a level the desk ramps (its trim, mute,
/// fader, pan, sends and where it goes; as `channel_mix` and the trim take them).
fn channel_levels_moved(a: &Channel, b: &Channel) -> bool {
    (a.trim, a.polarity, a.mute, a.fader, a.pan, a.link, a.main)
        != (b.trim, b.polarity, b.mute, b.fader, b.pan, b.link, b.main)
        || a.sends != b.sends
        || a.fx_sends != b.fx_sends
        || a.stream != b.stream
        || a.groups != b.groups
        || a.dca != b.dca
        || a.mute_groups != b.mute_groups
}

/// Whether bus settings `a` and `b` differ in a level the desk ramps (its mute, fader,
/// dim and mono, a matrix mix's sources).
fn bus_levels_moved(a: &Bus, b: &Bus) -> bool {
    (a.mute, a.fader, a.dim, a.dim_db, a.mono) != (b.mute, b.fader, b.dim, b.dim_db, b.mono)
        || a.sources != b.sources
        || a.aux_sends != b.aux_sends
}

impl Desk {
    /// The next slow change (a snapshot's recall) ramped over `secs` (§M.28).
    pub fn next_fade(&mut self, secs: f32) {
        self.ramps.fade = Some(secs.clamp(0.0, 10.0));
    }

    /// The next slow change's ramp, if one was set and not used yet.
    #[cfg(test)]
    pub(crate) fn fade_pending(&self) -> Option<f32> {
        self.ramps.fade
    }

    /// New settings: filters retuned in place, EQ bands gliding to theirs (no click);
    /// gains ramp within a block, or over 0.2 s with `slow` (a snapshot recall).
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

    /// The FX buses whose effect `s` changes to another kind: their units made by the
    /// caller with the desk let go ([`Prepared::make`]).
    pub fn fx_needed(&self, s: &Settings) -> Vec<usize> {
        (0..self.bus.fx.len().min(s.fx.len()))
            .filter(|&k| self.bus.fx[k].fx.needs(&s.fx[k].effect))
            .collect()
    }

    /// [`Desk::set_normalised`] with what could be made with the desk let go made already
    /// (suppressors made under the desk's lock, a snapshot turning it on for
    /// 16 channels at 96 kHz held the clock thread 10–20 ms; effect units, the
    /// output patch and the IEM lanes too). What it replaced comes back, for the caller to
    /// free with the desk let go.
    pub fn set_normalised_with(&mut self, s: Settings, slow: bool, made: Prepared) -> Replaced {
        let Prepared {
            denoise: made_nr,
            fx: mut made_fx,
            patch: made_patch,
            iem: made_iem,
        } = made;
        let (hz, rate) = (self.hz, self.rate());
        // Noise suppression made here, not on the clock thread (at 44.1 and 96 kHz the
        // network's makes two resamplers); mostly made already.
        self.take_denoisers(&s, made_nr);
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
            // Room in its delay lines for what the settings ask, made here (the clock
            // thread grew them as it came to them).
            st.delay.reserve(strip_delay(c, hz));
        }
        for (d, &ms) in self.patching.out_delay.iter_mut().zip(&s.output_delay) {
            d.reserve((ms * rate / 1000.0).round() as usize);
        }
        // (EQ changes glide there in the blocks that follow: see `glide`.)
        if slow {
            // 0.2 s at any block size (100 blocks was 67 ms at 32 samples, 0.53 s at 256),
            // or a recall's own fade (§M.28).
            let secs = f64::from(self.ramps.fade.take().unwrap_or(0.2));
            self.ramps.ramp = ((secs * f64::from(hz)) as usize / self.block).max(1);
            // (Every level follows a new fade.)
            self.take_levels(None);
        } else {
            // Any change over about 2 ms at the least: 3 blocks at 32, 2 at 64, 1 from 128.
            let short = dsp::ramp_samples(hz).div_ceil(self.block);
            if self.ramps.ramp > short {
                // A recall's fade runs (§M.28): the levels this change moves go over the
                // short ramp, the rest keep fading (a mute took the rest of a 10 s fade,
                // the feedback with it).
                self.take_levels(Some(&s));
            }
            self.ramps.ramp = self.ramps.ramp.max(short);
            self.ramps.quick = self.ramps.quick.max(short);
        }
        // Effects of a new kind made here, not on the clock thread; made ahead by
        // the caller where it could, the units they replace handed back.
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
        // The output patch read here, with the desk's lock (not on the clock thread, where
        // it was parsed into a new list after every change); read by
        // the caller with the desk let go where it could.
        let patch = match made_patch {
            Some(p) if p.len() == self.outputs => p,
            _ => patch_of(&s, self.outputs),
        };
        let old_patch = std::mem::replace(
            &mut self.patching.patch,
            (self.patching.settings_gen, patch),
        )
        .1;
        let s = Arc::new(s);
        // (Said first, while the desk holds those before: only a count goes down here.)
        drop(self.said.put_settings(s.clone()));
        Replaced {
            settings: std::mem::replace(&mut self.settings, s),
            _rest: (made_fx, old_patch, old_iem),
        }
    }

    /// The strips (and talkback) whose levels a change to `new` moves, from the settings
    /// now, marked to reach them over the short ramp while a recall's fade runs; `None`:
    /// none (a new fade). Off the clock thread, nothing made or freed.
    fn take_levels(&mut self, new: Option<&Settings>) {
        let Some(new) = new else {
            for st in &mut self.chans.strips {
                st.taken = false;
            }
            for b in [
                &mut self.bus.main,
                &mut self.bus.stream,
                &mut self.bus.monitor,
            ]
            .into_iter()
            .chain(&mut self.bus.aux)
            .chain(&mut self.bus.groups)
            .chain(&mut self.bus.matrix)
            .chain(&mut self.bus.fx)
            {
                b.taken = false;
            }
            self.ramps.talk_taken = false;
            return;
        };
        let old = self.settings.clone();
        // (A DCA's or a mute group's change reaches every channel in it.)
        let all = old.dca != new.dca || old.mute_groups != new.mute_groups;
        let moved = |i: usize| match (old.channels.get(i), new.channels.get(i)) {
            (Some(a), Some(b)) => channel_levels_moved(a, b),
            _ => true,
        };
        for (i, st) in self.chans.strips.iter_mut().enumerate() {
            st.taken |= all || moved(i) || moved(new.lead_of(i));
        }
        let talkback = old.talkback != new.talkback;
        self.ramps.talk_taken |= talkback;
        // (Talkback dims the main bus too.)
        self.bus.main.taken |= talkback || bus_levels_moved(&old.main, &new.main);
        self.bus.stream.taken |= bus_levels_moved(&old.stream, &new.stream);
        self.bus.monitor.taken |= bus_levels_moved(&old.monitor, &new.monitor);
        for (states, (a, b)) in [
            (&mut self.bus.aux, (&old.aux, &new.aux)),
            (&mut self.bus.groups, (&old.groups, &new.groups)),
            (&mut self.bus.matrix, (&old.matrix, &new.matrix)),
            (&mut self.bus.fx, (&old.fx, &new.fx)),
        ] {
            for (st, (a, b)) in states.iter_mut().zip(a.iter().zip(b)) {
                st.taken |= bus_levels_moved(a, b);
            }
        }
    }
}
