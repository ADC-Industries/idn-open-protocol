//! From the insert point on: a channel's mute, fader and pan, into the main, aux, group,
//! FX and stream buses (its sends at their taps, §M.28).

use super::events::Span;
use super::glide::{Run, follow};
use super::strip::STRIP_GAINS;
use super::*;

/// What a channel's settings ask of its levels.
struct Wanted {
    /// Main L, main R, each aux's L and R, each group's, each FX bus's, the stream bus's.
    want: [f32; STRIP_GAINS],
    /// Where each one's sound is taken (§M.28): 0 after the processing (before the fader),
    /// 1 the input, 2 before the EQ, 3 after it.
    from: [u8; STRIP_GAINS],
    /// After its fader and mutes, before its pan.
    fader: f32,
    /// On the headphones while soloed (`None`: it isn't).
    solo: Option<(f32, f32)>,
}

/// What `s` asks of channel `i`'s levels, `auto_db` the automix's, duckers' and
/// audio-follows-video's gain.
#[inline(always)]
fn wanted(s: &Settings, i: usize, auto_db: f32) -> Wanted {
    let n = s.channels.len();
    let l = s.lead_of(i);
    let c = &s.channels[l];
    let pair = c.link && i.is_multiple_of(2) && i + 1 < n || l != i;
    // Its DCA groups: their faders added to its own, any one's mute muting it.
    let groups = || {
        s.dca
            .iter()
            .zip(&c.dca)
            .filter(|(_, on)| **on)
            .map(|(g, _)| g)
    };
    // And the automix, duckers and audio-follows-video (§M.12): after the fader,
    // so post-fader sends follow them and pre-fader (monitor) sends don't.
    let level = if c.fader <= -144.0 || groups().any(|g| g.fader <= -144.0) {
        -144.0
    } else {
        (c.fader + groups().map(|g| g.fader).sum::<f32>() + auto_db).max(-144.0)
    };
    // Muted (by itself, a DCA or a mute group): nothing goes anywhere.
    let muted = c.mute
        || groups().any(|g| g.mute)
        || s.mute_groups
            .iter()
            .zip(&c.mute_groups)
            .any(|(g, on)| *on && g.on);
    let live = if muted { 0.0 } else { 1.0 };
    // (Worked out once: every send after the fader takes it.)
    let post = db(level);
    let fader = post * live;
    // Where it sits: a pair's sides hard left and right, by the balance.
    let place = |p: f32| {
        // Kept within the range (a pair's balance from OSC or the API at 50 made
        // a gain of −49; NaN made silence of NaN).
        let p = if p.is_finite() {
            p.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        if pair {
            let (bl, br) = ((1.0 - p).min(1.0), (1.0 + p).min(1.0));
            if l == i { (bl, 0.0) } else { (0.0, br) }
        } else {
            pan_law(p)
        }
    };
    let (pl, pr) = place(c.pan);
    // Target gains: main L, main R, each aux's L and R, each group's, each FX bus's,
    // the stream bus's.
    let mut want = [0f32; 2 + 2 * AUX + 2 * GROUPS + 2 * FX + 2];
    // Where each target's sound is taken (§M.28): 0 after the processing (before
    // the fader), 1 the input, 2 before the EQ, 3 after it.
    let mut from = [0u8; 2 + 2 * AUX + 2 * GROUPS + 2 * FX + 2];
    let tap_src = |t: Option<SendTap>| match t {
        Some(SendTap::Input) => 1u8,
        Some(SendTap::PreEq) => 2,
        Some(SendTap::PostEq) => 3,
        _ => 0,
    };
    // Before the fader: every tap but the last; none: as the send or its bus says.
    let pre_of = |sd: &SendTo, bus_pre: bool| match sd.tap {
        Some(SendTap::PostFader) => false,
        Some(_) => true,
        None => sd.pre.unwrap_or(bus_pre),
    };
    if c.main {
        (want[0], want[1]) = (fader * pl, fader * pr);
    }
    for (k, b) in s.aux.iter().enumerate() {
        let sd = &c.sends[k];
        let pre = pre_of(sd, b.pre);
        (from[2 + 2 * k], from[3 + 2 * k]) = (tap_src(sd.tap), tap_src(sd.tap));
        let g = if sd.on {
            db(sd.level) * live * if pre { 1.0 } else { post }
        } else {
            0.0
        };
        // A mono aux: both its channels carry the sum, unpanned.
        let (l, r) = match (b.stereo, sd.pan) {
            (false, _) => (1.0, 1.0),
            (true, Some(p)) => place(p),
            (true, None) => (pl, pr),
        };
        want[2 + 2 * k] = g * l;
        want[3 + 2 * k] = g * r;
    }
    for (k, on) in c.groups.iter().enumerate().take(GROUPS) {
        if *on {
            want[MONITOR + 2 * k] = fader * pl;
            want[MONITOR + 2 * k + 1] = fader * pr;
        }
    }
    // FX sends: stereo, placed as the channel (or as the send says).
    for (k, b) in s.fx.iter().enumerate() {
        let sd = &c.fx_sends[k];
        if !sd.on {
            continue;
        }
        let pre = pre_of(sd, b.pre);
        let t = tap_src(sd.tap);
        (
            from[MONITOR + 2 * GROUPS + 2 * k],
            from[MONITOR + 2 * GROUPS + 2 * k + 1],
        ) = (t, t);
        let g = db(sd.level) * live * if pre { 1.0 } else { post };
        let (l, r) = sd.pan.map_or((pl, pr), place);
        want[MONITOR + 2 * GROUPS + 2 * k] = g * l;
        want[MONITOR + 2 * GROUPS + 2 * k + 1] = g * r;
    }
    // The stream bus: stereo, placed as the channel (or as the send says).
    let sd = &c.stream;
    if sd.on {
        let pre = pre_of(sd, s.stream.pre);
        let t = tap_src(sd.tap);
        (
            from[MONITOR + 2 * GROUPS + 2 * FX],
            from[MONITOR + 2 * GROUPS + 2 * FX + 1],
        ) = (t, t);
        let g = db(sd.level) * live * if pre { 1.0 } else { post };
        let (l, r) = sd.pan.map_or((pl, pr), place);
        want[MONITOR + 2 * GROUPS + 2 * FX] = g * l;
        want[MONITOR + 2 * GROUPS + 2 * FX + 1] = g * r;
    }
    // For the musicians' ears only (§M.32): into none of the buses, faded out
    // as any send turned off.
    if c.iem_only {
        want.fill(0.0);
    }
    // Soloed: before its fader (PFL) or after it and its pan (AFL).
    let solo = c.solo.then(|| {
        if s.solo_afl {
            (fader * pl, fader * pr)
        } else if pair {
            if l == i { (1.0, 0.0) } else { (0.0, 1.0) }
        } else {
            pan_law(s.channels[i].pan)
        }
    });
    Wanted {
        want,
        from,
        fader,
        solo,
    }
}

impl Desk {
    /// From the insert point on: mute, fader, pan; into the main bus, the aux buses
    /// (sends) and the groups. Part by part of the block (`spans`): each by its settings,
    /// each level on its way by the sample.
    // (Inlined: its one caller is the block, on the clock thread; out of line the desk
    // took 2% longer a block.)
    #[inline(always)]
    #[allow(clippy::needless_range_loop)] // parallel lists, as in `process`
    pub(super) fn channel_mix(&mut self, active: &[bool], chain_tier: bool, spans: &[Span]) {
        let n = self.settings.channels.len();
        let secs = self.block as f32 / self.rate();
        let changes = spans.iter().any(Span::changes);
        for i in 0..n {
            let st = &mut self.chans.strips[i];
            // (At rest in its bank: its gains kept for when it wakes. A change moves them
            // all the same, unheard.)
            let silent = !active[i] && self.rest.resting[i]
                || !active[i] && !chain_tier && st.gains.iter().all(|g| *g == 0.0);
            if silent && !changes {
                self.chans.direct[i].fill(0.0);
                self.metering.meters.channel_out[i] = Meter::default();
                continue;
            }
            for sp in spans {
                let s = &*sp.s;
                let w = wanted(s, i, self.auto.gain_db[s.lead_of(i)]);
                let (go, at, len, part) = (sp.strip(i), sp.at, sp.len(), sp.range());
                let x = &self.chans.pre[i][part.clone()];
                // (None on its way and no change: only what differs is looked at further.)
                let stands = !st.moving && go.len == 0;
                let mut moving = false;
                for (j, (&want, now)) in w.want.iter().zip(st.gains.iter_mut()).enumerate() {
                    // Nothing to this bus, now or last block: skipped (most of a channel's
                    // targets).
                    if stands && want == 0.0 && *now == 0.0 {
                        continue;
                    }
                    let run = if stands && want == *now {
                        Run::flat(want)
                    } else {
                        let way = &mut st.ways[j];
                        let run = follow(now, way, want, go, at, len);
                        moving |= way.runs();
                        run
                    };
                    if silent || run.stands_at(0.0) {
                        continue;
                    }
                    let bus = &mut self.bus.buses[gain_target(j)][part.clone()];
                    let x: &[f32] = match w.from[j] {
                        1 => &self.chans.tap_in[i][part.clone()],
                        2 => &self.chans.tap_pre_eq[i][part.clone()],
                        3 => &self.chans.tap_post_eq[i][part.clone()],
                        _ => x,
                    };
                    run.add(bus, x);
                }
                st.moving = moving;
                // The post-fader tap (direct outs, the meter) goes as the sends do.
                let post = st.post.follow(w.fader, go, at, len);
                post.put(&mut self.chans.post[part.clone()], x);
                // Soloed: on the headphones.
                // (Only a channel on the desk: one parked or hidden while soloed is still
                // mixed here, as silence, and put that on the headphones for good.)
                if let Some((sl, sr)) = w.solo.filter(|_| active[i]) {
                    self.bus.solo_heard = true;
                    let (left, right) = self.bus.solo.split_at_mut(1);
                    Run::flat(sl).add(&mut left[0][part.clone()], x);
                    Run::flat(sr).add(&mut right[0][part], x);
                }
            }
            if silent {
                self.chans.direct[i].fill(0.0);
                self.metering.meters.channel_out[i] = Meter::default();
                continue;
            }
            self.metering.meters.channel_out[i].take(&self.chans.post, secs);
            self.chans.direct[i].copy_from_slice(&self.chans.post);
        }
    }
}
