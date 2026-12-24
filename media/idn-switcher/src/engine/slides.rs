//! Slideshows.

use super::*;

/// Fitted slides a slideshow keeps, at most (bytes of samples): about 30 at 1080p, 7 at
/// 2160p.
const SLIDE_CACHE_BYTES: usize = 128 << 20;

/// A slideshow input's worker: shows the picture at its place, read ahead of time, cut or
/// cross-faded; moves on by itself while playing. A picture that can't be read leaves the
/// last one showing, its error in the state.
pub(super) fn slideshow_worker(
    slot: &Arc<Slot>,
    shared: &std::sync::Weak<Shared>,
    ctl: &SlideCtl,
    show: &Slideshow,
) {
    let Some((w, h, period)) = shared.upgrade().map(|sh| {
        let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
        (
            sh.cfg.width,
            sh.cfg.height,
            Duration::from_nanos(1_000_000_000 * den / num),
        )
    }) else {
        return;
    };
    // Slides already read and fitted to the program, the most recently shown last, up
    // to SLIDE_CACHE_BYTES: a slideshow going round again (or back) decodes and scales
    // nothing again. (Each file was decoded at full size and fitted at every change.)
    // Kept by the slide's place in the list; a new list or program size is a new worker.
    let kept: std::cell::RefCell<Vec<(usize, Arc<Frame>)>> = Default::default();
    let load = |place: usize, order: &[usize]| -> Result<Arc<Frame>, String> {
        let n = order[place];
        {
            let mut k = kept.borrow_mut();
            if let Some(at) = k.iter().position(|(i, _)| *i == n) {
                let e = k.remove(at);
                let f = e.1.clone();
                k.push(e);
                return Ok(f);
            }
        }
        let path = &show.pictures[n];
        let loader = shared
            .upgrade()
            .and_then(|sh| sh.media.loader.lock_ok().clone())
            .ok_or("no picture loader")?;
        let f = loader(path).map_err(|e| format!("{path}: {e}"))?;
        let f = Arc::new(f.fitted(w, h));
        let mut k = kept.borrow_mut();
        k.push((n, f.clone()));
        let bytes = |f: &Frame| {
            f.y().len() + f.cb().len() + f.cr().len() + f.a.as_ref().map_or(0, Vec::len)
        };
        let mut total: usize = k.iter().map(|(_, f)| bytes(f)).sum();
        while total > SLIDE_CACHE_BYTES && k.len() > 1 {
            total -= bytes(&k.remove(0).1);
        }
        Ok(f)
    };
    let set = |f: Arc<Frame>| store(slot, f, None);
    let bump_state = || {
        if let Some(sh) = shared.upgrade() {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
    };
    let every = Duration::from_secs_f32(show.every);
    let fade_frames = (show.fade as f64 / period.as_secs_f64()).round() as u32;
    let (mut shown, mut current): (Option<usize>, Option<Arc<Frame>>) = (None, None);
    let mut ahead: Option<(usize, Arc<Frame>)> = None;
    let mut since = Instant::now();
    while !slot.link.stop.load(Ordering::Relaxed) {
        let (place, order) = {
            let r = ctl.run.lock_ok();
            (r.index, r.order.clone())
        };
        if shown != Some(place) {
            let next = match ahead.take() {
                Some((p, f)) if p == place => Ok(f),
                _ => load(place, &order),
            };
            match next {
                Ok(next) => {
                    if let Some(cur) = current.as_ref().filter(|_| fade_frames > 1) {
                        for k in 1..fade_frames {
                            if slot.link.stop.load(Ordering::Relaxed) {
                                return;
                            }
                            let t0 = Instant::now();
                            set(Arc::new(mix_frames(cur, &next, k * 256 / fade_frames)));
                            std::thread::sleep(period.saturating_sub(t0.elapsed()));
                        }
                    }
                    set(next.clone());
                    current = Some(next);
                    ctl.run.lock_ok().error = None;
                    if !slot.status.connected.swap(true, Ordering::Relaxed) {
                        slot.status.running.store(true, Ordering::Relaxed);
                    }
                }
                Err(e) => ctl.run.lock_ok().error = Some(e),
            }
            shown = Some(place);
            since = Instant::now();
            bump_state();
            // The next picture read now, ready to show at once.
            if order.len() > 1 {
                let p = (place + 1) % order.len();
                ahead = load(p, &order).ok().map(|f| (p, f));
            }
            continue;
        }
        let r = ctl.run.lock_ok();
        let turns = turns_itself(&r, show);
        let wait = turn_wait(turns, every, since.elapsed());
        let (mut r, _) = ctl
            .wake
            .wait_timeout(r, wait)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if r.index != place || !turns_itself(&r, show) || since.elapsed() < every {
            continue;
        }
        if r.index + 1 < r.order.len() {
            r.index += 1;
        } else if show.looped {
            r.index = 0;
            if show.shuffle {
                r.order = slide_order(r.order.len(), true, slot.id as u64);
                ahead = None;
            }
        } else {
            // The end: stays on the last picture, and says so.
            r.playing = false;
            r.ended = true;
            drop(r);
            bump_state();
            if let Some(sh) = shared.upgrade() {
                run_event(&sh, &TriggerEvent::SlideshowEnd(slot.id));
            }
        }
    }
}

/// Whether a slideshow moves on by itself now: playing, and with another picture to go to or
/// an end to reach (one picture going round stays as it is: its time, once over, would be
/// over at every look).
fn turns_itself(r: &SlideRun, show: &Slideshow) -> bool {
    r.playing && show.every > 0.0 && !(show.looped && r.order.len() < 2)
}

/// How long to wait before the next look at a slideshow whose picture has shown for `shown`
/// of its `every`.
fn turn_wait(turns: bool, every: Duration, shown: Duration) -> Duration {
    let look = Duration::from_millis(250);
    if turns {
        every.saturating_sub(shown).min(look)
    } else {
        look
    }
}

/// Moves slideshow `id` on (its worker shows the change).
pub(super) fn slide(sh: &Shared, id: u32, action: SlideAction) -> Result<(), String> {
    let ctl = sh
        .media
        .slides
        .lock_ok()
        .get(&id)
        .cloned()
        .ok_or_else(|| format!("input {id} is not a slideshow"))?;
    let mut r = ctl.run.lock_ok();
    let n = r.order.len();
    match action {
        SlideAction::Next => r.index = (r.index + 1) % n.max(1),
        SlideAction::Previous => r.index = (r.index + n.max(1) - 1) % n.max(1),
        SlideAction::Goto(i) => {
            // By its place in the list, wherever a shuffle put it.
            r.index = r
                .order
                .iter()
                .position(|&p| p == i)
                .ok_or_else(|| format!("goto: 0 to {}", n.saturating_sub(1)))?
        }
        SlideAction::Play => r.playing = true,
        SlideAction::Pause => r.playing = false,
    }
    r.ended = false;
    drop(r);
    ctl.wake.notify_all();
    Ok(())
}

/// The order a slideshow's `n` pictures show in: as listed, or shuffled (from `seed` and
/// the time).
pub(super) fn slide_order(n: usize, shuffle: bool, seed: u64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    if shuffle {
        let mut x = seed ^ idn_common::epoch::now().as_nanos() as u64 | 1;
        for i in (1..n).rev() {
            // xorshift64
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            order.swap(i, (x % (i as u64 + 1)) as usize);
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A looped slideshow of one picture has nowhere to go: once its time was over, its
    /// worker looked again without a wait for as long as it was there.
    #[test]
    fn one_picture_going_round_is_not_looked_at_without_a_wait() {
        let every = Duration::from_secs(1);
        let wait = |pictures: usize, looped: bool| {
            let show = Slideshow {
                pictures: vec!["a.png".into(); pictures],
                every: 1.0,
                fade: 0.0,
                looped,
                shuffle: false,
            };
            let run = SlideRun {
                order: (0..pictures).collect(),
                playing: true,
                ..Default::default()
            };
            turn_wait(turns_itself(&run, &show), every, every * 2)
        };
        assert_eq!(wait(1, true), Duration::from_millis(250));
        // Another picture to go to, or an end to reach: at once.
        assert_eq!(wait(2, true), Duration::ZERO);
        assert_eq!(wait(1, false), Duration::ZERO);
    }
}
