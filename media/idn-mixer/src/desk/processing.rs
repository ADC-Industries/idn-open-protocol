//! A desk's block: every channel through its chain into the buses, the buses through
//! theirs, the meters; and its automation (snapshots recalled over time).

use super::*;
use idn_common::pcm::clean;

mod stages;

impl Desk {
    /// One block: `input[i]` (desk input i, self.block samples each; missing inputs are
    /// silence) to `out` (the desk outputs, by the output patch).
    ///
    /// At rest: once every input and output has been exactly silent for [`REST_AFTER`]
    /// (the meters and loudness windows settled, every tail died away), with no plugins
    /// and no fader ramp running, the desk outputs silence without running its chains, until a
    /// sample arrives or a setting changes (an idle desk took ~5% of a core). A channel's
    /// fade-in waits for its sound, as it does parked.
    pub fn process(&mut self, input: &[Vec<f32>], out: &mut [Vec<f32>]) {
        self.process_fetched(input, out, None);
    }

    /// [`Desk::process`] with the last block's plugin results waited for already, with
    /// the desk let go ([`Desk::plugin_ask`]): the same sound, sample for
    /// sample. Results from another host or for another block (the plugins changed
    /// meanwhile) aren't used: the block asks the host itself, as [`Desk::process`].
    pub fn process_fetched(
        &mut self,
        input: &[Vec<f32>],
        out: &mut [Vec<f32>],
        fetched: Option<Fetched>,
    ) {
        // A round-trip test (§M.28.2): its input listened to, its output after the block.
        let testing = self.round_trip_active();
        if testing {
            self.round_trip_listen(input);
        }
        self.process_inner(input, out, fetched);
        if testing {
            self.round_trip_send(out);
        }
    }

    fn process_inner(
        &mut self,
        input: &[Vec<f32>],
        out: &mut [Vec<f32>],
        fetched: Option<Fetched>,
    ) {
        let quiet_in = input.iter().all(|c| c.iter().all(|&v| v == 0.0));
        let settings = Arc::as_ptr(&self.settings) as usize;
        let still = quiet_in
            && settings == self.rest.quiet_settings
            && self.inserts.chains.is_empty()
            && self.ramps.ramp <= 1;
        if still && self.rest.quiet_blocks >= self.rest_after {
            for o in out.iter_mut() {
                o.fill(0.0);
            }
            return;
        }
        self.process_block(input, out, fetched);
        let quiet_out = out.iter().all(|o| o.iter().all(|&v| v == 0.0));
        if still && quiet_out {
            self.rest.quiet_blocks = self.rest.quiet_blocks.saturating_add(1);
        } else {
            self.rest.quiet_blocks = 0;
            self.rest.quiet_settings = settings;
        }
    }

    /// One block through the desk's stages in order: the channels (inputs, inserts,
    /// automation, mix), talkback, the bus stages and their faders, the meters, the
    /// plugins and the outputs.
    fn process_block(
        &mut self,
        input: &[Vec<f32>],
        out: &mut [Vec<f32>],
        fetched: Option<Fetched>,
    ) {
        let (hz, rate) = (self.hz, self.rate());
        let secs = self.block as f32 / rate;
        // (A clone of the settings' Arc, so that the stages below can take `self`.)
        let settings = self.settings.clone();
        let s = &*settings;
        self.clear_sums();
        let ramp = self.ramps.ramp.max(1) as f32;
        // (The short ramp, for the levels a change moved during a recall's fade.)
        let quick = self.ramps.quick.max(1) as f32;
        // Last block's plugin results, if they came in time (else that block goes on dry,
        // counted late). This block is sent whether or not they came: the plugins get
        // every block, in order. (Not sent after a late answer, the plugins' sound had a
        // block cut out of it each time the host was a moment late: a click in a reverb's
        // tail, a block missing from what a send plugin sends on. A host that is behind
        // answers each block by the time it was given, without the chains not done.)
        let seq = self.inserts.seq;
        self.inserts.seq += 1;
        let plugins = self
            .inserts
            .plugins
            .clone()
            .filter(|_| !self.inserts.chains.is_empty());
        // (Waited for already with the desk let go, when they are this host's for that
        // block.)
        let results = match (&plugins, self.inserts.sent) {
            (Some(p), true) => match fetched {
                Some(f) if f.host == host_key(p) && f.seq == seq - 1 => f.results,
                _ => p.take(seq - 1, plugin_wait(self.block, hz)),
            },
            _ => None,
        };
        let got = results.is_some();
        let send = plugins.is_some();
        let mut results = results.unwrap_or_default();
        // A plugin's NaN or infinity would stay in every filter after it (the bus silent
        // or full scale for the rest of the run, bypassed or not): silence instead.
        for r in results.iter_mut() {
            clean(&mut r.data);
        }
        let results = results;
        let block = self.block;
        let result = |id: u32| {
            results
                .iter()
                .find(|r| r.chain == id && r.frames as usize == block)
        };
        let expect = std::mem::take(&mut self.inserts.expect);
        let late = |id: u32| expect.contains(&id) && result(id).is_none();
        // The chains' signals this block, sent at the end: into the buffers of blocks
        // before (no allocation per block).
        let mut out_chains = Outgoing {
            buf: std::mem::take(&mut self.inserts.outgoing),
            n: 0,
            send,
            block,
        };
        // The channels: inputs up to the insert point, inserts, automation, then their mix.
        let (active, run) = self.channels_in(s, input);
        let chain_tier = self.channel_inserts(s, &run, &mut out_chains, &result, &late);
        Desk::automate(
            s,
            &self.chans.pre,
            &mut self.auto,
            &self.patching.on_air,
            &mut self.metering.meters.channel_auto,
            &run,
            secs,
        );
        let (group_fed, mut aux_fed, fx_fed, stream_fed) = self.channel_feeds(s, &run);
        self.channel_mix(&run, chain_tier, ramp, quick);
        if self.ramps.ramp > 1 {
            self.ramps.ramp -= 1;
        }
        if self.ramps.quick > 1 {
            self.ramps.quick -= 1;
        }
        self.talkback_to_buses(s, ramp, quick);
        // The bus stages, in order: groups and FX returns; main, aux and stream; matrix
        // mixes and headphones.
        self.group_fx_dynamics(s, &group_fed, &mut aux_fed, &fx_fed, rate, &mut out_chains);
        self.group_fx_returns(s, &result, &late, ramp, quick);
        self.fx_aux_sends(s, &mut aux_fed, ramp, quick);
        self.main_aux_dynamics(s, &aux_fed, stream_fed, &mut out_chains, &result, &late);
        self.main_aux_faders(s, ramp, quick);
        self.matrix_mixes(s, &mut out_chains, ramp, quick);
        self.headphones_mix(s, &mut out_chains);
        self.last_stage(s, &result, &late, ramp, quick);
        self.bus_meters(s, secs);
        self.feedback_rings(s);
        // This block to the plugins.
        if let Some(p) = &plugins {
            if send {
                let within = self
                    .inserts
                    .next_due
                    .map(|due| results_within(due, block, hz));
                p.submit_within(seq, &out_chains.buf[..out_chains.n], within);
            }
            self.inserts.sent = send;
            self.inserts.sent_n = if send { out_chains.n } else { 0 };
            let mut e = expect;
            e.clear();
            e.extend(self.inserts.chains.keys().copied());
            self.inserts.expect = e;
        } else {
            self.inserts.sent = false;
            self.inserts.sent_n = 0;
        }
        // The results' buffers back to the host they came from, to be filled again: not
        // freed here, on the clock thread with the desk's lock held.
        if got && let Some(p) = &plugins {
            p.recycle(results);
        }
        self.inserts.outgoing = out_chains.buf;
        self.desk_outputs(s, input, out, rate);
        self.chans.active_buf = active;
        self.rest.run_buf = run;
    }

    /// Per channel, up to the insert point: its input, trim, delay, filters, gate, EQ,
    /// compressor, limiter. A parked channel is silence, with nothing run.
    // (Inlined: its one caller is the block, on the clock thread; out of line the desk
    // took 2% longer a block.)
    #[inline(always)]
    #[allow(clippy::needless_range_loop)] // parallel lists, as in `process`
    fn channel_inputs(
        &mut self,
        input: &[Vec<f32>],
        active: &[bool],
        run: &[bool],
        any_denoise: bool,
    ) {
        let (hz, rate) = (self.hz, self.rate());
        let s = &self.settings;
        let n = s.channels.len();
        let secs = self.block as f32 / rate;
        let (ramp, quick) = (
            self.ramps.ramp.max(1) as f32,
            self.ramps.quick.max(1) as f32,
        );
        for i in 0..n {
            // At rest in its bank (§M.24): silence through, its strip as it was; muted, its
            // input still metered (cheaply: its source, trimmed).
            if active[i] && !run[i] {
                self.lineup.at[i].fill(0.0);
                // (Its taps too: a send or an output taken there read the last block it
                // ran; a bug run.)
                self.chans.tap_in[i].fill(0.0);
                self.chans.tap_pre_eq[i].fill(0.0);
                self.chans.tap_post_eq[i].fill(0.0);
                self.metering.meters.channel_gr[i] = (0.0, 0.0, 0.0, 0.0);
                self.metering.meters.channel_out[i] = Meter::default();
                if self.rest.rested_muted[i] {
                    let own = &s.channels[i];
                    let trim = db(s.channels[s.lead_of(i)].trim);
                    let src = if self.chans.on_b[i] {
                        own.input_b
                    } else {
                        own.source.unwrap_or(i + 1)
                    };
                    match input
                        .get(src.wrapping_sub(1))
                        .filter(|v| v.len() >= self.block)
                    {
                        Some(v) => {
                            let x = &mut self.lineup.at[i];
                            x.copy_from_slice(&v[..self.block]);
                            clean(x);
                            for v in x.iter_mut() {
                                *v *= trim;
                            }
                            self.metering.meters.channel_in[i].take(&self.lineup.at[i], secs);
                            self.lineup.at[i].fill(0.0);
                        }
                        None => self.metering.meters.channel_in[i] = Meter::default(),
                    }
                } else {
                    self.metering.meters.channel_in[i] = Meter::default();
                }
                continue;
            }
            if !active[i] {
                // (Its taps with it: an output patched to one played its last block over
                // and over.)
                self.lineup.at[i].fill(0.0);
                self.chans.tap_in[i].fill(0.0);
                self.chans.tap_pre_eq[i].fill(0.0);
                self.chans.tap_post_eq[i].fill(0.0);
                self.metering.meters.channel_in[i] = Meter::default();
                self.metering.meters.channel_gr[i] = (0.0, 0.0, 0.0, 0.0);
                self.chans.on_b[i] = false;
                let st = &mut self.chans.strips[i];
                st.fade_in = channel_fade(hz);
                // Its delay lines start silent when it comes back, and what its suppressor
                // still holds is waited out, as a strip waking afresh (they played the
                // sound from when it was parked, at full level). Nothing
                // made or freed.
                st.delay.restart();
                st.nr_dry.restart();
                if st.nr_on && st.denoise.is_some() {
                    st.nr_gain = 0.0;
                    st.nr_wait = denoise_wait(hz);
                }
                continue;
            }
            // A linked pair's second channel uses the first's settings.
            let c = &s.channels[s.lead_of(i)];
            let st = &mut self.chans.strips[i];
            let x = &mut self.lineup.at[i];
            let own = &s.channels[i];
            let a = own.source.unwrap_or(i + 1);
            let b = own.input_b;
            let alive = |k: usize| {
                self.patching
                    .live
                    .get(k.wrapping_sub(1))
                    .copied()
                    .unwrap_or(false)
            };
            let use_b = b > 0 && (own.use_b || own.failover && !alive(a) && alive(b));
            self.chans.on_b[i] = use_b;
            let source = if use_b { b } else { a };
            match input.get(source.wrapping_sub(1)) {
                // A source's NaN or infinity (IDF3 float carries them as they are) or an
                // absurd level (a fowt scale of 1e38) would stay in every filter of the
                // strip: silence, and +36 dBFS at most.
                Some(v) if v.len() >= self.block => {
                    x.copy_from_slice(&v[..self.block]);
                    clean(x);
                }
                _ => x.fill(0.0),
            }
            // Coming on: its input faded in from silence (every tap and send after it).
            if st.fade_in > 0 {
                for v in x.iter_mut() {
                    let all = channel_fade(hz).max(st.fade_in);
                    let done = all - st.fade_in;
                    *v *= (done + 1) as f32 / all as f32;
                    st.fade_in = st.fade_in.saturating_sub(1);
                    if st.fade_in == 0 {
                        break;
                    }
                }
            }
            self.chans.tap_in[i].copy_from_slice(x);
            // Ramped over 2 ms at least.
            let trim = db(c.trim) * if c.polarity { -1.0 } else { 1.0 };
            let from = st.trim_now.unwrap_or(trim);
            if from == trim {
                for v in x.iter_mut() {
                    *v *= trim;
                }
            } else {
                let ramp = if st.taken { quick } else { ramp };
                let steps = (x.len() as f32 * ramp).max(ramp_samples(hz) as f32);
                let step = (trim - from) / steps;
                let mut g = from;
                for v in x.iter_mut() {
                    g += step;
                    if (step > 0.0 && g > trim) || (step < 0.0 && g < trim) {
                        g = trim;
                    }
                    *v *= g;
                }
                st.trim_now = Some(g);
            }
            if from == trim {
                st.trim_now = Some(trim);
            }
            // The suppression switched once the channel has faded out.
            if st.nr_on != c.denoise && st.nr_gain <= 0.0 {
                st.nr_on = c.denoise;
                st.nr_wait = if st.nr_on { denoise_wait(hz) } else { 0 };
            }
            let line_up = if any_denoise && !st.nr_on {
                // The suppression's delay at the desk's rate (§N.40: converted to and from
                // the network's 48 kHz at another).
                idn_dsp::denoise::latency(hz)
            } else {
                0
            };
            st.delay.run(
                x,
                (c.delay.clamp(0.0, 250.0) * rate / 1000.0) as usize + line_up,
            );
            // (Kept once made: dropped here, its memory was freed on the clock
            // thread.)
            if st.nr_on {
                // The dry sound alongside, delayed as the suppression delays it (kept
                // running, so a change of the amount blends at once; §M.28).
                let dry = &mut self.chans.nr_scratch[..x.len()];
                dry.copy_from_slice(x);
                st.nr_dry.run(dry, idn_dsp::denoise::latency(hz));
                st.denoise.get_or_insert_with(|| denoiser(i, hz)).run(x);
                let amount = (c.denoise_amount / 100.0).clamp(0.0, 1.0);
                if amount < 1.0 {
                    for (v, &d) in x.iter_mut().zip(dry.iter()) {
                        *v = d + (*v - d) * amount;
                    }
                }
            }
            // The switch's fade: 5 ms out, then (after the wait) 5 ms in.
            if st.nr_on != c.denoise || st.nr_gain < 1.0 || st.nr_wait > 0 {
                let step = 1.0 / (0.005 * rate);
                for v in x.iter_mut() {
                    if st.nr_on != c.denoise {
                        st.nr_gain = (st.nr_gain - step).max(0.0);
                    } else if st.nr_wait > 0 {
                        st.nr_wait -= 1;
                    } else {
                        st.nr_gain = (st.nr_gain + step).min(1.0);
                    }
                    *v *= st.nr_gain;
                }
            }
            self.metering.meters.channel_in[i].take(x, secs);
        }
    }

    /// The automix's, duckers' and audio-follows-video's gains this block (§M.12), from
    /// each channel's sound before its fader (`pre`), into `st.gain_db`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn automate(
        s: &Settings,
        pre: &[Vec<f32>],
        st: &mut AutoState,
        on_air: &Option<std::collections::BTreeSet<String>>,
        meter: &mut [f32],
        active: &[bool],
        secs: f32,
    ) {
        let n = s.channels.len();
        // Each channel's power this block (a pair's two sides together, on its first).
        let block_pow = |i: usize| -> f32 {
            let l = s.lead_of(i);
            let mut p: f32 = pre[i].iter().map(|v| v * v).sum::<f32>() / pre[i].len().max(1) as f32;
            if s.channels[l].link && l == i && i + 1 < n {
                p = (p + pre[i + 1].iter().map(|v| v * v).sum::<f32>()
                    / pre[i + 1].len().max(1) as f32)
                    / 2.0;
            }
            p
        };
        let (a_share, a_key) = ((-secs / 0.030).exp(), (-secs / 0.010).exp());
        // (Kept in the state between blocks: no allocation per block.)
        let mut gain = std::mem::take(&mut st.gain_scratch);
        gain.clear();
        gain.resize(n, 0.0);
        for i in (0..n).filter(|&i| s.lead_of(i) == i) {
            let p = if active[i] { block_pow(i) } else { 0.0 };
            st.share_pow[i] = a_share * st.share_pow[i] + (1.0 - a_share) * p;
            st.key_pow[i] = a_key * st.key_pow[i] + (1.0 - a_key) * p;
        }
        // The automix: each member's share of the members' (weighted) power, as a gain;
        // all quiet, an equal share each (the number of open mics' attenuation).
        if s.automix {
            // (Walked twice, not collected: no allocation on the clock each block.)
            let members = || {
                (0..n).filter(|&i| s.lead_of(i) == i).filter(|&i| {
                    let c = &s.channels[i];
                    c.automix && active[i] && !c.mute && c.fader > -144.0
                })
            };
            const FLOOR: f32 = 1e-9;
            let w = |i: usize| 10f32.powf(s.channels[i].automix_weight / 10.0);
            let total: f32 = members().map(|i| w(i) * st.share_pow[i] + FLOOR).sum();
            for i in members() {
                let share = (w(i) * st.share_pow[i] + FLOOR) / total;
                gain[i] += 10.0 * share.log10();
            }
        }
        // The duckers: the loudest key over the threshold holds the targets down.
        for (k, d) in s.duckers.iter().enumerate().take(DUCKERS) {
            if !d.on {
                st.duck_db[k] = 0.0;
                st.duck_hold[k] = 0.0;
                continue;
            }
            let key = (0..n)
                .filter(|&i| d.keys.get(i).copied().unwrap_or(false))
                .map(|i| st.key_pow[s.lead_of(i)])
                .fold(0.0f32, f32::max);
            let over = 10.0 * key.max(1e-12).log10() > d.threshold;
            if over {
                st.duck_hold[k] = d.hold / 1000.0;
            } else {
                st.duck_hold[k] = (st.duck_hold[k] - secs).max(0.0);
            }
            let target = if over || st.duck_hold[k] > 0.0 {
                d.depth
            } else {
                0.0
            };
            let tau = if target < st.duck_db[k] {
                d.attack
            } else {
                d.release
            } / 1000.0;
            st.duck_db[k] += (target - st.duck_db[k]) * (1.0 - (-secs / tau).exp());
            for i in (0..n).filter(|&i| d.targets.get(i).copied().unwrap_or(false)) {
                let l = s.lead_of(i);
                // A channel two duckers hold: the deeper one.
                gain[l] = gain[l].min(st.duck_db[k] + gain[l].max(0.0));
            }
        }
        // Audio follows video: up while its input is on air, down (or off) when not.
        for i in (0..n).filter(|&i| s.lead_of(i) == i) {
            let c = &s.channels[i];
            let want = match (on_air, s.afv.on && !c.follows.is_empty()) {
                (Some(on), true) if !on.contains(&c.follows) => {
                    if s.afv.off <= -144.0 {
                        0.0
                    } else {
                        db(s.afv.off)
                    }
                }
                _ => 1.0,
            };
            let step = if s.afv.fade <= 0.0 {
                1.0
            } else {
                secs * 1000.0 / s.afv.fade
            };
            let g = &mut st.afv[i];
            *g = if want > *g {
                (*g + step).min(want)
            } else {
                (*g - step).max(want)
            };
            gain[i] += 20.0 * g.max(1e-8).log10();
        }
        for (i, (g, m)) in st.gain_db.iter_mut().zip(meter.iter_mut()).enumerate() {
            // A pair's second side as its first.
            *g = gain[s.lead_of(i)].max(-144.0);
            *m = *g;
        }
        st.gain_scratch = gain;
    }
}

/// The chains' signals this block, for the plugins (sent at the end): into the buffers
/// of blocks before, no allocation per block. Only chains built in the host, and only
/// when this block is sent.
struct Outgoing {
    buf: Vec<ChainAudio>,
    n: usize,
    send: bool,
    /// Samples a block (the desk's).
    block: usize,
}

impl Outgoing {
    fn add(&mut self, chains: &BTreeMap<u32, u32>, id: u32, chans: &[Vec<f32>]) {
        if !self.send || !chains.contains_key(&id) {
            return;
        }
        if self.n == self.buf.len() {
            self.buf.push(ChainAudio {
                chain: 0,
                channels: 0,
                frames: 0,
                data: Vec::with_capacity(2 * self.block),
            });
        }
        let c = &mut self.buf[self.n];
        (c.chain, c.channels, c.frames) = (id, chans.len() as u16, self.block as u32);
        c.data.clear();
        for ch in chans {
            c.data.extend_from_slice(ch);
        }
        self.n += 1;
    }
}
