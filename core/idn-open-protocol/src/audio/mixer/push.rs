//! A block pushed into a lane: its channels placed, the ring kept to its target.
//!
//! [`push_inner`] runs the steps in order; each step is a function below. The ring is
//! locked once for the columns, then once from taking the block in to the re-level, and
//! every step between runs under that one lock, as it did in one function. No other lock
//! is taken while the ring is held (the target is set before it, the stats after it): a
//! device callback that finds the ring held must not wait behind a status reader.

use super::*;

/// What a push reads of the lane's configuration: copied out with each block (the whole
/// configuration was cloned, its device name with it: an allocation a block).
#[derive(Clone, Copy)]
pub(crate) struct PushCfg {
    pub(crate) latency_ms: u32,
    pub(crate) max_correction_ppm: f64,
    pub(crate) adaptive: bool,
    pub(crate) min_ms: u32,
    /// The least latency the lane may come to as it is configured: the resampler's chunk
    /// is sized by it.
    pub(crate) least_ms: u32,
    pub(crate) keep_start_level: bool,
    pub(crate) extra_ms: u32,
    pub(crate) rise_after: u32,
    pub(crate) fall_after_s: u32,
    pub(crate) slew_ppm: f64,
    pub(crate) cover_start: bool,
}

impl PushCfg {
    pub(crate) fn of(c: &LaneConfig) -> Self {
        PushCfg {
            latency_ms: c.latency_ms,
            max_correction_ppm: c.max_correction_ppm,
            adaptive: c.adaptive,
            min_ms: c.min_ms,
            least_ms: if c.adaptive { c.min_ms } else { c.latency_ms },
            keep_start_level: c.keep_start_level,
            extra_ms: c.extra_ms,
            rise_after: c.rise_after,
            fall_after_s: c.fall_after_s,
            slew_ppm: c.slew_ppm,
            cover_start: c.cover_start,
        }
    }

    /// As [`of`](Self::of), for a lane made as `own` says: held at a latency by its
    /// receiver, it may adapt again, down to its own least.
    pub(crate) fn within(c: &LaneConfig, own: &LaneConfig) -> Self {
        let mut p = Self::of(c);
        if own.adaptive {
            p.least_ms = p.least_ms.min(own.min_ms);
        }
        p
    }

    /// The input frames the resampler takes at a time: a quarter of the least latency,
    /// 1–10 ms. Sound waits in it until a whole chunk is there, which a 10 ms chunk made
    /// longer than a 10 ms target (by site time it was always late).
    fn chunk(&self, sample_rate: u32) -> usize {
        let chunk_ms = (self.least_ms as usize / 4).clamp(1, 10);
        (sample_rate as usize * chunk_ms / 1000).max(32)
    }

    /// The fastest a target coming down may move, ppm: [`RAMP_FAST`] times the slew, a
    /// fifth of the largest correction left for the clocks' drift, never under the slew.
    fn fastest_ppm(&self) -> f64 {
        (self.slew_ppm * RAMP_FAST)
            .min(self.max_correction_ppm * 0.8)
            .max(self.slew_ppm)
            .max(0.0)
    }
}

/// What a block brought, as the target sees it.
#[derive(Clone, Copy)]
pub(super) struct Arrival {
    pub(super) now: Instant,
    /// The same moment as the callbacks' times are said ([`crate::ptp::mono_ns`]).
    pub(super) mono: i64,
    /// Nothing came for 300 ms before it: the source paused.
    pub(super) paused: bool,
    /// Playing steadily: by time, or not in the 2 s after a start or a refill.
    pub(super) steady: bool,
    /// The device's underruns, counted so far.
    pub(super) underruns: u64,
    /// The block's length, ms.
    pub(super) in_block_ms: f64,
    /// How old its first sample was when it came, by its site time, ms (none without).
    pub(super) age_ms: Option<f64>,
}

/// The ring's levels with this block, in ms of device sound, and the units its edits
/// use: device frames per ms, a frame's width, a crossfade's and the quiet search's
/// margin in frames.
#[derive(Clone, Copy)]
struct Levels {
    now: Instant,
    per_ms: f64,
    rw: usize,
    fade: usize,
    margin: usize,
    in_block_ms: f64,
    in_ring_ms: f64,
    /// The target, at least a device block.
    target: f64,
    /// What the ring is filled to before sound starts: the target and a source block.
    prime: f64,
    /// The mean level the servo holds.
    hold: f64,
}

/// The resampled block, ready to join the ring.
struct Resampled {
    /// Its frames, interleaved in the ring's columns (the lane's kept buffer, given back
    /// once copied in).
    fresh: Vec<f32>,
    /// The device channels a routed lane's routes no longer feed.
    gone: Vec<usize>,
    /// The ring's columns, and a frame's width.
    cols: Vec<usize>,
    rw: usize,
}

/// The lists a push works with, kept between pushes (each was allocated anew for every
/// block of every lane).
#[derive(Default)]
pub(super) struct PushScratch {
    /// A routed lane's device channels in use.
    used: Vec<bool>,
    /// The device channels with sound now.
    live: Vec<usize>,
    /// Every device channel (a lane that isn't routed).
    all: Vec<usize>,
    /// The ring's columns (lent to the block's [`Resampled`], given back after).
    cols: Vec<usize>,
    /// (Column, device channel) of each channel copied in.
    copy: Vec<(usize, usize)>,
}

/// The pushing side, apart from the device (see [`Playback::push`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_inner<C: AsRef<[f32]>>(
    shared: &Shared,
    inner: &mut Inner,
    cfg: &PushCfg,
    stats: &Mutex<LaneStats>,
    sample_rate: u32,
    channels: &[C],
    map: Option<&[(usize, u16)]>,
    at: Option<(Ns, Mapping)>,
) {
    // The block's cost ([`LaneCost`]): from here to the end, for a block taken in (one
    // refused or empty costs next to nothing and isn't counted).
    let cost_from = Instant::now();
    let Some(frames) = channels
        .iter()
        .map(|c| c.as_ref().len())
        .max()
        .filter(|&n| n > 0)
    else {
        return;
    };
    // Whatever pushes it: a rate no sound has would size the resampler absurdly.
    if !crate::media::AUDIO_RATES.contains(&sample_rate) {
        shared.errors.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let dev_ch = shared.dev_ch;
    // A routed lane's blocks change their channels with the routes; the resampler
    // works on the device's channels, so only a new rate starts it over.
    let ch = if map.is_some() {
        0
    } else {
        channels.len() as u16
    };
    if !keep_rate(shared, inner, cfg, stats, sample_rate, ch) {
        return;
    }
    if inner.channels_seen != channels.len() {
        // A routed lane's channel count follows its routes without a new stream.
        inner.channels_seen = channels.len();
        stats.lock_ok().source_channels = channels.len() as u16;
    }
    let mut mapped = std::mem::take(&mut inner.mapped);
    match map {
        Some(m) => route_channels_into(channels, frames, dev_ch, m, &mut mapped),
        None => crate::audio::resample::map_channels_into(channels, frames, dev_ch, &mut mapped),
    }
    // Before anything is filtered or summed: a sample that is no number (lossless float
    // carries a sender's as it is; a plugin stuck on one sends nothing else) was the whole
    // sum's from here on, whatever gain came after, a muted source's too.
    for c in &mut mapped {
        idn_common::pcm::clean(c);
    }
    let now = Instant::now();
    let paused = note_pause(shared, inner, now);
    let Resampled {
        fresh,
        gone,
        cols,
        rw,
    } = resample(shared, inner, map, &mapped, paused);
    inner.mapped = mapped;
    // Passing through for this block's chunks (a change the servo makes below takes
    // effect with the next): which of the two the block's cost is counted to.
    let through = inner.rate.as_ref().is_some_and(|(_, _, r)| r.is_through());
    let underruns = shared.underruns.load(Ordering::Relaxed);
    // By time an underrun right after a start counts too: the start was at the
    // sample's time, so running dry again means the latency can't be met.
    let steady = inner.timed || inner.hold_until.is_none_or(|h| now >= h);
    let mono = crate::ptp::mono_ns();
    let arrival = Arrival {
        now,
        mono,
        paused,
        steady,
        underruns,
        in_block_ms: frames as f64 * 1000.0 / sample_rate as f64,
        age_ms: at.map(|(t0, map)| (map.site(mono) - t0) as f64 / 1e6),
    };
    // The target before the ring is locked: adapting takes the sync group's and the
    // stats' locks, which status threads hold too, and a device callback waiting for the
    // ring must never wait behind them.
    if cfg.adaptive {
        // (Adapting: underruns are taken in the target.)
        adapt_target(shared, inner, cfg, stats, arrival);
    } else {
        cover_start(shared, inner, cfg, arrival);
        card_need::learn(shared, inner, cfg, arrival);
        step_margin(inner, cfg, arrival);
    }
    let mut ring = shared.ring.lock_ok();
    let fresh_frames = take_in(shared, inner, &mut ring, fresh, &gone, &cols, rw);
    inner.scratch.cols = cols;
    let lv = set_levels(shared, inner, cfg, &ring, rw, arrival);
    let late_ns = lateness(shared, inner, &ring, lv, frames, sample_rate, at);
    let map = at.map(|(_, map)| map).filter(|_| late_ns.is_some());
    follow_clock(inner, map, mono);
    let was_ready = shared.ready.load(Ordering::Relaxed);
    count_underruns(shared, inner, now, paused, underruns);
    let recovering = inner.hold_until.is_some_and(|h| now < h);
    let owed = if late_ns.is_some() {
        0.0
    } else {
        owed_ms(shared, lv.per_ms)
    };
    let (mut dropped, recovering) =
        trim_surplus(inner, &mut ring, lv, late_ns.is_some(), owed, recovering);
    let young = hear_source(inner, &mut ring, lv, late_ns.is_some());
    // What the stats are told of this block, written once the ring is let go.
    let mut too_old_ms = None;
    let mut through_fixed_ms = 0.0;
    if let Some(late) = late_ns {
        if !was_ready && young {
            // A new lane, still hearing its source: nothing plays yet.
        } else if !was_ready {
            too_old_ms = start_by_time(shared, inner, cfg, &mut ring, lv, late);
        } else {
            inner.late_sum += late;
            inner.late_n += 1;
        }
    } else if !was_ready
        && !young
        && (ring.len() / rw) as f64 / lv.per_ms >= lv.prime - lv.in_block_ms - 0.01
    {
        start_by_level(shared, inner, &mut ring, lv);
    }
    dropped += relevel_step(
        shared,
        inner,
        &mut ring,
        &mut through_fixed_ms,
        Look {
            now,
            per_ms: lv.per_ms,
            rw,
            fade: lv.fade,
            margin: lv.margin,
            fresh_frames,
            by_time: late_ns.is_some(),
        },
    );
    drop(ring);
    if too_old_ms.is_some() || through_fixed_ms > 0.0 {
        let mut st = stats.lock_ok();
        if let Some(late_ms) = too_old_ms {
            st.late_ms = late_ms;
        }
        st.through_fixed_ms += through_fixed_ms;
    }
    servo_second(
        shared,
        inner,
        cfg,
        stats,
        Measured {
            now,
            per_ms: lv.per_ms,
            rw,
            fade: lv.fade,
            hold: lv.hold,
            in_ring_ms: lv.in_ring_ms,
            in_block_ms: lv.in_block_ms,
            dropped,
            recovering,
        },
    );
    let cost_to = Instant::now();
    let sound_ns = frames as u64 * 1_000_000_000 / sample_rate as u64;
    shared.cost.pushed(
        through,
        cost_to.duration_since(cost_from).as_nanos() as u64,
        sound_ns,
    );
    if let Some((push_us, pull_us)) = inner
        .cost_window
        .step(cost_to, &shared.cost, shared.dev_rate)
    {
        // (About once a second.)
        let mut st = stats.lock_ok();
        st.cost.push_us_per_s = push_us;
        st.cost.pull_us_per_s = pull_us;
    }
}

/// Keeps the resampler for the block's rate and channels (`ch`, 0 for a routed lane),
/// or starts a new one: a new stream, counted in the stats. False if none could be
/// made (counted as an error): the block is dropped. The same stream, but a latency that
/// may now come lower than its chunks were made for: a resampler with smaller ones takes
/// over (it kept the chunks of its first latency for good: 10 ms of them at a latency
/// brought from 40 ms down to 5).
#[inline]
fn keep_rate(
    shared: &Shared,
    inner: &mut Inner,
    cfg: &PushCfg,
    stats: &Mutex<LaneStats>,
    sample_rate: u32,
    ch: u16,
) -> bool {
    if inner
        .rate
        .as_ref()
        .is_none_or(|(r, c, _)| (*r, *c) != (sample_rate, ch))
    {
        // (Adapting: sized by the least it may come down to, not where it starts: a lane
        // that started at a Wi-Fi guess kept 10 ms chunks at a 3 ms target.)
        match new_rate(shared, cfg, sample_rate) {
            Some(r) => inner.rate = Some((sample_rate, ch, r)),
            None => {
                shared.errors.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
        inner.servo.reset();
        inner.applied_ppm = 0.0;
        let mut st = stats.lock_ok();
        st.source_rate = sample_rate;
        st.streams += 1;
    } else {
        smaller_chunks(shared, inner, cfg);
    }
    true
}

/// A resampler from `sample_rate` to the device's rate; none if it can't be made.
fn new_rate(shared: &Shared, cfg: &PushCfg, sample_rate: u32) -> Option<Rate> {
    let mut r = Rate::new(
        sample_rate,
        shared.dev_rate,
        shared.dev_ch,
        cfg.chunk(sample_rate),
        0.002 + cfg.max_correction_ppm * 1e-6,
    )
    .ok()?;
    r.allow_through(shared.through);
    Some(r)
}

/// Where the lane's latency may now come lower than its resampler's chunks were made for,
/// one with smaller chunks in its place (never larger ones: they would only wait longer).
/// The filter starts afresh, a couple of ms of sound short: what the ring holds fades out
/// at its end and the sound goes on faded in, not with a step.
fn smaller_chunks(shared: &Shared, inner: &mut Inner, cfg: &PushCfg) {
    let Inner {
        rate,
        watch,
        applied_ppm,
        ..
    } = inner;
    let Some((sample_rate, _, old)) = rate else {
        return;
    };
    if cfg.chunk(*sample_rate) >= old.chunk() {
        return;
    }
    let Some(mut new) = new_rate(shared, cfg, *sample_rate) else {
        return; // The larger chunks go on: late, not silent.
    };
    if old.is_through() {
        watch.leave(old, "level");
    }
    new.take_over(old);
    new.set_relative(1.0 + *applied_ppm * 1e-6);
    *old = new;
    let mut ring = shared.ring.lock_ok();
    let w = ring.width();
    let all: Vec<usize> = (0..w).collect();
    fade_tail(&mut ring, w, &all, (shared.dev_rate / 200) as usize);
}

/// Whether the source paused before this block. Nothing for 300 ms: the source paused
/// (stopped, restarted, a file's end), not the network's jitter. What it sends next is a
/// fresh start.
#[inline]
fn note_pause(shared: &Shared, inner: &mut Inner, now: Instant) -> bool {
    let paused = inner
        .last
        .is_none_or(|l| now.duration_since(l) > Duration::from_millis(300));
    if paused && !shared.ready.load(Ordering::Relaxed) {
        inner.starting = true;
        inner.relevel = None;
        if inner.ever_ready {
            inner.restarted = true;
        }
    }
    paused
}

/// The block through the resampler, interleaved in the ring's columns. Resampled before
/// the ring is locked for the block: the device's callback takes from the ring, and must
/// never wait for a resampling pass (64 channels of it on a mixer input). Interleaved in
/// a plain buffer, then copied in at once (a sample at a time into the ring was a quarter
/// of a mixer lane's work).
#[inline]
fn resample(
    shared: &Shared,
    inner: &mut Inner,
    map: Option<&[(usize, u16)]>,
    mapped: &[Vec<f32>],
    paused: bool,
) -> Resampled {
    let dev_ch = shared.dev_ch;
    let Inner {
        rate,
        watch,
        fresh_buf,
        scratch,
        ..
    } = inner;
    let (_, _, rate) = rate.as_mut().expect("set above");
    if paused && rate.is_through() {
        // Back after a pause: perhaps another sender, on another clock.
        watch.leave(rate, "pause");
    }
    if paused {
        rate.forget();
    }
    // A routed lane resamples only the device channels its routes feed; one dropped
    // from its routes fades out over what the ring still holds of it.
    let mut gone = Vec::new();
    if let Some(m) = map {
        let used = &mut scratch.used;
        used.clear();
        used.resize(dev_ch, false);
        for &(_, d) in m {
            if let Some(u) = used.get_mut(d as usize) {
                *u = true;
            }
        }
        gone = rate.set_used(used);
    }
    rate.push(mapped);
    let mut fresh = std::mem::take(fresh_buf);
    fresh.clear();
    // The ring's columns: the channels with sound now added (a routed lane's), its
    // others silent; copied in by column, each its channel's (only those with sound:
    // the others, a channel being flushed among them, stay the zeros a block starts
    // as).
    let live = &mut scratch.live;
    live.clear();
    live.extend((0..dev_ch).filter(|&c| rate.is_used(c)));
    if map.is_none() && scratch.all.len() != dev_ch {
        scratch.all.clear();
        scratch.all.extend(0..dev_ch);
    }
    let mut cols = std::mem::take(&mut scratch.cols);
    {
        let mut r = shared.ring.lock_ok();
        if map.is_some() {
            r.add_cols(live);
        } else {
            r.add_cols(&scratch.all);
        }
        cols.clear();
        cols.extend_from_slice(&r.cols);
    }
    let rw = cols.len().max(1);
    let copy = &mut scratch.copy;
    copy.clear();
    copy.extend(
        cols.iter()
            .enumerate()
            .filter(|&(_, c)| live.contains(c))
            .map(|(k, &c)| (k, c)),
    );
    let _ = rate.pull(|planar, n| {
        let at = fresh.len();
        fresh.resize(at + n * rw, 0.0);
        let frames = &mut fresh[at..];
        for &(k, c) in copy.iter().filter(|&&(_, c)| c < planar.len()) {
            for (i, &v) in planar[c][..n].iter().enumerate() {
                frames[i * rw + k] = v;
            }
        }
    });
    Resampled {
        fresh,
        gone,
        cols,
        rw,
    }
}

/// Copies the resampled block into the (locked) ring: the channels dropped from the
/// routes faded out, the rest of a fade-in carried on. Gives the frames added; the
/// buffer goes back to the lane for the next block.
#[inline]
fn take_in(
    shared: &Shared,
    inner: &mut Inner,
    ring: &mut Ring,
    mut fresh: Vec<f32>,
    gone: &[usize],
    cols: &[usize],
    rw: usize,
) -> usize {
    let gone_cols: Vec<usize> = gone
        .iter()
        .filter_map(|g| cols.iter().position(|c| c == g))
        .collect();
    fade_tail(ring, rw, &gone_cols, (shared.dev_rate / 200) as usize);
    fade_in_rest(&mut fresh, rw, &mut inner.fade_left);
    ring.extend(fresh.iter().copied());
    let fresh_frames = fresh.len() / rw;
    inner.fresh_buf = fresh;
    fresh_frames
}

/// Adapting (R.30): the target from what the path needs, the arrivals' lateness (not
/// counted while the source pauses or the lane recovers: those aren't the path), and
/// from underruns; coming down, room for the consumer's late callbacks too
/// ([`LaneStats::card_late_ms`]). Then published to the lane's sync group, and the stats.
#[inline]
pub(super) fn adapt_target(
    shared: &Shared,
    inner: &mut Inner,
    cfg: &PushCfg,
    stats: &Mutex<LaneStats>,
    a: Arrival,
) {
    let Arrival {
        now,
        mono,
        paused,
        steady,
        underruns,
        in_block_ms: in_ms,
        age_ms,
    } = a;
    let Inner {
        relevel,
        underruns_seen,
        block_age,
        out_delay_ms,
        age_floor,
        starting,
        jitter,
        auto_ms,
        auto_at,
        underrun_at,
        raised_ms,
        kept_at,
        dry,
        needed,
        spike_at,
        underran_n,
        resumed_at,
        measured,
        settled_from,
        published,
        others_ms,
        group_ms,
        timed,
        rate,
        ramp,
        ..
    } = inner;
    // By time, a block must be here a device block before its first sample is heard: the
    // callback that plays it takes its whole block at once. And a block's last samples
    // wait in the resampler (up to a chunk of it, and its filter's delay) for the block
    // after. So the need there is the arrivals' lateness and those. (Without them the
    // first settling went to a target a late block couldn't meet: an underrun within
    // seconds, the start guess taken back, and minutes of coming down from it: ±50 ms
    // jumps in a lane's first seconds.)
    let dev_ms = if *timed {
        let dev = shared.dev_rate as f64 / 1000.0;
        let held = rate.as_ref().map_or(0.0, |(src, _, r)| {
            r.chunk() as f64 * 1000.0 / (*src as f64).max(1.0) + r.output_delay() as f64 / dev
        });
        // And a block stamped with its first sample's time is a block old when its
        // last one is in and it can be sent: that much less of the target is buffer.
        // Measured, the least age of the last 10–20 s, up to the block's length (a
        // sender that stamps the moment of sending: none; the path's own delay isn't
        // counted here). Held while it moves by less than 1 ms: the two machines'
        // clocks wander that much against each other, and every change of the target
        // is a pad or a cut on every lane of the group.
        let (from, least, before, used) =
            block_age.get_or_insert((now, f64::INFINITY, f64::INFINITY, f64::NAN));
        if now.duration_since(*from) >= Duration::from_secs(10) {
            (*from, *before, *least) = (now, *least, f64::INFINITY);
        }
        if let Some(age) = age_ms {
            *least = least.min(age);
        }
        let seen = least.min(*before);
        if seen.is_finite() {
            let seen = seen.clamp(0.0, in_ms);
            if used.is_nan() || (seen - *used).abs() >= 1.0 {
                *used = seen;
            }
        }
        let age = if used.is_nan() { 0.0 } else { *used };
        // Until the path is measured the start guess holds that age too: a wired
        // start of 10 ms under blocks of 10.7 ran dry until the first settling.
        if !*measured && underrun_at.is_none() {
            *auto_ms = auto_ms.max(cfg.latency_ms as f64 + age);
        }
        // And room for a block a little later than any seen yet, more of it for a
        // long block (a sixth of it, 4 ms at most, in place of the 0.5 ms every lane
        // has): a fifth over the worst lateness of the last half minute left a lane
        // on 10.7 ms blocks about 1 ms, and a block 2 ms later than usual ran it dry
        // every few minutes. By the level a lane has half its block for that.
        let room = ((in_ms / 6.0).min(4.0) - 0.5).max(0.0);
        // And what the device takes is heard its output delay later: the lateness counts
        // that ([`lateness`]), so that much less of the target is buffer. Held as the age
        // is: a sound card's callback times wander a little. (Left out, a lane at a card
        // with 5 ms of buffer settled 5 ms short of what it needed and ran dry until the
        // underruns had raised it there.)
        let out = shared.out_delay_ns.load(Ordering::Relaxed) as f64 / 1e6;
        let out = out.clamp(0.0, 500.0);
        if *out_delay_ms == 0.0 || (out - *out_delay_ms).abs() >= 1.0 {
            *out_delay_ms = out;
        }
        let dev_ms =
            shared.block.load(Ordering::Relaxed) as f64 / dev + held + age + room + *out_delay_ms;
        // (The start guess too, where there is such a delay: at least all of it.)
        if *out_delay_ms > 0.0 && !*measured && underrun_at.is_none() {
            *auto_ms = auto_ms.max(dev_ms + 0.5).min(500.0);
        }
        dev_ms
    } else {
        0.0
    };
    // The arrivals are measured but for a start's (or a resume's) first seconds,
    // whatever the ring does: an underrun or a refill changes nothing about the
    // path, and the late block behind an underrun is the one to measure.
    if paused {
        jitter.reset();
        *resumed_at = Some(now);
    }
    let rush = resumed_at.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2));
    if !paused && !rush {
        jitter.arrive(now, in_ms);
    }
    let floor = (cfg.min_ms as f64).max(0.5).max(*age_floor);
    // What the consumer's callbacks need on top: as late as the latest of them ran, the
    // level held is off by as much (it is held as a mean over early ones and late ones).
    // Counted where the target comes down, not where it rises: a callback that comes late
    // takes nothing early, and an underrun raises it. (Not counted, a lane whose card's
    // callbacks ran late on a busy machine walked down until it ran dry.) A fifth more, as
    // for the arrivals: the next late one may be a little later than any seen.
    let card = shared.card.worst_ms(mono, ADAPT_WINDOW_S);
    let hold = |late: f64, card: f64| ((late + card) * 1.2 + 0.5 + dev_ms).max(floor);
    // Grown for lateness seen in `rise_after` seconds of the window (2: not for one
    // late second alone, which the buffer there is takes or an underrun answers); with
    // 1, `want`, from the last seconds.
    let rise_of = |jitter: &crate::audio::jitter::Jitter, want: f64| match cfg.rise_after {
        0 | 1 => want,
        n => jitter
            .nth_ms(now, ADAPT_WINDOW_S, ADAPT_RISE_S, n as usize)
            .map_or(0.0, |late| hold(late, 0.0)),
    };
    // A level not measured as a lane's later ones are (`ms`: a first settling, what was
    // seen so far) beside what the group's other lanes hold by their measured paths:
    // above that only as far as the rule for a rise (`rise`) takes it.
    let beside = |others: Option<f64>, ms: f64, rise: f64| match others {
        Some(o) if ms > o => rise.max(o).min(ms),
        _ => ms,
    };
    let grow = underruns != *underruns_seen
        && !paused
        && (steady || !rush)
        && underrun_at.is_none_or(|t| now.duration_since(t) >= ADAPT_UNDERRUN_STEP);
    if grow {
        // (From where it was: what is still left of a step down moving in was held. And
        // the group's target, not this lane's own need where that is less: raised from its
        // own, a lane of a group that ran dry at 20 ms went from 17 to 19 and changed
        // nothing, and the 17 was what was remembered. Nor less than the block the device
        // takes at once, which is held whatever the target: raised from 10 ms under a
        // device that takes 33 at a time, the first eleven underruns changed nothing.)
        let block_ms = shared.block.load(Ordering::Relaxed) as f64 * 1000.0
            / f64::from(shared.dev_rate)
            - f64::from(cfg.extra_ms);
        let held = (group_ms.max(*auto_ms) + ramp.left()).max(block_ms);
        // Again after a time of calm, up to as long after the hold as the hold was (it had
        // come down once more): twice the raise and twice the hold of the last. Not within
        // the calm time: that is the same trouble, answered a step at a time.
        // (Counted from the last one that was remembered: a stall is none of the path's
        // trouble. Counted from any, a small underrun soon after a stall kept an old
        // count and its long hold, and where it ran dry was not noted.)
        let same = kept_at.is_some_and(|t| now.duration_since(t) < ADAPT_CALM);
        // Up to what the last seconds needed, where that is known to be more.
        let need = jitter.need_ms(now, ADAPT_RISE_S);
        let short = need.map_or(0.0, |late| hold(late, card) - held);
        let one = (held / 2.0).clamp(0.5, 2.0);
        // A spike between the two sizes: a stall the first time, the path's when it
        // comes again after a calm time.
        let spike = short > ADAPT_SHORT_MAX_MS && short <= ADAPT_STALL_MS;
        let since = spike_at.map(|t| now.duration_since(t));
        let again = spike && since.is_some_and(|d| d >= ADAPT_CALM && d < ADAPT_MEMORY);
        if spike && since.is_none_or(|d| d >= ADAPT_CALM) {
            *spike_at = Some(now);
        }
        // Nothing is learnt of the path from a stall, nor before the arrivals have been
        // measured at all (a start's first seconds: an underrun there was remembered as
        // the path's whatever caused it, and held a start guess up for an hour).
        let stall = need.is_none() || (short > ADAPT_SHORT_MAX_MS && !again);
        // Nor is a level it played at for another reason than its own need (its group's
        // target, a step down still moving in) one its path ran dry at: kept as too low,
        // it held the whole group up long after the lane that needed it had gone.
        // (The device's block is no such reason: a lane alone is held by it too.)
        let own = held - auto_ms.max(block_ms) <= ADAPT_SHORT_MAX_MS;
        let grown = if stall {
            // Its step alone.
            (held + one).min(500.0)
        } else {
            if same {
                // The same trouble, a step higher: dry there too.
                if let (true, Some(d)) = (own, dry.as_mut()) {
                    d.0 = d.0.max(held);
                }
            } else {
                *underran_n = match kept_at.map(|t| now.duration_since(t)) {
                    Some(d) if d < ADAPT_MEMORY * (2u32 << *underran_n) => {
                        (*underran_n + 1).min(ADAPT_REPEATS)
                    }
                    _ => 0,
                };
                // Dry again where it ran dry before, or just above: that level is kept
                // as too low for twice as long.
                let again = match *dry {
                    Some((at_ms, at, n))
                        if held <= at_ms + 1.5
                            && now.duration_since(at) < ADAPT_FLOOR * (2u32 << n) =>
                    {
                        (n + 1).min(ADAPT_REPEATS)
                    }
                    _ => 0,
                };
                if own {
                    *dry = Some((held, now, again));
                }
            }
            let times = if same { 1 } else { 1u32 << *underran_n };
            let grown = (held + (one * f64::from(times)).max(short)).min(500.0);
            *raised_ms = grown;
            *kept_at = Some(now);
            grown
        };
        // (Back to the start guess only where the lane is alone: beside lanes that have
        // measured their paths it is raised as any lane that runs dry, a step or what
        // was short. Taken back there, one new lane that ran dry once in its first half
        // minute raised every lane of its group to its guess: 48 ms of silence on all
        // of them at a tunnel's 64.)
        let alone = others_ms.is_none();
        *auto_ms = match settled_from.take() {
            Some((guess, at)) if alone && now.duration_since(at) < Duration::from_secs(30) => {
                // (A cut the settle asked for, not made yet, called off: it would
                // take the restored level away again.)
                if relevel.is_some_and(|(off, _)| off > 0.0) {
                    *relevel = None;
                }
                *starting = false;
                grown.max(guess)
            }
            _ => grown,
        };
        *auto_at = Some(now);
        *underrun_at = Some(now);
        // (Not from a step before the arrivals have been measured at all: nothing was
        // learnt of the path, and the guess with that step on it is still a guess, not
        // the group's need.)
        *measured |= need.is_some();
    } else if let Some(need) = jitter.need_ms(now, ADAPT_RISE_S) {
        // (A rise is taken from the last seconds' arrivals; a fall only from the whole
        // window.)
        let want = hold(need, 0.0);
        let rise = rise_of(&*jitter, want);
        if rise > *auto_ms {
            *auto_ms = rise.min(500.0);
            *auto_at = Some(now);
            *measured = true;
        } else if !*measured && underrun_at.is_none() {
            // The first settling (the smallest buffer that doesn't
            // click): once the path has been measured, straight down to what it
            // needs rather than 1 ms every 5 s from the start guess (10 ms wired:
            // over a minute to reach 2 ms on a calm path). From then on as below:
            // grown at once, brought down slowly. The sound held for the guess
            // is set right once as after a fresh start (`starting`): the next look
            // measures the level against the target actually played (the sync
            // group's, not this lane's guess) and cuts at a quiet moment — not on
            // a lane playing by time (its lateness check does that; a cut asked
            // there was never made, and blocked the rest),
            // nor with `keep_start_level`.
            *settled_from = Some((*auto_ms, now));
            // (Late callbacks keep it from falling so far, and never raise it.)
            let settle = want.max(hold(need, card).min(*auto_ms));
            // Beside lanes that have measured their paths, no higher than they hold but
            // by the rule for a rise: this settling takes the latest block of its three
            // seconds alone, and the callbacks' lateness up to the guess, and what it
            // settles at the whole group plays at.
            *auto_ms = beside(*others_ms, settle, rise);
            *auto_at = Some(now);
            *measured = true;
            if relevel.is_none() {
                *starting = true;
            }
        } else if let Some(long) = jitter.need_ms(now, ADAPT_WINDOW_S) {
            // (No lower than the most the path needed in a long time: a block later
            // than any of the last half minute comes every few minutes on many paths.)
            let want = needed.note(
                now,
                hold(long, card),
                Duration::from_secs(u64::from(cfg.fall_after_s)),
                ADAPT_STALL_MS,
            );
            let calm =
                |t: &Option<Instant>, d: Duration| t.is_none_or(|t| now.duration_since(t) >= d);
            // (Not below where the last underrun raised it to, for a while. Held at half a
            // millisecond over where it ran dry, it was back there within a minute.)
            let want = if calm(kept_at, ADAPT_MEMORY * (1u32 << *underran_n)) {
                want
            } else {
                want.max(*raised_ms)
            };
            // (Nor, for longer, to where it ran dry.)
            let want = match *dry {
                Some((at_ms, at, n)) if now.duration_since(at) < ADAPT_FLOOR * (1u32 << n) => {
                    want.max(at_ms + 1.0)
                }
                _ => want,
            };
            // (Far above it, as often as the ramp follows at its fastest.)
            let every = if *auto_ms - want > ADAPT_FAR_MS && cfg.slew_ppm > 0.0 {
                ADAPT_STEP.div_f64(cfg.fastest_ppm() / cfg.slew_ppm)
            } else {
                ADAPT_STEP
            };
            if want + 1.0 <= *auto_ms && calm(auto_at, every) && calm(underrun_at, ADAPT_CALM) {
                *auto_ms = (*auto_ms - 1.0).max(want);
                *auto_at = Some(now);
            }
            if *auto_ms <= want + 1.0 {
                *measured = true;
            }
        }
    }
    // In line with the mixer's other sources: the largest need among them. (A
    // start guess, not measured yet, is this lane's alone: a laptop's Wi-Fi
    // start of 40 ms raised every lane of the group and the site's with it.)
    // Until then it says what it has measured so far, at most its guess.
    // (And beside lanes that have measured theirs, more than they hold only by the rule
    // for a rise: one late block in a new lane's first seconds raised them all for as
    // long as it was looked back at, silence put in and cut out again.)
    let publish = if *measured {
        *auto_ms
    } else {
        let so_far = jitter
            .need_ms(now, ADAPT_RISE_S)
            .map_or(floor, |n| hold(n, card))
            .min(*auto_ms);
        match *others_ms {
            Some(o) if so_far > o => beside(Some(o), so_far, rise_of(&*jitter, so_far)),
            _ => so_far,
        }
    };
    // (At most every 20 ms unless it changed: with 32 sources a mixer's group was
    // locked 16,000 times a second, a tenth of the pushing's cost.)
    if publish != published.1
        || published
            .0
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(20))
    {
        *published = (Some(now), publish);
        let said = shared.sync.publish(shared.sync_id, publish, *measured, now);
        (*group_ms, *others_ms) = (said.group_ms, said.others_ms);
    }
    *group_ms = group_ms.max(*auto_ms);
    let mut st = stats.lock_ok();
    st.adaptive = true;
    st.target_ms = group_ms.round() as u32 + cfg.extra_ms;
    st.jitter_ms = jitter.need_ms(now, 1).map_or(st.jitter_ms, |_| {
        jitter
            .need_ms(now, ADAPT_WINDOW_S)
            .unwrap_or_else(|| jitter.need_ms(now, 1).unwrap_or(0.0))
    });
    st.card_late_ms = card;
}

/// Room over what a start is known to need, ms: as an adapting lane has.
const START_ROOM_MS: f64 = 0.5;

/// [`LaneConfig::cover_start`]: until the lane first plays, the margin is what is known to
/// be needed over what is held. That is the consumer's figures ([`card_need::figures_ms`])
/// and the source's age: a block stamped with its first sample's time is a block old when it
/// comes. The least age seen counts, up to the block's length, so a backlog doesn't; a
/// source older than that raises the margin as ever ([`raise_for_age`]), and is then left
/// alone here. (At 60 frames a second and 10 ms set, a lane held one frame's 16.7 ms and
/// needed 20: it ran dry twice, a frame of silence each time, up to a second after its
/// start.)
#[inline]
pub(super) fn cover_start(shared: &Shared, inner: &mut Inner, cfg: &PushCfg, a: Arrival) {
    if !cfg.cover_start || inner.ever_ready || inner.margin_at.is_some() {
        return;
    }
    let (Some(age), Some(figures)) = (a.age_ms, card_need::figures_ms(shared, inner)) else {
        return;
    };
    let least = inner.start_age_ms.map_or(age, |l| l.min(age));
    inner.start_age_ms = Some(least);
    let block_ms =
        f64::from(shared.block.load(Ordering::Relaxed)) * 1000.0 / f64::from(shared.dev_rate);
    let need = figures + least.clamp(0.0, a.in_block_ms) + START_ROOM_MS;
    inner.margin_ms = (need - f64::from(cfg.latency_ms).max(block_ms)).max(0.0);
    inner.margin_floor = inner.margin_ms;
}

/// Not adapting: the margin on the latency set. Each underrun while playing steadily
/// (not in the 2 s after a start or a refill, when one or two are expected) adds 2 ms to
/// the target, up to the target again (at least 20 ms), so a path with more jitter than
/// the target covers settles at what it needs instead of breaking up. Ten clean minutes
/// give 1 ms back, never down to the margin the last underrun happened at (1 ms above it
/// at least): giving back a minute at a time walked it down to the level that underran,
/// again and again. (A source that paused ran it dry, not the path's jitter: else the
/// target grows 2 ms with each restart of a sender.)
#[inline]
fn step_margin(inner: &mut Inner, cfg: &PushCfg, a: Arrival) {
    let Inner {
        underruns_seen,
        margin_ms,
        margin_at,
        margin_floor,
        ..
    } = inner;
    let now = a.now;
    if a.underruns != *underruns_seen && a.steady && !a.paused {
        // Steps of half the target, 0.5 to 2 ms: at an ultra-low 2 ms, 2 ms steps
        // tripled it after a few start-up underruns.
        // Not below what the source's age already needed (an underrun
        // cut a margin `too_old` raised, and the lane cut and underran again).
        let cap = (cfg.latency_ms as f64)
            .max(20.0)
            .max(*margin_floor)
            .min(500.0);
        let step = (cfg.latency_ms as f64 / 2.0).clamp(0.5, 2.0);
        *margin_floor = (*margin_ms + step / 2.0).min(cap);
        *margin_ms = (*margin_ms + step).min(cap);
        *margin_at = Some(now);
    } else if *margin_ms > *margin_floor
        && margin_at.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(600))
    {
        *margin_ms = (*margin_ms - 1.0).max(*margin_floor);
        *margin_at = Some(now);
    }
}

/// The levels this block is held to, published for the device's side (the start level,
/// and when sound was last pushed).
///
/// Levels, all in ms of device sound. The ring steps up by a source block as each
/// arrives and down by a device block as each is taken. Between arrivals it must
/// never fall below the target (at least a device block, so a callback is always
/// served), so right after an arrival it holds target + a source block: that is
/// `prime`, what the ring is filled to before sound starts and trimmed back to
/// after a gap. What the callbacks find after taking their block then cycles from
/// prime − device block down to the target, so its mean, which the servo holds,
/// is target + half a source block − half a device block (`hold`). Priming
/// exactly there leaves the servo nothing to drain: it only tracks drift.
#[inline]
fn set_levels(
    shared: &Shared,
    inner: &mut Inner,
    cfg: &PushCfg,
    ring: &Ring,
    rw: usize,
    a: Arrival,
) -> Levels {
    let per_ms = shared.dev_rate as f64 / 1000.0; // frames per ms
    let block_ms = shared.block.load(Ordering::Relaxed) as f64 / per_ms;
    let target = if cfg.adaptive {
        inner.group_ms.max(inner.auto_ms) + f64::from(cfg.extra_ms)
    } else {
        // The margin on what is held, which is a device block at least. (On the latency
        // set alone, a device that takes more at once than that got nothing from the
        // margin until it had grown past the difference, and it stops at 20 ms: by time,
        // a video frame of sound taken at once at 30 a second or fewer, 10 ms set, ran
        // dry at the end of every frame.)
        (cfg.latency_ms as f64).max(block_ms) + inner.margin_ms
    };
    // A small step down moves in gradually; a larger one too when it is the lanes' common
    // target that comes down (not this lane's first settling just now, nor a latency set:
    // those are cut once).
    inner.ramp.fastest = cfg.fastest_ppm();
    inner.ramp.others = cfg.adaptive && inner.settled_from.is_none_or(|(_, at)| at != a.now);
    let playing = shared.ready.load(Ordering::Relaxed);
    let target = inner.ramp.step(target, cfg.slew_ppm, playing, a.now);
    let in_block_ms = a.in_block_ms;
    let target = target.max(block_ms);
    let prime = target + in_block_ms;
    shared
        .start_ns
        .store((prime * 1e6) as i64, Ordering::Relaxed);
    let mono = crate::ptp::mono_ns();
    shared.pushed_mono.store(mono, Ordering::Relaxed);
    if shared.between {
        // (The time before the length: a callback between the two counts a block of the
        // old length from the new time, a frame or two off for one reading.)
        let made = inner.made.pushed(mono, (in_block_ms * 1e6) as i64);
        shared.made_mono.store(made, Ordering::Relaxed);
        shared
            .made_block
            .store((in_block_ms * per_ms).round() as u32, Ordering::Relaxed);
    }
    let hold = target + in_block_ms / 2.0 - block_ms / 2.0;
    let in_ring_ms = (ring.len() / rw) as f64 / per_ms;
    Levels {
        now: a.now,
        per_ms,
        rw,
        // Every cut is crossfaded over 5 ms.
        fade: (5.0 * per_ms) as usize,
        margin: (per_ms as usize).max(1),
        in_block_ms,
        in_ring_ms,
        target,
        prime,
        hold,
    }
}

/// By time (idn-clock.md §C.4): how late the ring's front sample will play against
/// its site time + the target, ns; `None` without a site time (or one to trust). Its
/// time: the block's, plus the block, less what the resampler still holds and its
/// filter's delay, less the ring. When it plays: after the block the device took last,
/// and the device's own delay.
#[inline]
fn lateness(
    shared: &Shared,
    inner: &Inner,
    ring: &Ring,
    lv: Levels,
    frames: usize,
    sample_rate: u32,
    at: Option<(Ns, Mapping)>,
) -> Option<f64> {
    let rw = lv.rw;
    at.and_then(|(t0, map)| {
        let (_, _, rate) = inner.rate.as_ref().expect("set above");
        let ns_src = 1e9 / sample_rate as f64;
        let ns_dev = 1e9 / shared.dev_rate as f64;
        let tail = frames as f64 * ns_src
            - rate.pending() as f64 * ns_src
            - rate.output_delay() as f64 * ns_dev;
        let front = tail - (ring.len() / rw) as f64 * ns_dev;
        let cb = Some(shared.cb_mono.load(Ordering::Relaxed))
            .filter(|&c| c != 0)
            .unwrap_or_else(crate::ptp::mono_ns);
        let block_ns = frames_until_taken(shared, cb) * ns_dev;
        let due = (map.site(cb) - t0) as f64
            + block_ns
            + shared.out_delay_ns.load(Ordering::Relaxed) as f64;
        // Seconds off: the sender's clock is wrong (or lies), not the network. Played
        // by the buffer level instead (the ring grew without
        // bound waiting for the time, or an hour of silence went in at once).
        Some(due - (front + lv.target * 1e6)).filter(|l| l.abs() < 2e9)
    })
}

/// How many frames after the callback noted at `cb` the lane's next sample is taken: a
/// block, or none for a lane not playing yet that the callback under way has yet to come
/// to: started now, it plays in that very callback, not in the one after. (Counted a block
/// later, it started a block early.)
pub(super) fn frames_until_taken(shared: &Shared, cb: i64) -> f64 {
    let looked = shared.looked_mono.load(Ordering::Relaxed);
    if looked != 0 && looked < cb && !shared.ready.load(Ordering::Relaxed) {
        0.0
    } else {
        shared.block.load(Ordering::Relaxed) as f64
    }
}

/// A step of the site time between two blocks that counts as a move, ms (a mapping's own
/// refinements are some microseconds).
const STEP_MS: f64 = 0.5;

/// Switches between playing by time (`map`, the site time the block was timed by) and by
/// the buffer level as the site time comes and goes. When it comes, or steps by
/// [`STEP_MS`], the lateness is measured afresh from this block on. (In a second the step
/// fell in, the mean showed a part of it: one of 12 ms was cut in two, and the part shown of
/// one of 2 ms was learned as drift, 800 ppm of it.)
#[inline]
pub(super) fn follow_clock(inner: &mut Inner, map: Option<Mapping>, mono: i64) {
    let was = std::mem::replace(&mut inner.map, map);
    let Some(map) = map else {
        if inner.timed {
            // Back to the buffer level: no shared clock any more (or not one to trust).
            inner.timed = false;
            inner.servo.reset();
        }
        return;
    };
    let back = !std::mem::replace(&mut inner.timed, true);
    let stepped =
        was.is_some_and(|m| ((map.site(mono) - m.site(mono)) as f64 / 1e6).abs() >= STEP_MS);
    if back || stepped {
        inner.late_sum = 0.0;
        inner.late_n = 0;
        inner.prev_late = None;
    }
}

/// The device's new underruns: counted as a pause's or the path's, and the servo held
/// off for 2 s.
#[inline]
fn count_underruns(shared: &Shared, inner: &mut Inner, now: Instant, paused: bool, underruns: u64) {
    if underruns != inner.underruns_seen {
        let n = underruns - inner.underruns_seen;
        if paused {
            &shared.pauses
        } else {
            &shared.jitter_underruns
        }
        .fetch_add(n, Ordering::Relaxed);
        inner.underruns_seen = underruns;
        inner.hold_until = Some(now + Duration::from_secs(2));
        inner.servo.resync();
    }
}

/// A consumer later than this for its next block, ms, is held up; under it, its callbacks'
/// jitter.
const HELD_UP_MS: f64 = 50.0;

/// The most kept for a consumer that is held up, ms. (One that is gone for good leaves no
/// more than this and the usual surplus in the ring.)
const OWED_MOST_MS: f64 = 1000.0;

/// The sound a playing lane's consumer has not come for though it was due, ms, up to
/// [`OWED_MOST_MS`]: the time since its last block was due, less that block. Taken all at
/// once, each block said to be due when it was ([`block_due`]), it goes down as the ring
/// does; a consumer that goes on from now (a sound card) is owed nothing any more.
#[inline]
fn owed_ms(shared: &Shared, per_ms: f64) -> f64 {
    let last = shared.cb_mono.load(Ordering::Relaxed);
    if last == 0 || !shared.ready.load(Ordering::Relaxed) {
        return 0.0;
    }
    let block_ms = f64::from(shared.block.load(Ordering::Relaxed)) / per_ms;
    let missed = crate::ptp::mono_ns().saturating_sub(last) as f64 / 1e6 - block_ms;
    if missed < HELD_UP_MS {
        0.0
    } else {
        missed.min(OWED_MOST_MS)
    }
}

/// Too much sound. Far past the prime level at any time (a clock step): cut to
/// prime. While recovering from a gap, the backlog arrives in a rush, and its tail
/// would leave a surplus the servo takes a minute per 30 ms to bleed off; cutting
/// while it still arrives would cost a cut per block, so the fill is
/// watched and cut once, when it has stopped growing (under 5 ms in 100 ms). Every
/// cut is crossfaded over 5 ms. The recovery lasts while the ring is over.
///
/// What the consumer is `owed` ([`owed_ms`]) is no surplus: it comes for it. (Cut, a
/// consumer held up for 300 ms found 250 of them gone, and the lane ran dry.)
///
/// Gives the ms cut, and whether the lane is recovering.
#[inline]
fn trim_surplus(
    inner: &mut Inner,
    ring: &mut Ring,
    lv: Levels,
    by_time: bool,
    owed: f64,
    mut recovering: bool,
) -> (f64, bool) {
    let Levels {
        now,
        per_ms,
        rw,
        fade,
        margin,
        in_block_ms,
        in_ring_ms,
        prime,
        ..
    } = lv;
    let Inner {
        servo,
        hold_until,
        last_trim,
        growth,
        starting,
        relevel,
        cut_asked,
        ..
    } = inner;
    let mut dropped = 0.0;
    // Far over by what is owed alone: nothing is cut, but the servo is held off as after a
    // cut (the levels read while the consumer catches up say nothing of the clocks).
    if owed > 0.0 && in_ring_ms > prime + 250.0 {
        *hold_until = Some(now + Duration::from_secs(2));
        servo.resync();
    }
    let in_ring_ms = in_ring_ms - owed;
    // (A source block over prime is how readiness leaves it: not a burst.)
    // (Nor judged while the consumer is held up: just before it takes a large block the
    // level is that much over, and it stays there for as long as the stall.)
    let over = owed == 0.0 && in_ring_ms > prime + in_block_ms + 10.0;
    // (Not for the small surplus a fresh start leaves: the level is measured once the
    // start has settled, and a fill hovering about `over` held that off for ever.)
    let small_start = *starting && !*cut_asked && in_ring_ms < prime + 100.0;
    // (By time the lateness check deals with a surplus: held off while it lasted, a
    // lower latency slewed at 1000 ppm instead of being cut.)
    if recovering && over && relevel.is_none() && !small_start && !by_time {
        *hold_until = Some(now + Duration::from_secs(2));
        growth.push((now, in_ring_ms));
        growth.retain(|(t, _)| now.duration_since(*t) <= Duration::from_millis(300));
    } else if !over {
        growth.clear();
    }
    let settled = growth
        .iter()
        .find(|(t, _)| now.duration_since(*t) >= Duration::from_millis(100))
        .is_some_and(|(_, then)| in_ring_ms - then < 5.0);
    let spaced = last_trim.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(500));
    // Where it is cut: in a quiet stretch if the ring has one; else at the front for a
    // backlog (over 100 ms: stale sound, after the network held it up) or a lower
    // latency asked for; a smaller surplus, the burst a source starts with, waits up
    // to 5 s for a quiet moment instead (`relevel`): cut at the front, it was the
    // start of a sound (its first 44 ms lost).
    if !by_time && (in_ring_ms > prime + 250.0 || (recovering && over && settled)) && spaced {
        let keep = ((prime + owed) * per_ms) as usize * rw;
        let n = (ring.len() - keep) / rw;
        let quiet = cut_quiet(ring, n, rw, margin, None);
        if quiet || *cut_asked || n as f64 / per_ms > 100.0 {
            dropped = if quiet {
                ring.moved += 1;
                n as f64 / per_ms
            } else {
                let cut = cut_front(ring, n * rw, rw, fade);
                ring.cut += cut as u64;
                cut as f64 / per_ms
            };
            *hold_until = Some(now + Duration::from_secs(2));
            *last_trim = Some(now);
            growth.clear();
            recovering = true;
            *relevel = None;
            *cut_asked = false;
            servo.resync();
        } else if relevel.is_none() {
            *relevel = Some((n as f64 / per_ms, now));
            growth.clear();
        }
    }
    (dropped, recovering)
}

/// Before it first plays: whether the lane is still young (hearing its source, not
/// started yet), and while it is, no more kept than a start needs. Its blocks coming
/// evenly (the sound heard so far is the time since the first came, and that block: a
/// source pushing in real time) need no waiting for.
#[inline]
fn hear_source(inner: &mut Inner, ring: &mut Ring, lv: Levels, by_time: bool) -> bool {
    let Levels {
        now,
        per_ms,
        rw,
        in_block_ms,
        prime,
        ..
    } = lv;
    let Inner {
        ever_ready,
        heard_ms,
        heard_from,
        heard_n,
        ..
    } = inner;
    let even = !*ever_ready && {
        let (since, first) = *heard_from.get_or_insert((now, in_block_ms));
        *heard_n += 1;
        let ahead = *heard_ms + in_block_ms - first - now.duration_since(since).as_secs_f64() * 1e3;
        *heard_n >= 3 && ahead.abs() <= (in_block_ms / 2.0).max(2.0)
    };
    let young = !*ever_ready && *heard_ms < NEW_LANE_MS && !even;
    if !*ever_ready {
        *heard_ms += in_block_ms;
    }
    if young {
        // Not heard yet: no more than a start needs is kept (the next block brings it
        // to the prime level).
        let keep = ((prime - in_block_ms).max(0.0) * per_ms) as usize * rw;
        if !by_time && ring.len() > keep {
            let extra = ring.len() - keep;
            ring.drain(..extra / rw * rw);
            ring.cut += (extra / rw) as u64;
        }
    }
    young
}

/// The lane ready to play: the device's side told, its fill measured afresh, the servo
/// held off for 2 s. It starts where it should be at the level `hold`, ms: nothing the
/// level did before is left to set right.
#[inline]
pub(super) fn mark_ready(shared: &Shared, inner: &mut Inner, now: Instant, hold: f64) {
    shared.ready.store(true, Ordering::Relaxed);
    inner.ever_ready = true;
    shared.fill_sum.store(0, Ordering::Relaxed);
    shared.fill_n.store(0, Ordering::Relaxed);
    inner.hold_until = Some(now + Duration::from_secs(2));
    inner.servo_at = None;
    inner.watch.started(hold, &mut inner.relevel);
    inner.ramp.mean();
}

/// By time, not playing yet: starts when the front sample is due (`late` ns, the front's
/// lateness): what is older is cut (nothing has been heard yet); younger, it waits for its
/// time. Gives the age that raised the target, ms, for the stats (written once the ring
/// is let go).
#[inline]
fn start_by_time(
    shared: &Shared,
    inner: &mut Inner,
    cfg: &PushCfg,
    ring: &mut Ring,
    lv: Levels,
    late: f64,
) -> Option<f64> {
    let Levels {
        now,
        per_ms,
        rw,
        fade,
        ..
    } = lv;
    let frames_of = |ns: f64| (ns.abs() * per_ms / 1e6) as usize * rw;
    if late >= 0.0 && ring.len() > frames_of(late) {
        ring.drain(..frames_of(late));
        ring.cut += (frames_of(late) / rw) as u64;
        fade_in_front(ring, rw, fade, &mut inner.fade_left);
        mark_ready(shared, inner, now, lv.hold);
        // (A cut or a pad still waiting from before it ran dry: this start is at the
        // sample's time already. Made after it, the lane was off by as much again.)
        inner.relevel = None;
        inner.late_sum = 0.0;
        inner.late_n = 0;
        inner.too_old = None;
        None
    } else if late >= 0.0 {
        ring.moved += 1;
        ring.clear(); // all of it too old
        raise_for_age(inner, cfg, now, late, lv.target)
    } else {
        // Younger than its time: it waits, and will start.
        inner.too_old = None;
        None
    }
}

/// By time, everything in the ring too old to start with. Every block for 200 ms too old
/// to start with: it isn't a stale burst, the source's sound is that old when it gets
/// here (a network-audio device's, stamped with its time on its network: 5 ms before; the
/// lane aimed at 2 ms, never started, and said nothing: R33-A). The target then has to
/// cover that age: raised by the least of what was seen and a little, as after an
/// underrun (adapting: from `target`, the level it was too old for, ms; else the margin
/// on the latency set). Gives the age, ms, when it raised the target. (Raised from the
/// lane's own need, a lane that plays at its group's 40 ms and needs 10 itself, 0.1 ms
/// too late for the 40, went to 11, and stayed silent round after round until its own
/// had passed the 40.)
#[inline]
pub(super) fn raise_for_age(
    inner: &mut Inner,
    cfg: &PushCfg,
    now: Instant,
    late: f64,
    target: f64,
) -> Option<f64> {
    let Inner {
        margin_ms,
        margin_at,
        margin_floor,
        too_old,
        age_floor,
        auto_ms,
        auto_at,
        measured,
        ..
    } = inner;
    let late_ms = late / 1e6;
    // The 200 ms are of blocks in a row: a gap in the source (a
    // reconnect) starts them again (one stale block after
    // it raised the target at once).
    if too_old.is_some_and(|(_, _, last)| now.duration_since(last) > Duration::from_millis(100)) {
        *too_old = None;
    }
    let (since, least, last) = too_old.get_or_insert((now, late_ms, now));
    *least = least.min(late_ms);
    *last = now;
    if now.duration_since(*since) >= Duration::from_millis(200) {
        let more = *least + 1.0;
        if cfg.adaptive {
            let played = (target - f64::from(cfg.extra_ms)).max(*auto_ms);
            *auto_ms = (played + more).min(500.0);
            *age_floor = *auto_ms;
            *auto_at = Some(now);
            *measured = true;
        } else {
            // Capped as adapting is (it once had no cap).
            *margin_ms = (*margin_ms + more).min(500.0);
            *margin_floor = *margin_ms;
            *margin_at = Some(now);
        }
        *too_old = None;
        return Some(late_ms);
    }
    None
}

/// By the buffer level, not playing yet, the ring within a source block of the prime
/// level: it starts.
///
/// Readiness comes right after an arrival that brings the ring within a source
/// block of the prime level: silence put before the sound makes up the rest, so
/// it starts at the level held, and every sample's latency is the same from the
/// first on (started past it, the surplus was cut at a quiet moment ~2 s later: a
/// step in the lip-sync). Over it (a burst), it is kept, played a little later,
/// and set right once settled. (Cut, it was the front of what the source resumed
/// with: after a pause the first 10-21 ms of its sound were lost, a short sound
/// at a file's start entirely.) The sound faded in, so a resume mid-wave doesn't
/// click.
#[inline]
fn start_by_level(shared: &Shared, inner: &mut Inner, ring: &mut Ring, lv: Levels) {
    let Levels {
        now,
        per_ms,
        rw,
        fade,
        prime,
        ..
    } = lv;
    fade_in_front(ring, rw, fade, &mut inner.fade_left);
    let short = (prime * per_ms) as usize * rw;
    if ring.len() < short {
        let n = (short - ring.len()) / rw * rw;
        pad_front(ring, n);
        ring.moved += 1;
    }
    mark_ready(shared, inner, now, lv.hold);
}
