//! A lane's timing: the re-level and the once-a-second servo (margins, the age of its sound, drift).

use super::*;

/// What the re-level looks with: the block's time, device frames per ms, the ring's frame
/// width, a crossfade's and the quiet search's margin in frames, the frames just added,
/// and whether the lane plays by site time.
pub(crate) struct Look {
    pub(crate) now: Instant,
    pub(crate) per_ms: f64,
    pub(crate) rw: usize,
    pub(crate) fade: usize,
    pub(crate) margin: usize,
    pub(crate) fresh_frames: usize,
    pub(crate) by_time: bool,
}

/// A fresh start's level set right: cut or silence added where the sound is quiet,
/// so it isn't heard; after 5 s without a quiet moment, at the front, crossfaded.
/// By time only while passing through: the drift left is set right this way, as
/// there's no ratio to trim (one of up to 5 ms that finds no quiet moment is filtered in
/// instead: [`Watch::filter_own`], [`Watch::filter_fix`]). Gives the ms cut; what passing through
/// set right is added to `through_fixed_ms`, for the stats once the ring is let go.
pub(crate) fn relevel_step(
    shared: &Shared,
    inner: &mut Inner,
    ring: &mut Ring,
    through_fixed_ms: &mut f64,
    look: Look,
) -> f64 {
    let Look {
        now,
        per_ms,
        rw,
        fade,
        margin,
        fresh_frames,
        by_time,
    } = look;
    let Inner {
        rate,
        servo,
        servo_at,
        prev_late,
        relevel,
        quiet_looked,
        fade_left,
        watch,
        late_sum,
        late_n,
        ramp,
        ..
    } = inner;
    let (_, _, rate) = rate.as_mut().expect("set above");
    let mut dropped = 0.0;
    let looking =
        relevel.filter(|_| shared.ready.load(Ordering::Relaxed) && (!by_time || rate.is_through()));
    let looked_before = std::mem::take(quiet_looked);
    if let Some((off, since)) = looking {
        let n = (off.abs() * per_ms) as usize;
        let recent = (looked_before == Some(since)).then_some(fresh_frames);
        let mut done = if off > 0.0 {
            cut_quiet(ring, n, rw, margin, recent)
        } else {
            pad_quiet(ring, n, rw, margin, recent)
        };
        if !done {
            *quiet_looked = Some(since);
        }
        // (With what a target still coming down has added since it was asked for.)
        let over = off + watch.moved;
        if !done && watch.filter_own(rate, off, since, now) {
            // (The level's own change in steady sound: the servo brings it in, what the
            // lane holds too much gradually, as the rest of the way down. Pulled in as an
            // offset, it came on top of that: 2 ms over was 400 ppm.)
            *relevel = None;
            *quiet_looked = None;
            if ramp.glide_from_above(over) {
                // (Measured from here: this second's readings so far are from before.)
                *late_sum = 0.0;
                *late_n = 0;
                shared.fill_sum.store(0, Ordering::Relaxed);
                shared.fill_n.store(0, Ordering::Relaxed);
                *servo_at = Some(now);
            }
            servo.resync();
            return dropped;
        }
        if !done && watch.filter_fix(rate, off, since, now) {
            // (An offset against the clocks in steady sound: the servo brings it in too,
            // with no cut and nothing played twice.)
            *relevel = None;
            *quiet_looked = None;
            servo.resync();
            return dropped;
        }
        if !done && now.duration_since(since) >= QUIET_WAIT {
            if off > 0.0 {
                let cut = (n * rw).min(ring.len());
                let cut = cut_front(ring, cut, rw, fade);
                ring.cut += cut as u64;
            } else {
                // (No quiet stretch in sound that is steady: the front played twice,
                // crossfaded. Silence only when the ring holds too little to repeat.)
                if repeat_front(ring, n, rw, fade) {
                    // (Frames moved, and not as silence in front: a copy being played
                    // from finds its place by what the front holds.)
                    ring.moved += 1;
                } else {
                    fade_in_front(ring, rw, fade, fade_left);
                    pad_front(ring, n * rw);
                    ring.padded += n as u64;
                }
            }
            done = true;
        } else if done {
            // (A quiet stretch cut or padded: frames moved.)
            ring.moved += 1;
        }
        if done {
            if off > 0.0 {
                dropped += off;
            }
            if rate.is_through() {
                *through_fixed_ms += off.abs();
            }
            *relevel = None;
            // The step in the lateness isn't drift.
            *prev_late = None;
            watch.thru = None;
            // (The lateness measured so far this second is from before it: left in the
            // second's mean, a part of what was just set right read as still there. A
            // lane 1.8 ms off, padded by 1 ms, read 1.3 the next second with nothing to
            // explain it: a fix against the clocks, 1.3 ms the wrong way, and the next
            // after it.)
            *late_sum = 0.0;
            *late_n = 0;
            ramp.mean();
            shared.fill_sum.store(0, Ordering::Relaxed);
            shared.fill_n.store(0, Ordering::Relaxed);
            *servo_at = Some(now);
            servo.resync();
        }
    }
    dropped
}

/// What the pushing side measured with this block, for the servo and the lane's stats.
pub(crate) struct Measured {
    pub(crate) now: Instant,
    /// Device frames per ms.
    pub(crate) per_ms: f64,
    /// The ring's frame width (its columns).
    pub(crate) rw: usize,
    /// A crossfade's length, frames.
    pub(crate) fade: usize,
    /// The level the servo holds, the ring's level, and the block's length, ms.
    pub(crate) hold: f64,
    pub(crate) in_ring_ms: f64,
    pub(crate) in_block_ms: f64,
    /// Sound cut from the ring this block, ms.
    pub(crate) dropped: f64,
    /// Recovering from a gap (the backlog still arriving).
    pub(crate) recovering: bool,
}

/// The servo once a second, on the mean fill the callbacks saw (by time: on the
/// lateness), with passing through's watch; then the lane's stats.
pub(crate) fn servo_second(
    shared: &Shared,
    inner: &mut Inner,
    cfg: &PushCfg,
    stats: &Mutex<LaneStats>,
    m: Measured,
) {
    let Measured {
        now,
        per_ms,
        rw,
        fade,
        hold,
        in_ring_ms,
        in_block_ms,
        dropped,
        recovering,
    } = m;
    let Inner {
        rate,
        servo,
        last,
        hold_until,
        servo_at,
        margin_ms,
        timed,
        paced,
        late_sum,
        late_n,
        drift_ppm,
        applied_ppm,
        prev_late,
        starting,
        restarted,
        relevel,
        watch,
        fade_left,
        ramp,
        ..
    } = inner;
    let (_, _, rate) = rate.as_mut().expect("set above");
    // The servo once a second, on the mean fill the callbacks saw.
    let ready = shared.ready.load(Ordering::Relaxed);
    let mut fill_ms = in_ring_ms;
    if ready {
        let n = shared.fill_n.load(Ordering::Relaxed);
        if n > 0 {
            fill_ms = shared.fill_sum.load(Ordering::Relaxed) as f64 / n as f64 / per_ms;
            // (Less what the callbacks counted in on average of the source's next block:
            // `between`.)
            let block = shared.made_block.load(Ordering::Relaxed);
            fill_ms -= between::centre(block) / per_ms;
        }
        let due = servo_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1));
        if due && n > 0 {
            // (The level held, before the offset is judged: its changes aren't drift.)
            // (By time, the second it changed much in is not judged: its mean is of
            // both levels, and the change was cut in two bites with the servo pulling
            // in between. The next second's is of the new level alone. Small changes
            // are judged as ever: a level that moves a little every second, with a
            // device's uneven blocks, must not stop the servo.)
            // (A gradual move as its mean over the second, as the offset is.)
            let slid = ramp.mean();
            if watch.level(hold + ramp.slid - slid) && *timed {
                *late_sum = 0.0;
                *late_n = 0;
                *prev_late = None;
            }
            watch.slide(ramp.sliding());
            // Far to go, passing through: resampled from here on, what the lane holds too
            // much moved in with the rest. This second's offset is from before it: not
            // judged.
            let over = relevel.map_or(0.0, |(off, _)| off) + watch.moved + ramp.slid - slid;
            let far = watch.filter_far(rate, ramp.left());
            if far {
                *relevel = None;
                ramp.glide_from_above(over);
                *late_sum = 0.0;
                *late_n = 0;
                *prev_late = None;
                servo.resync();
            }
            // The correction a target moving down takes, known: given to the resampler
            // rather than left for the servo to find as an offset and learn as drift.
            let slew = if ramp.sliding() { ramp.ppm } else { 0.0 };
            let limit = cfg.max_correction_ppm.max(0.0);
            if far {
                *applied_ppm = (-slew).clamp(-limit, limit);
                rate.set_relative(1.0 + *applied_ppm * 1e-6);
            }
            shared.fill_sum.store(0, Ordering::Relaxed);
            shared.fill_n.store(0, Ordering::Relaxed);
            // By time: the lateness is the alignment itself, measured cleanly once a
            // second (from the callbacks' times, not the stepping fill). Its slope is
            // the drift left over (1 ms a second is 1000 ppm), learned at once instead
            // of integrated over a minute; a proportional part pulls the offset in
            // (a 10 s time constant). Else the fill's servo holds its level.
            if *timed {
                if *late_n > 0 {
                    let late = *late_sum / *late_n as f64 / 1e6;
                    stats.lock_ok().late_ms = late;
                    let jumped = late.abs() > 5.0 && !recovering;
                    // (What is left of it once a jump is set right.)
                    let mut off = late;
                    // (The level's own change, set right the same way: not a jump of
                    // the clock, and nothing against passing through.)
                    let own = jumped && watch.own_step(late);
                    if !jumped {
                        watch.stepped = 0.0;
                    }
                    if jumped {
                        // A jump (the grandmaster changed, a step): one crossfaded cut,
                        // or silence put in before what plays next.
                        if !own {
                            let mut st = stats.lock_ok();
                            st.jumps += 1;
                            st.last_jump_ms = late;
                        }
                        let mut ring = shared.ring.lock_ok();
                        let n = (late.abs() * per_ms) as usize * rw;
                        if late > 0.0 {
                            let cut = n.min(ring.len());
                            let cut = cut_front(&mut ring, cut, rw, fade);
                            ring.cut += cut as u64;
                            // (The stats after the ring is let go: a device callback
                            // never waits behind a status reader.)
                            drop(ring);
                            let gone = cut as f64 / per_ms;
                            off -= gone;
                            stats.lock_ok().dropped_ms += gone;
                        } else {
                            fade_in_front(&mut ring, rw, fade, fade_left);
                            pad_front(&mut ring, n);
                            let frames = n / rw.max(1);
                            ring.padded += frames as u64;
                            off += frames as f64 / per_ms;
                        }
                        *hold_until = Some(now + Duration::from_secs(2));
                        // The clock may be another now: filtered until it's steady.
                        if !own {
                            watch.leave(rate, "jump");
                        }
                    } else if let Some((t, prev, was)) = *prev_late {
                        let dt = now.duration_since(t).as_secs_f64().max(0.1);
                        // (Between the means of two seconds each one's correction worked
                        // for half: with the last one's alone, a correction that begins
                        // read as 60 ppm of drift.)
                        let residual = -(late - slid - prev) / dt * 1000.0;
                        let in_force = (was + *applied_ppm) / 2.0;
                        // (A second's move beyond what any correction may be is a step
                        // of the source's sound against its stamps, not a clock's drift:
                        // the proportional part pulls it in. Learned as drift, a 2 ms
                        // step put the drift at the limit, and the correction swung to
                        // ±1000 ppm. Passing through there is no
                        // correction to learn for: what is filtered next starts from
                        // none, as the calm that let it through measured.)
                        if rate.is_through() {
                            *drift_ppm = 0.0;
                        } else if residual.abs() <= cfg.max_correction_ppm.max(200.0) {
                            *drift_ppm += 0.6 * (in_force + residual - *drift_ppm);
                        }
                    }
                    // (After a jump from the next second on: the step isn't drift, nor is
                    // what a second it fell in the middle of didn't show of it.)
                    *prev_late = (!jumped).then_some((now, late - slid, *applied_ppm));
                    *drift_ppm = drift_ppm.clamp(-limit, limit);
                    // (Not on what was just set right at once.)
                    // (Nor by a second the level changed in: `Watch::level`.)
                    if rate.is_through() && !jumped && !watch.changed {
                        watch.hold(rate, late, now, relevel);
                        // (The drift as it is now, each calm time: the state's figure
                        // stayed the one it was let through with.)
                        if let Some(d) = watch.through_drift(late, now, relevel.is_some()) {
                            stats.lock_ok().calm_drift_ppm = d;
                        }
                    }
                    if rate.is_through() {
                        *applied_ppm = 0.0;
                    } else {
                        // (A cut or a pad asked for while passing through and not made
                        // before that ended: by time the servo pulls the offset in. Left
                        // waiting, nothing ever took it, and the lane was never steady
                        // again.)
                        *relevel = None;
                        // (On what is left after a jump: with what was just cut still in
                        // it, the lane was sent off at the largest correction for a
                        // second, a millisecond the other way.)
                        *applied_ppm = (*drift_ppm - slew - 100.0 * off).clamp(-limit, limit);
                        rate.set_relative(1.0 + *applied_ppm * 1e-6);
                        let steady = shared.through && !recovering && relevel.is_none();
                        // The source paced by the site clock and the consumer too: one
                        // clock, said by both, passed through once steady (still proven).
                        let trusted = *paced && shared.site_paced.load(Ordering::Relaxed);
                        if let Some(d) =
                            watch.watch(rate, steady, *applied_ppm, off, now, true, trusted)
                        {
                            stats.lock_ok().calm_drift_ppm = d;
                        }
                    }
                }
                *late_sum = 0.0;
                *late_n = 0;
            }
            if rate.is_through() && watch.timed != *timed {
                // Decided by the other measure (site time came or went): filtered until
                // this one has been steady.
                watch.leave(rate, "measure");
            }
            let lead = (!*timed && !far).then_some(fill_ms - hold);
            if let Some(lead) = lead
                && !recovering
                && hold_until.is_none_or(|h| now >= h)
            {
                if *starting {
                    // Settled after a fresh start: how far off the level is, set right
                    // once (a burst at the start, or sound ahead of real time, left it
                    // anywhere; bled off by the servo it took a minute or more). Not for
                    // less than a source block and a device block: that is the start's
                    // timing (blocks arriving a little bunched, a device's callbacks not
                    // the size the level assumes), the latency `heard_at` says is already
                    // the true one, and setting it right was a step ~2 s in (seen in
                    // lip-sync tests: 2 to 7 ms, 3 runs in 10). The servo takes the rest slowly.
                    // (A source that paused and came back: set right as before, at 2 ms;
                    // its sound stopped anyway.)
                    *starting = false;
                    let block_ms = shared.block.load(Ordering::Relaxed) as f64 / per_ms;
                    let noise = if *restarted {
                        2.0
                    } else {
                        (in_block_ms + block_ms).max(2.0)
                    };
                    if lead.abs() > noise && relevel.is_none() && !cfg.keep_start_level {
                        *relevel = Some((lead, now));
                    }
                } else if rate.is_through() && watch.changed {
                    // (Not judged by a second the level changed in: `Watch::level`.)
                } else if rate.is_through() {
                    watch.hold(rate, lead, now, relevel);
                    if !rate.is_through() {
                        servo.resync();
                    } else if let Some(d) = watch.through_drift(lead, now, relevel.is_some()) {
                        stats.lock_ok().calm_drift_ppm = d;
                    }
                } else if relevel.is_none() {
                    let dt = servo_at.map_or(1.0, |t| now.duration_since(t).as_secs_f64());
                    servo.update(lead, dt);
                    *applied_ppm = (servo.ppm() - slew).clamp(-limit, limit);
                    rate.set_relative(1.0 + *applied_ppm * 1e-6);
                    let steady = shared.through && !*starting;
                    if let Some(d) =
                        watch.watch(rate, steady, *applied_ppm, lead, now, false, false)
                    {
                        stats.lock_ok().calm_drift_ppm = d;
                    }
                } else {
                    watch.calm = None;
                }
            } else if lead.is_some() {
                watch.calm = None;
            }
            *servo_at = Some(now);
        }
    }
    *last = Some(now);
    let mut st = stats.lock_ok();
    st.blocks_in += 1;
    st.fill_ms = fill_ms;
    st.hold_ms = hold;
    st.margin_ms = *margin_ms;
    st.by_time = *timed;
    st.source_block_ms = in_block_ms;
    st.dropped_ms += dropped;
    st.correction_ppm = if rate.is_through() { 0.0 } else { *applied_ppm };
    st.through = rate.is_through();
    st.through_ended = watch.ended;
    st.device_block = shared.block.load(Ordering::Relaxed);
}
