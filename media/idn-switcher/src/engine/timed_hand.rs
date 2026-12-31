//! What the sound thread made handed on ([`super::timed_program`]): the program's sound to its
//! output, and each sound beside it to whom it is for (the monitor, the preview output, a
//! mix's, an input's own recording, a sound-track recording). On a thread of its own, which
//! may wait for the locks those take: the sound thread goes on meanwhile.

use super::timed_clock::Moment;
use super::timed_program::NAP_NS;
use super::timed_sides::{PROGRAM, SideOut, Together, Who};
use super::timed_sound::Given;
use super::*;
use idn_open_protocol::api::{AudioOptions, Samples};
use idn_sound::ring::Reader;
use idn_sound::time::{Account, Ns, samples_up, start_of};
use std::sync::mpsc::RecvTimeoutError;

/// The sender: hands on what the sound thread made until the switcher stops.
pub(super) fn send_sound(sh: &Shared, t: &Timed) {
    // (What the outputs get late is late for everyone who hears it.)
    idn_common::rt::sound_thread(idn_common::rt::Ask::MayWait);
    let given = t.given_rx.lock_ok();
    let at_once = samples_up(t.settings.hand_on_ns, t.rate).max(1) as usize;
    let mut have: Option<Given> = None;
    let mut tracks = BTreeMap::new();
    while !sh.stop.load(Ordering::Relaxed) {
        let (id, next) = match given.recv_timeout(Duration::from_millis(100)) {
            Ok(g) => g,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if id != PROGRAM {
            // (Joined already.)
            hand_side(sh, t, id, &next, &mut tracks);
            continue;
        }
        if !have.as_mut().is_some_and(|h| h.join(&next))
            && let Some(before) = have.replace(next)
        {
            // (The numbering began anew.)
            hand_program(sh, t, &before);
        }
        if let Some(ready) = have.take_if(|h| h.len >= at_once) {
            hand_program(sh, t, &ready);
        }
    }
}

/// Both sides of a stretch.
fn read(sound: &[Reader; 2], g: &Given) -> Vec<Vec<f32>> {
    let side = |side: &Reader| {
        let mut x = vec![0f32; g.len];
        side.read(g.account.first, &mut x);
        x
    };
    sound.iter().map(side).collect()
}

/// How long ago the moment of an account's first sample was, 100 ns, at `now` on the mixes'
/// timeline. By its numbers: what stages have added is no part of where it lies.
fn age_of(account: &Account, now: Ns) -> i64 {
    ((now - start_of(account.first, account.rate)) / 100) as i64
}

/// An account of the mixes' as whoever is outside gets it (its numbers by the machine's
/// clock), and the stamps (timecode, timestamp) of its first sample: those of its moment on
/// the outputs' own clocks, as the program's pictures have them.
fn outside(sh: &Shared, t: &Timed, account: &Account) -> (Account, (i64, i64)) {
    let mut out = (*account, (0, 0));
    // The clocks read at one moment: again when this thread was put aside in between.
    for _ in 0..3 {
        let before = idn_open_protocol::ptp::mono_ns();
        let at: Moment = t.clock.at(before);
        let age = age_of(account, at.now);
        let timestamp = idn_open_protocol::api::timestamp_now();
        let stamps = (sh.outs.program_out.timecode_now() - age, timestamp - age);
        out = (at.outer(*account), stamps);
        if idn_open_protocol::ptp::mono_ns() - before < NAP_NS {
            break;
        }
    }
    out
}

/// Counts a stretch that begins to be handed on late: what was made is there when its account
/// says.
fn note_late(t: &Timed, g: &Given) {
    let late = t.clock.now().now - g.account.earliest();
    t.sent_late.note(late, t.settings.send_late_ns);
}

/// Sound with the numbers and stamps of its first sample.
fn options(account: Account, (timecode, timestamp): (i64, i64)) -> AudioOptions {
    AudioOptions {
        timecode: Some(timecode),
        timestamp: Some(timestamp),
        account: Some(account),
        ..Default::default()
    }
}

/// A stretch of the program's sound to its output.
fn hand_program(sh: &Shared, t: &Timed, g: &Given) {
    note_late(t, g);
    let sound = Samples::share(read(&t.program, g));
    let (account, at) = outside(sh, t, &g.account);
    let block = AudioBlock::shared(g.account.rate, sound.clone());
    let _ = sh.outs.program_out.send_audio(block, options(account, at));
    sh.monitor.monitor_out.lock_ok().stream.add(&sound);
}

/// A stretch of the mix `id`'s to whom it is for; `tracks`: the sound-track recordings'
/// brought together.
fn hand_side(sh: &Shared, t: &Timed, id: u64, g: &Given, tracks: &mut BTreeMap<u64, Together>) {
    let side = t.sides.lock_ok().iter().find(|s| s.id == id).cloned();
    // (Let go meanwhile.)
    let Some(side) = side else {
        return;
    };
    note_late(t, g);
    if let Who::Track { rec, n, of } = side.who {
        return hand_track(sh, t, (rec, n, of), g, tracks);
    }
    let sound = read(&side.sound, g);
    let (account, at) = outside(sh, t, &g.account);
    let send = |o: &Output, sound| {
        let _ = o.send_audio(AudioBlock::new(account.rate, sound), options(account, at));
    };
    match side.who {
        Who::Monitor => hand_monitor(sh, sound, account, at.1),
        Who::Preview => {
            if let Some(po) = &sh.outs.preview_out {
                send(po, sound);
            }
        }
        Who::Mix(mix) => {
            let out = sh.outs.mix_outs.lock_ok().get(&mix).cloned();
            if let Some(o) = out {
                send(&o, sound);
            }
        }
        Who::Iso(input) => {
            let slot = sh.inputs.lock_ok().get(&input).cloned();
            if let Some(slot) = slot {
                iso_stretch(&slot, &sound, account, at);
            }
        }
        Who::Track { .. } => {}
    }
}

/// More of track `n` of the recording `rec`, which has `of`: what all of them have goes to
/// it, as one block with one account.
fn hand_track(
    sh: &Shared,
    t: &Timed,
    (rec, n, of): (u64, usize, usize),
    g: &Given,
    tracks: &mut BTreeMap<u64, Together>,
) {
    let mut parts: Vec<(usize, Arc<SideOut>)> = Vec::with_capacity(of);
    {
        let sides = t.sides.lock_ok();
        let of_rec = |s: &Arc<SideOut>, r: u64| match s.who {
            Who::Track { rec, n, .. } if rec == r => Some(n),
            _ => None,
        };
        if !tracks.contains_key(&rec) {
            // (Those that have ended.)
            tracks.retain(|&r, _| sides.iter().any(|s| of_rec(s, r).is_some()));
        }
        parts.extend(
            sides
                .iter()
                .filter_map(|s| Some((of_rec(s, rec)?, s.clone()))),
        );
    }
    parts.sort_by_key(|p| p.0);
    // (Kept no longer than their rings have it.)
    let most = samples_up(t.settings.side_kept_ns / 2, t.rate) as usize;
    let together = tracks.entry(rec).or_insert_with(|| Together::new(of, most));
    together.add(n, *g);
    if parts.len() != of {
        return;
    }
    let Some(ready) = together.ready() else {
        return;
    };
    let sound = parts.iter().flat_map(|(_, s)| read(&s.sound, &ready));
    let sound = sound.collect();
    let (account, at) = outside(sh, t, &ready.account);
    let mut regs = sh.sound.tracks.lock_ok();
    if let Some(reg) = regs.iter_mut().find(|r| r.id == rec) {
        reg.send(sound, sh.cfg.fps, at, account);
    }
}

/// A stretch of the monitor's (§S.24): to its meter, its sound card, its network output and
/// those listening.
fn hand_monitor(sh: &Shared, sound: Vec<Vec<f32>>, account: Account, timestamp: i64) {
    // (The card plays it by its numbers, on its own time.)
    #[cfg(feature = "card")]
    if let Some(card) = sh.monitor.monitor_card.lock_ok().as_ref() {
        card.play(&account, &sound);
    }
    let sound = Samples::share(sound);
    if sh.monitor.monitor_net.receivers() > 0 {
        let options = AudioOptions {
            timestamp: Some(timestamp),
            account: Some(account),
            ..Default::default()
        };
        let block = AudioBlock::shared(account.rate, sound.clone());
        let _ = sh.monitor.monitor_net.send_audio(block, options);
    }
    let mut out = sh.monitor.monitor_out.lock_ok();
    out.monitor.add(&sound);
    if out.listened.is_some_and(|t| t.elapsed() < LISTEN_KEEP) {
        let n = sound.iter().map(|c| c.len()).min().unwrap_or(0);
        for i in 0..n {
            for c in &sound {
                out.ring.push_back(idn_common::pcm::to_i16(c[i]));
            }
        }
        let extra = out.ring.len().saturating_sub(listen_ring(sh.rate()) * 2);
        out.ring.drain(..extra);
        out.end += n as u64;
        sh.monitor.monitor_ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::super::timed_clock::INNER;
    use super::*;
    use idn_sound::ring::ring;

    const RATE: u32 = 48_000;

    /// A block is stamped with the moment its number names, whenever it is handed on and
    /// whatever the stages before have added.
    #[test]
    fn a_stamp_is_the_numbers_moment() {
        let first = 48_000 * 1_000;
        let moment = start_of(first, RATE);
        for (after_ms, added_ns) in [(5, 0), (5, 9_000_000), (700, 6_000_000)] {
            let account = Account::taken(first, RATE, INNER).after(added_ns);
            let now = moment + after_ms * 1_000_000;
            assert_eq!(age_of(&account, now), after_ms as i64 * 10_000);
        }
    }

    /// What is read of a mix is the stretch its account names, both sides.
    #[test]
    fn a_stretch_is_read_by_its_numbers() {
        let ((mut left, l), (mut right, r)) = (ring(1_024), ring(1_024));
        let ramp: Vec<f32> = (0..512).map(|n| n as f32).collect();
        let down: Vec<f32> = ramp.iter().map(|x| -x).collect();
        left.write(10_000, &ramp);
        right.write(10_000, &down);
        let g = Given {
            account: Account::taken(10_100, RATE, INNER),
            len: 3,
        };
        let want = [vec![100.0, 101.0, 102.0], vec![-100.0, -101.0, -102.0]];
        assert_eq!(read(&[l, r], &g), want);
    }
}
