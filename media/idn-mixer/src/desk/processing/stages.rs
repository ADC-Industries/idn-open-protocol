//! A desk's block stage by stage: the channels' inputs and inserts, what feeds the
//! buses, talkback, the bus stages and their faders, the meters and the outputs.

use super::*;

// A channel's state is in parallel lists (settings, strips, signals, meters).
#[allow(clippy::needless_range_loop)]
impl Desk {
    /// The buses' and the headphones' solo sums emptied for the block.
    #[inline]
    pub(super) fn clear_sums(&mut self) {
        for b in &mut self.bus.buses {
            b.fill(0.0);
        }
        for b in &mut self.bus.solo {
            b.fill(0.0);
        }
        // Soloed and heard this block (set in `channel_mix`): a soloed channel at rest or
        // parked put silence on the headphones for good.
        self.bus.solo_heard = false;
    }

    /// Which channels are active and which run this block (the output patch and the banks
    /// at rest seen to first), and every channel's input up to its insert point.
    #[inline]
    pub(super) fn channels_in(
        &mut self,
        s: &Settings,
        input: &[Vec<f32>],
    ) -> (Vec<bool>, Vec<bool>) {
        let n = s.channels.len();
        // (Kept between blocks: nothing allocated per block on the clock thread.)
        let mut active = std::mem::take(&mut self.chans.active_buf);
        active.clear();
        active.extend((0..n).map(|i| self.active(i)));
        // The output patch, read with each new settings (`set_normalised`); here only if
        // the outputs changed since (before the banks: what it taps keeps them running).
        let key = self.patching.settings_gen;
        if self.patching.patch.0 != key || self.patching.patch.1.len() != self.outputs {
            self.patching.patch = (key, patch_of(s, self.outputs));
        }
        // Banks of four at rest (§M.24): their channels skip their processing this block.
        self.rest_banks(input, &active);
        let mut run = std::mem::take(&mut self.rest.run_buf);
        run.clear();
        run.extend((0..n).map(|i| active[i] && !self.rest.resting[i]));
        // Noise suppression takes time (the speech network 20 ms): while any channel runs
        // it, the others wait as long, so every channel stays in line.
        let nr_late = self.channels_late(s, |i| active[i]);
        self.channel_inputs(input, &active, &run, nr_late);
        (active, run)
    }

    /// The channels' processing around their inserts: this block's signal to the chains,
    /// the last block's results back into `pre`. Whether any channel has a chain.
    #[inline]
    pub(super) fn channel_inserts<'r>(
        &mut self,
        s: &Settings,
        run: &[bool],
        out_chains: &mut Outgoing,
        result: &impl Fn(u32) -> Option<&'r ChainAudio>,
        late: &impl Fn(u32) -> bool,
    ) -> bool {
        let n = s.channels.len();
        // Inserts before the processing (§M.28): those channels' processing runs on what
        // their inserts give back, after them; the rest now. (Last block's choice kept:
        // what the chains give back now went in as it chose.)
        let was = std::mem::take(&mut self.inserts.pre_ins_buf);
        let mut pre_ins = std::mem::take(&mut self.inserts.pre_ins_spare);
        pre_ins.clear();
        pre_ins.extend((0..n).map(|i| {
            let l = s.lead_of(i);
            run[i]
                && s.channels[l].insert_point == InsertPoint::Pre
                && self.inserts.chains.contains_key(&channel_chain(l))
        }));
        let any_pre = pre_ins.iter().any(|&p| p);
        if any_pre {
            let mut now = std::mem::take(&mut self.inserts.post_ins_buf);
            now.clear();
            now.extend(run.iter().zip(&pre_ins).map(|(&r, &p)| r && !p));
            self.channel_dynamics(run, &now, true);
            self.inserts.post_ins_buf = now;
        } else {
            self.channel_dynamics(run, run, true);
        }
        // The channels' inserts: this block's signal out, the last's results in.
        for i in 0..n {
            let c = &s.channels[i];
            if s.lead_of(i) != i {
                continue;
            }
            let count = if c.link && i + 1 < n { 2 } else { 1 };
            out_chains.add(
                &mut self.inserts,
                channel_chain(i),
                &self.lineup.at[i..i + count],
            );
        }
        let chain_tier = self.inserts.chains.range(0..MAIN_CHAIN).next().is_some();
        let longest = self
            .inserts
            .chains
            .range(0..MAIN_CHAIN)
            .map(|(_, &l)| l)
            .max()
            .unwrap_or(0);
        let fade = Wet::fade_len(self.hz);
        for i in 0..n {
            let l = s.lead_of(i);
            if !chain_tier {
                self.chans.pre[i].copy_from_slice(&self.lineup.at[i]);
                continue;
            }
            let id = channel_chain(l);
            let latency = self.inserts.chains.get(&id).copied();
            self.chans.pre[i].copy_from_slice(&self.lineup.prev[i]);
            self.lineup.dry[i].run(&mut self.chans.pre[i], latency.unwrap_or(0) as usize);
            let r = result(id).filter(|r| (r.channels as usize) > i - l);
            let missed = r.is_none() && late(id);
            if missed && i == l {
                self.metering.meters.channel_late[i] += 1;
            }
            self.lineup.wet[i].run(
                &mut self.chans.pre[i],
                r.map(|r| r.channel(i - l)),
                missed,
                fade,
            );
            self.lineup.delay[i].run(
                &mut self.chans.pre[i],
                (longest - latency.unwrap_or(0)) as usize,
            );
        }
        // The inserts-first channels' processing, on what came back (their input, sent to
        // the chain, stays in `at` for the next block's dry path). By the insert point the
        // last block went in with: the block after a switch to before was processed already
        // (it ran twice), and the one after a switch back wasn't (it went out without any).
        let mut after = std::mem::take(&mut self.inserts.post_ins_buf);
        after.clear();
        after.extend((0..n).map(|i| {
            let went_pre = if was.len() == n { was[i] } else { pre_ins[i] };
            chain_tier && run[i] && went_pre
        }));
        if after.iter().any(|&a| a) {
            for i in (0..n).filter(|&i| after[i]) {
                std::mem::swap(&mut self.lineup.at[i], &mut self.chans.pre[i]);
            }
            self.channel_dynamics(run, &after, false);
            for i in (0..n).filter(|&i| after[i]) {
                std::mem::swap(&mut self.lineup.at[i], &mut self.chans.pre[i]);
            }
        }
        self.inserts.post_ins_buf = after;
        self.inserts.pre_ins_buf = pre_ins;
        self.inserts.pre_ins_spare = was;
        std::mem::swap(&mut self.lineup.at, &mut self.lineup.prev);
        chain_tier
    }

    /// What the channels feed this block: each group, aux bus and FX bus, and the stream
    /// bus.
    #[inline]
    pub(super) fn channel_feeds(
        &self,
        s: &Settings,
        run: &[bool],
    ) -> ([bool; GROUPS], [bool; AUX], [bool; FX], bool) {
        let n = s.channels.len();
        // A group, aux bus or matrix mix nothing feeds is skipped (its sum is silence): what
        // feeds them, before the channels are mixed. A send ramping out still feeds its bus
        // (it went out without its processing).
        // (One pass over the channels for every bus: each bus looking over every channel
        // and its gains was 32 × 32 scans a block, a fixed cost 1500 times a second at 32
        // samples.)
        let (mut group_fed, mut aux_fed, mut fx_fed) = ([false; GROUPS], [false; AUX], [false; FX]);
        let mut stream_fed = false;
        for i in 0..n {
            let gains = &self.chans.strips[i].gains;
            if !(run[i] || !self.rest.resting[i] && gains.iter().any(|g| *g != 0.0)) {
                continue;
            }
            let c = &s.channels[s.lead_of(i)];
            let ramping = |j: usize| (j..j + 2).any(|x| gains.get(x).is_some_and(|g| *g != 0.0));
            for (k, (f, on)) in group_fed.iter_mut().zip(&c.groups).enumerate() {
                *f |= *on || ramping(MONITOR + 2 * k);
            }
            for (k, (f, sd)) in aux_fed.iter_mut().zip(&c.sends).enumerate() {
                *f |= sd.on || ramping(2 + 2 * k);
            }
            for (k, (f, sd)) in fx_fed.iter_mut().zip(&c.fx_sends).enumerate() {
                *f |= sd.on || ramping(MONITOR + 2 * GROUPS + 2 * k);
            }
            stream_fed |= c.stream.on || ramping(MONITOR + 2 * GROUPS + 2 * FX);
        }
        (group_fed, aux_fed, fx_fed, stream_fed)
    }

    /// The talkback channel into its aux buses and the main bus, and its gain carried on
    /// to the next block.
    #[inline]
    pub(super) fn talkback_to_buses(&mut self, s: &Settings, ramp: f32, quick: f32) {
        let n = s.channels.len();
        // Talkback: the talkback channel (after its processing, before its fader and
        // mute) to the chosen aux buses and the main bus, faded in and out over a block.
        let tb = &s.talkback;
        // (A channel for the musicians' ears only reaches no bus by talkback either.)
        let src = tb
            .channel
            .checked_sub(1)
            .filter(|&c| c < n && !s.channels[s.lead_of(c)].iem_only);
        let target = if tb.on && src.is_some() {
            db(tb.level)
        } else {
            0.0
        };
        let talk_ramp = if self.ramps.talk_taken { quick } else { ramp };
        if let Some(src) = src.filter(|_| target > 0.0 || self.ramps.talk > 0.0) {
            // (Over the desk's ramp, as the faders.)
            let step = (target - self.ramps.talk) / (self.block as f32 * talk_ramp);
            let dests = (0..AUX)
                .filter(|&k| tb.aux.get(k).copied().unwrap_or(false))
                .map(|k| 2 + 2 * k)
                .chain(tb.main.then_some(0));
            for d in dests {
                let mut g = self.ramps.talk;
                for k in 0..self.block {
                    g += step;
                    let v = self.chans.pre[src][k] * g;
                    self.bus.buses[d][k] += v;
                    self.bus.buses[d + 1][k] += v;
                }
            }
        }
        self.ramps.talk = if talk_ramp > 1.0 {
            self.ramps.talk + (target - self.ramps.talk) / talk_ramp
        } else {
            target
        };
    }

    /// The groups' and FX buses' EQ and dynamics (and the FX buses' built-in effects),
    /// their signals to their chains.
    #[inline]
    pub(super) fn group_fx_dynamics(
        &mut self,
        s: &Settings,
        group_fed: &[bool; GROUPS],
        aux_fed: &mut [bool; AUX],
        fx_fed: &[bool; FX],
        rate: f32,
        out_chains: &mut Outgoing,
    ) {
        let tb = &s.talkback;
        // The groups: EQ, dynamics, their inserts, fader; then into the main bus. While
        // the groups have plugins, the channels' own main and aux sums wait for them.
        // A group, aux bus or matrix mix nothing feeds is skipped (its sum is silence).
        for (k, f) in aux_fed.iter_mut().enumerate() {
            *f |= self.ramps.talk > 0.0 && tb.aux.get(k).copied().unwrap_or(false);
        }
        for (k, g) in s.groups.iter().enumerate() {
            if group_fed[k] {
                bus_dynamics(
                    g,
                    &mut self.bus.groups[k],
                    group_out(k),
                    &mut self.bus.buses,
                );
            }
            out_chains.add(
                &mut self.inserts,
                GROUP_CHAIN + k as u32,
                &self.bus.buses[group_out(k)..group_out(k) + 2],
            );
        }
        // The FX buses alike: their plugins (reverb, delay) in the same stage.
        for (k, f) in s.fx.iter().enumerate() {
            // Its built-in effect (§M.14), fed or still ringing out.
            let ringing = self.bus.fx[k].fx.running(&f.effect, fx_fed[k], rate);
            if ringing {
                let o = fx_out(k);
                let (a, b) = self.bus.buses.split_at_mut(o + 1);
                self.bus.fx[k].fx.run(&f.effect, rate, &mut a[o], &mut b[0]);
            }
            if fx_fed[k] || ringing {
                bus_dynamics(f, &mut self.bus.fx[k], fx_out(k), &mut self.bus.buses);
            }
            out_chains.add(
                &mut self.inserts,
                FX_CHAIN + k as u32,
                &self.bus.buses[fx_out(k)..fx_out(k) + 2],
            );
        }
    }

    /// The groups' and FX returns' stage of inserts (the channels' sums waiting for it),
    /// then their faders and into the main bus.
    #[inline]
    pub(super) fn group_fx_returns<'r>(
        &mut self,
        s: &Settings,
        result: &impl Fn(u32) -> Option<&'r ChainAudio>,
        late: &impl Fn(u32) -> bool,
        ramp: f32,
        quick: f32,
    ) {
        let groups = stage_strips().0;
        let lag = run_stage(
            &mut self.lineup.group_stage,
            &groups,
            &self.inserts.chains,
            result,
            late,
            &mut self.bus.buses,
            &mut self.metering.meters.bus_late,
        );
        self.lineup
            .lag_sums
            .run(&mut self.bus.buses[..MONITOR], lag);
        self.lineup
            .lag_stream_sums
            .run(&mut self.bus.buses[STREAM..STREAM + 2], lag);
        // (The soloed channels too: heard together with a bus listened to, they may be the
        // same sound.)
        self.lineup.lag_solo_sums.run(&mut self.bus.solo, lag);
        // Groups and FX returns: their faders, then into the main bus.
        let returns = s
            .groups
            .iter()
            .zip(self.bus.groups.iter_mut())
            .enumerate()
            .map(|(k, (g, st))| (g, st, group_out(k)))
            .chain(
                s.fx.iter()
                    .zip(self.bus.fx.iter_mut())
                    .enumerate()
                    .map(|(k, (f, st))| (f, st, fx_out(k))),
            );
        for (g, st, o) in returns {
            bus_suppress(g, st, o, &mut self.bus.buses, &mut self.chans.nr_room);
            bus_fader(g, st, o, &mut self.bus.buses, ramp, quick);
            if g.to_main {
                let (main, rest) = self.bus.buses.split_at_mut(2);
                for side in 0..2 {
                    for (m, &v) in main[side].iter_mut().zip(&rest[o - 2 + side]) {
                        *m += v;
                    }
                }
            }
        }
    }

    /// The FX returns' sends into the aux buses, after their faders, ramped; the aux
    /// buses they reach marked fed.
    #[inline]
    pub(super) fn fx_aux_sends(
        &mut self,
        s: &Settings,
        aux_fed: &mut [bool; AUX],
        ramp: f32,
        quick: f32,
    ) {
        // The FX returns' sends into the aux buses (an effect in a monitor mix), after
        // their faders, each level and on/off ramped as a matrix mix's sources are. A
        // mono aux takes both sides' mean.
        for (k, f) in s.fx.iter().enumerate() {
            let ramp = if self.bus.fx[k].taken { quick } else { ramp };
            let gains = &mut self.bus.fx[k].src_gain;
            let (before, from) = self.bus.buses.split_at_mut(fx_out(k));
            let n = from[0].len().max(1) as f32;
            for (j, sd) in f.aux_sends.iter().enumerate().take(AUX) {
                let target = if sd.on { db(sd.level) } else { 0.0 };
                let g0 = gains[j];
                if g0 == 0.0 && target == 0.0 {
                    continue;
                }
                aux_fed[j] = true;
                let step = (target - g0) / (n * ramp);
                let mono = !s.aux[j].stereo;
                for side in 0..2 {
                    let mut g = g0;
                    let to = &mut before[2 + 2 * j + side];
                    for (i, d) in to.iter_mut().enumerate() {
                        g += step;
                        let v = if mono {
                            (from[0][i] + from[1][i]) * 0.5
                        } else {
                            from[side][i]
                        };
                        *d += v * g;
                    }
                }
                gains[j] = if ramp > 1.0 { g0 + step * n } else { target };
            }
        }
    }

    /// The main, aux and stream buses' EQ and dynamics, their signals to their chains,
    /// and their stage of inserts (the groups and FX returns waiting for it).
    #[inline]
    pub(super) fn main_aux_dynamics<'r>(
        &mut self,
        s: &Settings,
        aux_fed: &[bool; AUX],
        stream_fed: bool,
        out_chains: &mut Outgoing,
        result: &impl Fn(u32) -> Option<&'r ChainAudio>,
        late: &impl Fn(u32) -> bool,
    ) {
        // The main and aux buses: EQ, dynamics, inserts, fader. The groups wait for them.
        bus_dynamics(&s.main, &mut self.bus.main, 0, &mut self.bus.buses);
        for (k, b) in s.aux.iter().enumerate() {
            if aux_fed[k] {
                bus_dynamics(b, &mut self.bus.aux[k], 2 + 2 * k, &mut self.bus.buses);
            }
        }
        if stream_fed {
            bus_dynamics(&s.stream, &mut self.bus.stream, STREAM, &mut self.bus.buses);
        }
        for k in 0..=AUX {
            out_chains.add(
                &mut self.inserts,
                MAIN_CHAIN + k as u32,
                &self.bus.buses[2 * k..2 * k + 2],
            );
        }
        out_chains.add(
            &mut self.inserts,
            STREAM_CHAIN,
            &self.bus.buses[STREAM..STREAM + 2],
        );
        // (The stream bus in the main and aux stage: its chain, and its lag alike.)
        let mains = stage_strips().1;
        let lag = run_stage(
            &mut self.lineup.bus_stage,
            &mains,
            &self.inserts.chains,
            result,
            late,
            &mut self.bus.buses,
            &mut self.metering.meters.bus_late,
        );
        self.lineup
            .lag_groups
            .run(&mut self.bus.buses[group_out(0)..group_out(GROUPS)], lag);
        self.lineup
            .lag_fx
            .run(&mut self.bus.buses[fx_out(0)..fx_out(FX)], lag);
        self.lineup.lag_solo.run(&mut self.bus.solo, lag);
    }

    /// The main bus's noise suppression, fader, dim and mono; the aux and stream buses'
    /// noise suppression and faders.
    #[inline]
    pub(super) fn main_aux_faders(&mut self, s: &Settings, ramp: f32, quick: f32) {
        let room = &mut self.chans.nr_room;
        bus_suppress(&s.main, &mut self.bus.main, 0, &mut self.bus.buses, room);
        bus_fader(
            &s.main,
            &mut self.bus.main,
            0,
            &mut self.bus.buses,
            ramp,
            quick,
        );
        // Dim and mono, after the main fader, ramped as the fader is.
        // (The dim's amount; talkback's own dim of the main while it is on, §M.28.)
        let (dim, mono) = (
            if s.main.dim { db(s.main.dim_db) } else { 1.0 }
                * if s.talkback.on && s.talkback.dim_main < 0.0 {
                    db(s.talkback.dim_main)
                } else {
                    1.0
                },
            if s.main.mono { 1.0 } else { 0.0 },
        );
        if dim != 1.0 || mono != 0.0 || self.bus.main.dim != 1.0 || self.bus.main.mono != 0.0 {
            let ramp = if self.bus.main.taken { quick } else { ramp };
            let (l, r) = self.bus.buses.split_at_mut(1);
            let n = l[0].len().max(1) as f32;
            // (As `bus_fader`: over the blocks the desk's ramp has left.)
            let steps = n * ramp;
            let (dg, dm) = (
                (dim - self.bus.main.dim) / steps,
                (mono - self.bus.main.mono) / steps,
            );
            let (mut g, mut m) = (self.bus.main.dim, self.bus.main.mono);
            for (a, b) in l[0].iter_mut().zip(r[0].iter_mut()) {
                g += dg;
                m += dm;
                let c = (*a + *b) * 0.5;
                *a = (*a + (c - *a) * m) * g;
                *b = (*b + (c - *b) * m) * g;
            }
            let reached = ramp <= 1.0;
            self.bus.main.dim = if reached { dim } else { g };
            self.bus.main.mono = if reached { mono } else { m };
        }
        for (k, b) in s.aux.iter().enumerate() {
            let l = 2 + 2 * k;
            bus_suppress(b, &mut self.bus.aux[k], l, &mut self.bus.buses, room);
            bus_fader(b, &mut self.bus.aux[k], l, &mut self.bus.buses, ramp, quick);
        }
        let stream = &mut self.bus.stream;
        bus_suppress(&s.stream, stream, STREAM, &mut self.bus.buses, room);
        bus_fader(
            &s.stream,
            &mut self.bus.stream,
            STREAM,
            &mut self.bus.buses,
            ramp,
            quick,
        );
    }

    /// The matrix mixes: their sources summed at their ramped levels, their EQ and
    /// dynamics, their signals to their chains.
    #[inline]
    pub(super) fn matrix_mixes(
        &mut self,
        s: &Settings,
        out_chains: &mut Outgoing,
        ramp: f32,
        quick: f32,
    ) {
        // The matrix mixes: their sources at their levels, then EQ and dynamics.
        for (k, m) in s.matrix.iter().enumerate() {
            let o = matrix_out(k);
            // Its sources lie before it (main, auxes, groups) and after it (the FX returns
            // follow the matrix mixes): only the part before was read, and an FX return
            // indexed past it, stopping the desk's sound.
            let (before, rest) = self.bus.buses.split_at_mut(o);
            let (dst, after) = rest.split_at_mut(2);
            // Each source's level and on/off ramped as faders are.
            let ramp = if self.bus.matrix[k].taken {
                quick
            } else {
                ramp
            };
            let gains = &mut self.bus.matrix[k].src_gain;
            // (A source ramping out still feeds it.)
            let fed = m.sources.iter().any(|f| f.on) || gains.iter().any(|g| *g != 0.0);
            for (j, from) in m.sources.iter().enumerate().take(MATRIX_SOURCES) {
                let target = if from.on { db(from.level) } else { 0.0 };
                let g0 = gains[j];
                if g0 == 0.0 && target == 0.0 {
                    continue;
                }
                let n = dst[0].len().max(1) as f32;
                let step = (target - g0) / (n * ramp);
                for side in 0..2 {
                    let at = source_out(j) + side;
                    let src = if at < o {
                        &before[at]
                    } else {
                        &after[at - o - 2]
                    };
                    let mut g = g0;
                    for (d, &v) in dst[side].iter_mut().zip(src) {
                        g += step;
                        *d += v * g;
                    }
                }
                gains[j] = if ramp > 1.0 { g0 + step * n } else { target };
            }
            if fed {
                bus_dynamics(m, &mut self.bus.matrix[k], o, &mut self.bus.buses);
            }
            out_chains.add(
                &mut self.inserts,
                MATRIX_CHAIN + k as u32,
                &self.bus.buses[o..o + 2],
            );
        }
    }

    /// The headphones' mix (the solo and the buses listened to, else the main mix), its
    /// EQ and dynamics, its signal to its chain.
    #[inline]
    pub(super) fn headphones_mix(&mut self, s: &Settings, out_chains: &mut Outgoing) {
        // The headphones: the soloed channels and the buses listened to, else the main
        // mix; then their EQ and dynamics.
        let mut listened_at = [0usize; BUS_STRIPS];
        let mut n_listened = 0;
        for k in (0..BUS_STRIPS - 1).filter(|&k| s.bus(k).is_some_and(|b| b.listen)) {
            listened_at[n_listened] = k;
            n_listened += 1;
        }
        let listened = &listened_at[..n_listened];
        {
            let (src, rest) = self.bus.buses.split_at_mut(MONITOR);
            let (mon, after) = rest.split_at_mut(2);
            if self.bus.solo_heard || !listened.is_empty() {
                for (m, solo) in mon.iter_mut().zip(&self.bus.solo) {
                    m.copy_from_slice(solo);
                }
                for &k in listened {
                    let first = bus_strip(k).1;
                    for side in 0..2 {
                        let from = if first < MONITOR {
                            &src[first + side]
                        } else {
                            &after[first - MONITOR - 2 + side]
                        };
                        for (m, &v) in mon[side].iter_mut().zip(from) {
                            *m += v;
                        }
                    }
                }
            } else {
                mon[0].copy_from_slice(&src[0]);
                mon[1].copy_from_slice(&src[1]);
            }
        }
        bus_dynamics(
            &s.monitor,
            &mut self.bus.monitor,
            MONITOR,
            &mut self.bus.buses,
        );
        out_chains.add(
            &mut self.inserts,
            MONITOR_CHAIN,
            &self.bus.buses[MONITOR..MONITOR + 2],
        );
    }

    /// The last stage of inserts (matrix mixes and headphones; the other buses wait for
    /// it), then the matrix mixes' and the headphones' faders.
    #[inline]
    pub(super) fn last_stage<'r>(
        &mut self,
        s: &Settings,
        result: &impl Fn(u32) -> Option<&'r ChainAudio>,
        late: &impl Fn(u32) -> bool,
        ramp: f32,
        quick: f32,
    ) {
        // The last stage's inserts; the other buses wait for them.
        let last = stage_strips().2;
        let lag = run_stage(
            &mut self.lineup.out_stage,
            &last,
            &self.inserts.chains,
            result,
            late,
            &mut self.bus.buses,
            &mut self.metering.meters.bus_late,
        );
        self.lineup
            .lag_rest
            .run(&mut self.bus.buses[..MONITOR], lag);
        self.lineup
            .lag_rest_groups
            .run(&mut self.bus.buses[group_out(0)..group_out(GROUPS)], lag);
        self.lineup
            .lag_rest_fx
            .run(&mut self.bus.buses[fx_out(0)..fx_out(FX)], lag);
        self.lineup
            .lag_rest_stream
            .run(&mut self.bus.buses[STREAM..STREAM + 2], lag);
        let room = &mut self.chans.nr_room;
        for (k, m) in s.matrix.iter().enumerate() {
            let (st, l) = (&mut self.bus.matrix[k], matrix_out(k));
            bus_suppress(m, st, l, &mut self.bus.buses, room);
            bus_fader(
                m,
                &mut self.bus.matrix[k],
                matrix_out(k),
                &mut self.bus.buses,
                ramp,
                quick,
            );
        }
        let monitor = &mut self.bus.monitor;
        bus_suppress(&s.monitor, monitor, MONITOR, &mut self.bus.buses, room);
        bus_fader(
            &s.monitor,
            &mut self.bus.monitor,
            MONITOR,
            &mut self.bus.buses,
            ramp,
            quick,
        );
    }

    /// The buses' meters: levels, gain reduction and loudness.
    #[inline]
    pub(super) fn bus_meters(&mut self, s: &Settings, secs: f32) {
        for (j, b) in self.bus.buses.iter().enumerate() {
            self.metering.meters.outputs[j].take(b, secs);
        }
        let strips = std::iter::once(&self.bus.main)
            .chain(&self.bus.aux)
            .chain(&self.bus.groups)
            .chain(&self.bus.matrix)
            .chain(&self.bus.fx)
            .chain(std::iter::once(&self.bus.stream))
            .chain(std::iter::once(&self.bus.monitor));
        for (g, st) in self.metering.meters.bus_gr.iter_mut().zip(strips) {
            *g = (st.comp.reduction, st.lim.reduction);
        }
        self.metering
            .loudness
            .take(&self.bus.buses[0], &self.bus.buses[1]);
        (self.metering.meters.lufs_m, self.metering.meters.lufs_s) = (
            self.metering.loudness.momentary(),
            self.metering.loudness.short_term(),
        );
        self.metering
            .stream_loudness
            .take(&self.bus.buses[STREAM], &self.bus.buses[STREAM + 1]);
        (
            self.metering.meters.stream_lufs.0,
            self.metering.meters.stream_lufs.1,
        ) = (
            self.metering.stream_loudness.momentary(),
            self.metering.stream_loudness.short_term(),
        );
        // Integrated: a few times a second is plenty.
        let integrate = self.inserts.seq.is_multiple_of(50);
        if integrate {
            self.metering.meters.lufs_i = self.metering.loudness.integrated();
            self.metering.meters.stream_lufs.2 = self.metering.stream_loudness.integrated();
        }
        // The other buses whose loudness is metered (`loudness` on), after their faders
        // as the main's; one turned off starts afresh when turned on again.
        for k in 1..BUS_STRIPS {
            if k == STREAM_STRIP {
                continue;
            }
            let (meter, was) = (
                &mut self.metering.bus_loudness[k],
                &mut self.metering.meters.bus_lufs[k],
            );
            if !s.bus(k).is_some_and(|b| b.loudness) {
                if was.take().is_some() {
                    meter.reset();
                }
                continue;
            }
            let first = bus_strip(k).1;
            meter.take(&self.bus.buses[first], &self.bus.buses[first + 1]);
            let i = match *was {
                Some(w) if !integrate => w.2,
                _ => meter.integrated(),
            };
            *was = Some((meter.momentary(), meter.short_term(), i));
        }
        self.metering.meters.bus_lufs[0] = Some((
            self.metering.meters.lufs_m,
            self.metering.meters.lufs_s,
            self.metering.meters.lufs_i,
        ));
        self.metering.meters.bus_lufs[STREAM_STRIP] = Some(self.metering.meters.stream_lufs);
    }

    /// Each bus watched for feedback: its sound after its fader into its ring.
    #[inline]
    pub(super) fn feedback_rings(&mut self, s: &Settings) {
        // Feedback detection (§M.31): each watched bus's sound after its fader (its two
        // sides' mean, as it goes to its speakers) into its ring, for the analysis off
        // this thread. Copied only; a bus no longer watched starts its count again.
        for k in 0..BUS_STRIPS {
            if !s
                .bus(k)
                .is_some_and(|b| b.feedback != crate::feedback::FeedbackMode::Off)
            {
                self.metering.fb_written[k] = 0;
                continue;
            }
            let first = bus_strip(k).1;
            let ring = &mut self.metering.fb_ring[k];
            let len = ring.len();
            let mut at = self.metering.fb_at[k];
            for (&a, &b) in self.bus.buses[first].iter().zip(&self.bus.buses[first + 1]) {
                ring[at] = (a + b) * 0.5;
                at += 1;
                if at == len {
                    at = 0;
                }
            }
            self.metering.fb_at[k] = at;
            self.metering.fb_written[k] += self.block as u64;
        }
    }

    /// The desk outputs, each from its tap in the output patch, then its delay.
    #[inline]
    pub(super) fn desk_outputs(
        &mut self,
        s: &Settings,
        input: &[Vec<f32>],
        out: &mut [Vec<f32>],
        rate: f32,
    ) {
        for (o, dst) in out.iter_mut().enumerate().take(self.outputs) {
            dst.resize(self.block, 0.0);
            let tap = self.patching.patch.1[o];
            let from: Option<&Vec<f32>> = match tap {
                Tap::Bus(j) => self.bus.buses.get(j),
                Tap::Pre(c) => self.chans.pre.get(c.wrapping_sub(1)),
                Tap::Input(c) => self.chans.tap_in.get(c.wrapping_sub(1)),
                Tap::PreEq(c) => self.chans.tap_pre_eq.get(c.wrapping_sub(1)),
                Tap::PostEq(c) => self.chans.tap_post_eq.get(c.wrapping_sub(1)),
                Tap::Post(c) => self.chans.direct.get(c.wrapping_sub(1)),
                Tap::In(i) => input.get(i.wrapping_sub(1)),
                Tap::None => None,
            };
            match from {
                Some(v) if v.len() >= self.block => dst.copy_from_slice(&v[..self.block]),
                _ => dst.fill(0.0),
            }
            // A raw input tap is cleaned as a strip's input is: no NaN or infinity from a
            // float source reaches a card or the network.
            if matches!(tap, Tap::In(_)) {
                clean(dst);
            }
            // Its delay (§M.15), to the sample.
            let ms = s.output_delay.get(o).copied().unwrap_or(0.0);
            if let Some(d) = self.patching.out_delay.get_mut(o) {
                d.run(dst, (ms * rate / 1000.0).round() as usize);
            }
        }
    }
}
