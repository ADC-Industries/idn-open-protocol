//! The soundcheck's reader: blocks read ahead, crossfades and the section loop.

use super::*;

/// A crossfade's other side (the sound that would have gone on past a turn or a cut), by
/// track, and how far it has gone.
pub(super) struct Fade {
    pub(super) tail: Vec<Vec<f32>>,
    pub(super) len: usize,
    pub(super) at: usize,
}

impl Fade {
    /// `len` frames long; none under way.
    pub(super) fn new(len: usize) -> Fade {
        Fade {
            tail: Vec::new(),
            len,
            at: len,
        }
    }

    pub(super) fn stop(&mut self) {
        self.at = self.len;
    }

    /// Under way afresh from `tail` (`len` frames a track).
    pub(super) fn restart(&mut self, tail: Vec<Vec<f32>>) {
        self.tail = tail;
        self.at = 0;
    }

    /// Under way afresh from the blocks a cut dropped: their first frames.
    pub(super) fn restart_from_blocks(&mut self, tracks: usize, gone: &VecDeque<(u64, Block)>) {
        let mut tail = vec![Vec::with_capacity(self.len); tracks];
        for (_, b) in gone {
            for (t, (_, v)) in tail.iter_mut().zip(b) {
                let k = (self.len - t.len()).min(v.len());
                t.extend_from_slice(&v[..k]);
            }
        }
        for t in &mut tail {
            t.resize(self.len, 0.0);
        }
        self.restart(tail);
    }

    /// Into frames `off..off + n` of `lanes` (the sound after the change, faded in), as
    /// far as it still goes: the other side faded out under them.
    pub(super) fn mix<'a>(
        &mut self,
        lanes: impl Iterator<Item = &'a mut Vec<f32>>,
        off: usize,
        n: usize,
    ) {
        let k = self.len.saturating_sub(self.at).min(n);
        if k == 0 {
            return;
        }
        let whole = (self.len + 1) as f32;
        for (l, t) in lanes.zip(&self.tail) {
            for i in 0..k {
                let w = (self.at + i + 1) as f32 / whole;
                l[off + i] = l[off + i] * w + t[self.at + i] * (1.0 - w);
            }
        }
        self.at += k;
    }
}

/// A section loop's stretcher: every track on its one timeline, from a place in the
/// recording.
pub(super) struct Looper {
    pub(super) sx: Stretch,
    /// The recording frame of the stretcher's input frame 0 (since its last reset).
    pub(super) base: u64,
    /// The input fed, by track.
    pub(super) input: Vec<Vec<f32>>,
}

impl Looper {
    pub(super) fn new(tracks: usize, rate: u32) -> Looper {
        Looper {
            sx: Stretch::new(tracks, rate),
            base: 0,
            input: vec![Vec::new(); tracks],
        }
    }

    /// The recording frame the next frame made plays (rounded down).
    pub(super) fn place(&self) -> u64 {
        self.base + self.sx.position() as u64
    }

    /// Afresh at recording frame `at` (where the files are), at the section's speed.
    pub(super) fn start(&mut self, s: Section, at: u64) {
        self.sx.set_speed(s.speed);
        self.sx.reset();
        self.base = at;
    }

    /// Up to `n` frames made into `out` (by track) from `off`, the stretcher given what
    /// it asks for from the files (silence past their end): how many.
    pub(super) fn pull(
        &mut self,
        session: &mut Session,
        inputs: usize,
        out: &mut [Vec<f32>],
        off: usize,
        n: usize,
    ) -> io::Result<usize> {
        let want = self.sx.wanted(n);
        let read = if want > 0 {
            session.read(want, inputs)?
        } else {
            None
        };
        match read {
            Some(b) => {
                for (i, (_, v)) in self.input.iter_mut().zip(b) {
                    *i = v;
                }
            }
            None => {
                for i in &mut self.input {
                    i.clear();
                    i.resize(want, 0.0);
                }
            }
        }
        let mut dst: Vec<&mut [f32]> = out.iter_mut().map(|o| &mut o[off..off + n]).collect();
        Ok(self.sx.process(&self.input, &mut dst[..]))
    }

    /// The section loop's next `len` frames, by track, and the recording frame the first
    /// plays. At the section's end it turns, sample-exact: on from its start, the sound
    /// that would have gone on faded out under it.
    pub(super) fn render(
        &mut self,
        s: Section,
        session: &mut Session,
        inputs: usize,
        len: usize,
        fade: &mut Fade,
    ) -> io::Result<(u64, Vec<Vec<f32>>)> {
        let mut out = vec![vec![0f32; len]; self.input.len()];
        let mut first = None;
        let mut off = 0;
        while off < len {
            let end = s.to.saturating_sub(self.base) as f64;
            let p = self.sx.position();
            if p >= end {
                self.turn(s, session, inputs, fade)?;
                continue;
            }
            first.get_or_insert(self.base + p as u64);
            // To the section's end at most: output frame `k` from here plays `p + k × speed`.
            let n = (((end - p) / self.sx.speed()).ceil() as usize).clamp(1, len - off);
            let got = self.pull(session, inputs, &mut out, off, n)?;
            if got == 0 {
                // (Not reached: it was given what it asked for.)
                break;
            }
            fade.mix(out.iter_mut(), off, got);
            off += got;
        }
        Ok((first.unwrap_or(s.from), out))
    }

    /// At the section's end: the next frames made (a crossfade's length) kept as the
    /// fade's other side, and the stretcher started again at the section's start.
    pub(super) fn turn(
        &mut self,
        s: Section,
        session: &mut Session,
        inputs: usize,
        fade: &mut Fade,
    ) -> io::Result<()> {
        let len = fade.len;
        let mut tail = vec![vec![0f32; len]; self.input.len()];
        let mut off = 0;
        while off < len {
            let got = self.pull(session, inputs, &mut tail, off, len - off)?;
            if got == 0 {
                break;
            }
            off += got;
        }
        // (A fade still under way goes on in it, as it would have been heard.)
        fade.mix(tail.iter_mut(), 0, off);
        fade.restart(tail);
        session.seek(s.from)?;
        self.start(s, s.from);
        Ok(())
    }
}

impl PlayState {
    /// The files failed: said, and nothing more is read until a locate or a play.
    fn failed(&mut self, e: &io::Error) {
        self.error = Some(e.to_string());
        self.ended = true;
    }
}

/// The recording in `dir` opened afresh in place of `session`, read through the same edit
/// list. Refused when its tracks are others than the ones it was loaded with (`order`).
fn open_again(session: &mut Session, dir: &Path, inputs: usize, order: &[usize]) -> io::Result<()> {
    let mut new = Session::open_now(dir)?;
    if new.order(inputs) != order || new.rate != session.rate {
        return Err(idn_common::err::invalid_data(
            "the recording has changed: load it again",
        ));
    }
    new.set_plan(session.plan.clone());
    *session = new;
    Ok(())
}

/// The soundcheck's reader: blocks read ahead into `st`'s queue, up to `ahead`; then (or
/// at the end) it sleeps until the desk takes a block, a transport command comes, or
/// `stop`. After an error it has ended: the next locate (a play asks for one) opens the
/// recording in `dir` again, as files opened before a disk went and came back may fail for
/// ever. Under a section loop the blocks are the stretcher's, every track on one
/// timeline; a change to the loop cuts what was read ahead a few blocks on, crossfaded.
#[allow(clippy::too_many_arguments)]
pub(super) fn read_ahead(
    mut session: Session,
    dir: &Path,
    st: &(Mutex<PlayState>, Condvar),
    stop: &AtomicBool,
    used: &Receiver<Block>,
    block: usize,
    inputs: usize,
    ahead: usize,
) {
    let (lock, cv) = st;
    // Back at the start for a loop, nothing read since: a second end there means nothing
    // to play (a recording with no frames), ended rather than going round again at once.
    let mut wrapped = false;
    // The desk input each of a block's tracks plays to, in its order.
    // (A track whose file comes later keeps its place: the order never changes.)
    let order = session.order(inputs);
    let tracks = order.len();
    let rate = session.rate;
    let keep = ((KEEP_SECS * f64::from(rate)) as usize)
        .div_ceil(block.max(1))
        .max(2);
    let mut fade = Fade::new(((FADE_SECS * f64::from(rate)) as usize).max(1));
    // The section loop played (none: the files as they are), the plan change last taken,
    // and the stretcher (made at the first section).
    let mut plan: Option<Section> = None;
    let mut seen = 0;
    let mut looper: Option<Looper> = None;
    // The edit list's change last taken.
    let mut edits = 0;
    // Its files failed: opened again at the next locate.
    let mut broken = false;
    // A recording being made: when it was last looked at, and the wait until the next look.
    let mut looked = Instant::now();
    // A place asked for past what is there: the files are taken there when they reach it.
    let mut seek_due: Option<u64> = None;
    let next_look = |looked: Instant| {
        LOOK_EVERY
            .saturating_sub(looked.elapsed())
            .max(Duration::from_millis(5))
    };
    loop {
        // The blocks the desk played, freed here (not on its clock thread).
        while used.try_recv().is_ok() {}
        // (Its files looked at with the lock let go: the clock takes it each block.)
        let look = session.looking() && looked.elapsed() >= LOOK_EVERY;
        if look {
            session.look();
            looked = Instant::now();
        }
        let mut g = lock.lock_ok();
        // (Checked under the lock: `Drop` sets it under the lock too, so its wakeup
        // isn't missed.)
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if look {
            g.frames = session.frames;
            g.whole = session.whole;
            g.following = session.following();
            g.missing = session.missing();
            if !g.following {
                // Finished: played on to its end as any recording (it waits no more).
                g.at_end = false;
            } else if g.ended && !broken {
                // It grows again after a pause: on from there.
                g.ended = false;
            }
        }
        if g.edits != edits {
            // The edit list changed: read through the new one from here on. What was
            // read ahead is made again as for a section loop's change (below).
            edits = g.edits;
            session.set_plan(g.edit.clone());
            g.frames = session.frames;
        }
        if let Some(to) = g.locate.take() {
            // The blocks dropped and the files' seeks (up to one per track) outside the
            // lock: the desk's clock takes it each block.
            let gone = std::mem::take(&mut g.queue);
            // The section loop as asked now (one the place is out of was let go).
            (plan, seen) = (g.section, g.plan);
            // (A place asked for is on the timeline as it is now.)
            g.moved.clear();
            let to = start_in(plan, to);
            g.read_at = to;
            g.ended = false;
            g.at_end = false;
            g.fresh = true;
            wrapped = false;
            fade.stop();
            drop(g);
            drop(gone);
            // (A place past what is there, of a copy still being fetched: waited at,
            // and the files taken there once they reach it.)
            seek_due = (to > session.frames).then_some(to);
            let r = if broken {
                open_again(&mut session, dir, inputs, &order).and_then(|()| session.seek(to))
            } else {
                session.seek(to)
            };
            if let Some(s) = plan {
                looper
                    .get_or_insert_with(|| Looper::new(tracks, rate))
                    .start(s, to);
            }
            let mut g = lock.lock_ok();
            broken = r.is_err();
            g.frames = session.frames;
            if let Err(e) = r {
                g.failed(&e);
            }
            // Checked again from the top: another locate, or `stop`, may have come.
            continue;
        }
        if g.plan != seen {
            // The section loop changed: what was read ahead dropped but for the next few
            // blocks (playing), and made again from there by the new plan, crossfaded.
            seen = g.plan;
            let kept = if g.playing {
                keep.min(g.queue.len())
            } else {
                0
            };
            let gone = g.queue.split_off(kept);
            // (Paused, all of it: the first block of the new plan is waited for.)
            g.fresh |= g.queue.is_empty();
            // (Nothing dropped: on from the last block read ahead, not from where the
            // stretcher got to with a block it was making meanwhile, which is not played.)
            let here = gone.front().map_or(g.read_at, |&(at, _)| at);
            // (An edit moved what plays there: the place goes with the sound.)
            let moved = std::mem::take(&mut g.moved);
            let here = moved_to(&moved, here);
            for (at, _) in g.queue.iter_mut() {
                *at = moved_to(&moved, *at);
            }
            g.played = moved_to(&moved, g.played);
            plan = g.section;
            let to = start_in(plan, here);
            g.read_at = to;
            g.ended = false;
            g.at_end = false;
            wrapped = false;
            let playing = g.playing;
            drop(g);
            // (Paused, nothing heard is cut: no fade.)
            if !playing {
                fade.stop();
            } else if !gone.is_empty() {
                fade.restart_from_blocks(tracks, &gone);
            }
            drop(gone);
            let r = session.seek(to);
            if let Some(s) = plan {
                looper
                    .get_or_insert_with(|| Looper::new(tracks, rate))
                    .start(s, to);
            }
            let mut g = lock.lock_ok();
            if let Err(e) = r {
                broken = true;
                g.failed(&e);
            }
            continue;
        }
        if g.queue.len() >= ahead || g.ended {
            // Woken by `next` taking a block, `transport` and `Drop`; the timeout only a
            // safety net (and, following, the next look).
            let wait = if session.looking() {
                next_look(looked)
            } else {
                Duration::from_secs(1)
            };
            let _ = cv.wait_timeout(g, wait);
            continue;
        }
        let at = g.read_at;
        if session.following() && plan.is_none() && at.saturating_add(block as u64) > session.frames
        {
            // At the end of what is there of a recording being made (§M.36): waiting for
            // more until the next look (whole blocks only, so every track has its sound),
            // neither ended nor round to the start.
            g.at_end = true;
            let _ = cv.wait_timeout(g, next_look(looked));
            continue;
        }
        drop(g);
        if let (Some(s), Some(l)) = (plan, looper.as_mut()) {
            let r = l.render(s, &mut session, inputs, block, &mut fade);
            let mut g = lock.lock_ok();
            // A locate or a change meanwhile: the stretcher starts afresh for it.
            if g.locate.is_some() || g.plan != seen {
                continue;
            }
            match r {
                Ok((pos, lanes)) => {
                    g.fresh = false;
                    g.queue
                        .push_back((pos, order.iter().copied().zip(lanes).collect()));
                    g.read_at = l.place();
                    g.error = None;
                }
                Err(e) => {
                    broken = true;
                    g.failed(&e);
                }
            }
            continue;
        }
        // (Waited at a place the files hadn't reached: they are taken there now.)
        if seek_due.take() == Some(at)
            && let Err(e) = session.seek(at)
        {
            broken = true;
            lock.lock_ok().failed(&e);
            continue;
        }
        let mut r = session.read(block, inputs);
        if let Ok(Some(b)) = &mut r {
            // (Just after a section loop was let go: the sound it played faded out.)
            fade.mix(b.iter_mut().map(|(_, v)| v), 0, block);
        }
        let mut g = lock.lock_ok();
        // A locate meanwhile: this block is from before it.
        if g.locate.is_some() || g.read_at != at || g.plan != seen {
            continue;
        }
        match r {
            Ok(Some(b)) => {
                wrapped = false;
                g.at_end = false;
                g.fresh = false;
                g.queue.push_back((at, b));
                g.read_at = at + block as u64;
                g.error = None;
            }
            Ok(None) if g.looped && !wrapped => {
                // Round to the start, what is read ahead kept: a locate cleared it, the
                // last ~2 s never played and an underrun at each round. The seeks outside
                // the lock, as for a locate.
                drop(g);
                let r = session.seek(0);
                let mut g = lock.lock_ok();
                if g.locate.is_some() || g.read_at != at || g.plan != seen {
                    continue;
                }
                match r {
                    Ok(()) => {
                        g.read_at = 0;
                        wrapped = true;
                        // Loop turned off during the seek: the files are at the start
                        // now, so end here with the position to match; turning it on
                        // again goes on from there.
                        if !g.looped {
                            g.ended = true;
                        }
                    }
                    Err(e) => {
                        broken = true;
                        g.failed(&e);
                    }
                }
            }
            Ok(None) => g.ended = true,
            Err(e) => {
                broken = true;
                g.failed(&e);
            }
        }
    }
}
