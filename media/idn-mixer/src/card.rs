//! A sound card on the desk directly (spec/extensions/idn-mixer.md §M.6), without the
//! routing matrix: its inputs on channels of the desk, the desk's outputs on its outputs.
//! Both are drift-corrected to this machine's clock by `idn-audio`.

use idn_audio::{Capture, CaptureConfig, Lane, Playback, PlaybackConfig};
use idn_common::sync::{BoostMutex, LockOk as _};
use idn_open_protocol::audio::{LaneConfig, Mixer};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A card's input on the desk.
#[derive(Debug, Clone, Default)]
pub struct CardIn {
    /// The device ([`idn_audio::devices`]); `None`: the default capture device.
    pub device: Option<String>,
    /// How many of its inputs (default: all it opens with).
    pub channels: Option<u16>,
    /// The desk channel its first input arrives on (from 0).
    pub first: usize,
}

/// The desk's outputs on a card: output 1 (main L) on its first channel, and on in
/// order as far as it has channels (a stereo card plays the main mix).
#[derive(Debug, Clone, Default)]
pub struct CardOut {
    /// `None`: the default playback device.
    pub device: Option<String>,
}

/// A card's clock as the desk reads it (roadmap R.26): frames the card took or gave, when
/// (`idn_open_protocol::ptp::mono_ns`), and its nominal rate. `None` before it ran.
pub type CardTime = idn_open_protocol::audio::pace::ClockRef;

/// What the desk's outputs play on: the output card's lane while it is open (`None` while
/// it is not), changed when the card is opened again. (The desk's output thread, real-time,
/// takes it every block: a holder is lent its priority.)
pub type CardOutLane = Arc<BoostMutex<Option<Arc<Lane>>>>;

/// The cards, running on a thread of their own (some audio systems tie a device's stream
/// to the thread that opened it); stopped when dropped.
pub struct Cards {
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
    /// The card the desk follows: its output when it has one (the desk's sound goes
    /// there), else its input, read without drift correction.
    pub time: Option<CardTime>,
    status: Arc<Mutex<Value>>,
}

/// Frames counted as an input card delivers them, and when (one pair under a lock: two
/// atomics could be read as a new time with the old count, a block off in the clock's
/// fit; set once a period, read every 100 ms, it is never contended).
#[derive(Default)]
struct Counted(BoostMutex<(u64, i64)>);

/// Keeps one card open, the input and the output alike: opened again
/// when lost (unplugged, its driver ended the stream) or when it couldn't be opened at
/// all (a USB card slow to appear at boot), after [`idn_audio::reopen`]'s wait and
/// backing off; the old one closed first (a driver may take one at a time).
/// `lost_moved`: whether the open one is lost, and whether it moved any sound yet;
/// `open`: opens it. True when it was opened just now.
fn keep_open<T>(
    r: &mut std::io::Result<T>,
    again: &mut idn_audio::reopen::Reopen,
    what: &str,
    lost_moved: impl Fn(&T) -> (bool, bool),
    open: impl FnOnce() -> std::io::Result<T>,
) -> bool {
    if !again.keep(r, lost_moved, open) {
        return false;
    }
    let line = match r {
        Ok(_) => format!("mixer: sound card {what} opened again"),
        Err(e) => format!("mixer: sound card {what}: {e} (tried again later)"),
    };
    if again.say(&line) {
        idn_open_protocol::log::log(&line);
    }
    r.is_ok()
}

/// What the status says once the cards' thread ended on an error of its own.
const CARDS_ENDED: &str = "the sound card's part of the desk ended on an error (the crash \
                           report has it): start the desk again";

impl Cards {
    /// Opens the cards asked for, at the desk's `rate` (Hz); one that can't be opened says
    /// why in [`Cards::status`] and is tried again. The desk's outputs play on what
    /// `out_lane` holds: the output card's lane, set here as the card opens (again).
    pub fn start(
        input: Option<CardIn>,
        output: Option<CardOut>,
        desk_in: Arc<Mixer>,
        out_lane: CardOutLane,
        latency_ms: u32,
        block: usize,
        rate: u32,
    ) -> Cards {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(json!({})));
        let counted = Arc::new(Counted::default());
        // The output card's device, while it is open: its clock (read by the desk's).
        let out_clock: Arc<BoostMutex<Option<Arc<Mixer>>>> = Arc::default();
        let time: Option<CardTime> = if output.is_some() {
            // The output card while it is open (opened again: its count starts afresh,
            // which the clock's fit takes as a new start). Before it ever opened, the
            // input card's count; after, nothing while it is away (a count from another
            // card would read as a jump).
            let (clock, c, has_input) = (out_clock.clone(), counted.clone(), input.is_some());
            let seen = AtomicBool::new(false);
            Some(Arc::new(move || {
                if let Some(m) = clock.lock_ok().as_ref() {
                    seen.store(true, Ordering::Relaxed);
                    return m.clock();
                }
                if !has_input || seen.load(Ordering::Relaxed) {
                    return None;
                }
                let (frames, at) = *c.0.lock_ok();
                (at != 0).then_some((frames, at, rate))
            }))
        } else if input.is_some() {
            let c = counted.clone();
            Some(Arc::new(move || {
                let (frames, at) = *c.0.lock_ok();
                (at != 0).then_some((frames, at, rate))
            }))
        } else {
            None
        };
        let (tx, rx) = channel::<()>();
        let thread = {
            let (stop, status) = (stop.clone(), status.clone());
            std::thread::Builder::new()
                .name("idn-mixer-cards".into())
                .spawn(move || {
                    let (said, was_out, was_clock) =
                        (status.clone(), out_lane.clone(), out_clock.clone());
                    let run = std::panic::AssertUnwindSafe(move || {
                    let lane_cfg = LaneConfig { latency_ms, max_correction_ppm: 1000.0, ..Default::default() };
                    let counting = counted.clone();
                    // (Its lane's state in the status too: what the card's sound waits in.)
                    let mut in_lane: Option<Arc<idn_open_protocol::audio::Lane>> = None;
                    // The capture, opened (and again when lost: the lane and the count go on).
                    let open_capture = |c: &CardIn, lane: Arc<idn_open_protocol::audio::Lane>, counting: Arc<Counted>| {
                        let first = c.first;
                        let cfg = CaptureConfig {
                            device: c.device.clone(),
                            channels: c.channels,
                            sample_rate: rate,
                            // The card's period the desk's block (128 frames
                            // whatever the block), each handed on as it comes.
                            block_ms: 0,
                            device_buffer: Some(block as u32),
                            // None here: the lane it feeds corrects the drift (to the
                            // desk's clock), once; the capture then passes its samples
                            // through at the desk's rate (no filter, no delay).
                            max_correction_ppm: 0.0,
                            ..Default::default()
                        };
                        let mut map = Vec::new();
                        Capture::start(&cfg, move |block, _timecode, _age| {
                            let n = block.channels.first().map_or(0, |c| c.len()) as u64;
                            {
                                let mut c = counting.0.lock_ok();
                                c.0 += n;
                                c.1 = idn_open_protocol::ptp::mono_ns();
                            }
                            if map.len() != block.channels.len() {
                                map = (0..block.channels.len()).map(|k| (k, (first + k) as u16)).collect();
                            }
                            lane.push(block.sample_rate, &block.channels, &map);
                        })
                    };
                    let mut capture = input.map(|c| {
                        let lane = Arc::new(desk_in.lane(&lane_cfg));
                        in_lane = Some(lane.clone());
                        let r = open_capture(&c, lane, counting.clone());
                        (c, r)
                    });
                    // The playback, opened (and again): at the desk's rate where the card
                    // offers it (then nothing is converted) and with the desk's block as
                    // its buffer, as the input; its lane and clock
                    // handed to the desk.
                    let open_playback = |o: &CardOut| -> std::io::Result<(Playback, Arc<Lane>)> {
                        let p = Playback::start(&PlaybackConfig {
                            device: o.device.clone(),
                            latency_ms,
                            max_correction_ppm: 1000.0,
                            device_buffer: Some(block as u32),
                            sample_rate: Some(rate),
                            channels: None,
                        })?;
                        let lane = Arc::new(p.lane());
                        *out_lane.lock_ok() = Some(lane.clone());
                        *out_clock.lock_ok() = Some(p.lanes().mixer());
                        Ok((p, lane))
                    };
                    let mut playback = output.map(|o| {
                        let r = open_playback(&o);
                        (o, r)
                    });
                    // Their tries when lost or not open (idn_audio::reopen: a start grace,
                    // backing off).
                    let mut again_in = idn_audio::reopen::Reopen::default();
                    let mut again_out = idn_audio::reopen::Reopen::default();
                    let _ = tx.send(());
                    let mut first = true;
                    while !stop.load(Ordering::Relaxed) {
                        // The input card lost or not open: opened again on the same lane
                        // (it stayed silent for good).
                        if let (Some((c, r)), Some(lane)) = (&mut capture, &in_lane) {
                            keep_open(
                                r,
                                &mut again_in,
                                "input",
                                |cap: &Capture| {
                                    (cap.status().state == idn_audio::DeviceState::Lost, cap.stats().frames_in > 0)
                                },
                                || {
                                    // Its count from 0: the desk measures the card afresh
                                    // (a count going on past a gap read as a wild rate
                                    // for 30 s).
                                    *counting.0.lock_ok() = (0, 0);
                                    open_capture(c, lane.clone(), counting.clone())
                                },
                            );
                        }
                        // The output card the same (one that didn't open at
                        // the start was never tried again; one that ended started the
                        // whole desk again): the desk's outputs and clock move to the new
                        // one. Nothing plays on it while it is closed.
                        if let Some((o, r)) = &mut playback {
                            keep_open(
                                r,
                                &mut again_out,
                                "output",
                                |(p, _): &(Playback, Arc<Lane>)| {
                                    let lost = p.status().state == idn_audio::DeviceState::Lost;
                                    (lost, p.lanes().clock().is_some_and(|c| c.0 > 0))
                                },
                                || {
                                    *out_lane.lock_ok() = None;
                                    *out_clock.lock_ok() = None;
                                    open_playback(o)
                                },
                            );
                        }
                        let mut st = json!({});
                        if let Some((c, r)) = &capture {
                            st["input"] = match r {
                                Ok(cap) => {
                                    let s = cap.stats();
                                    let l = in_lane.as_ref().map(|l| l.stats());
                                    // Lost: said as an error (the failure watch's card_lost).
                                    let cs = cap.status();
                                    // A standing problem the same (a device with no clock,
                                    // faster than its rate, paced by the capture).
                                    let lost = (cs.state == idn_audio::DeviceState::Lost)
                                        .then_some(cs.text)
                                        .or_else(|| s.problem.clone());
                                    let mut v = json!({"device": s.device, "channels": s.channels, "first_channel": c.first + 1, "error": lost,
                                           "device_rate": s.device_rate, "correction_ppm": s.correction_ppm,
                                           "errors": s.errors, "resyncs": s.resyncs,
                                           "fill_ms": l.as_ref().map(|l| l.fill_ms), "target_ms": l.as_ref().map(|l| l.target_ms),
                                           "underruns": l.as_ref().map(|l| l.underruns), "dropped_ms": l.as_ref().map(|l| l.dropped_ms),
                                           "lane_correction_ppm": l.as_ref().map(|l| l.correction_ppm),
                                           "through": l.as_ref().map(|l| l.through), "through_fixed_ms": l.as_ref().map(|l| l.through_fixed_ms),
                                           "calm_drift_ppm": l.as_ref().map(|l| l.calm_drift_ppm),
                                           "through_ended": l.as_ref().map(|l| l.through_ended),
                                           "lock": l.as_ref().map(|l| l.lock_state().json())});
                                    // (Set apart: this json! is long already.)
                                    v["cost"] = json!(l.as_ref().map(|l| l.cost.json()));
                                    v["held_silent"] = json!(l.as_ref().map(|l| l.held_silent));
                                    v
                                }
                                Err(e) => json!({"device": c.device, "error": e.to_string()}),
                            };
                        }
                        if let Some((o, r)) = &playback {
                            st["output"] = match r {
                                Ok((p, lane)) => {
                                    let s = lane.stats();
                                    // Lost: said as an error (the failure watch's card_lost).
                                    let ps = p.status();
                                    let lost = ps.state == idn_audio::DeviceState::Lost;
                                    let mut v = json!({"device": s.device, "channels": p.device_channels(), "underruns": s.underruns,
                                           "error": lost.then_some(ps.text),
                                           "device_errors": s.errors, "fill_ms": s.fill_ms, "margin_ms": s.margin_ms,
                                           "correction_ppm": s.correction_ppm, "dropped_ms": s.dropped_ms,
                                           "through": s.through, "through_fixed_ms": s.through_fixed_ms,
                                           "calm_drift_ppm": s.calm_drift_ppm, "through_ended": s.through_ended,
                                           "lock": s.lock_state().json()});
                                    v["cost"] = s.cost.json();
                                    v["held_silent"] = json!(s.held_silent);
                                    v
                                }
                                Err(e) => json!({"device": o.device, "error": e.to_string()}),
                            };
                        }
                        if first {
                            for (k, v) in st.as_object().into_iter().flatten() {
                                if let Some(e) = v["error"].as_str() {
                                    idn_open_protocol::log::log(&format!("mixer: sound card {k}: {e}"));
                                }
                            }
                            first = false;
                        }
                        *status.lock_ok() = st;
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    // Nothing goes to a card that is closing.
                    *out_lane.lock_ok() = None;
                    *out_clock.lock_ok() = None;
                    });
                    // (A panic ended the thread alone: the status went on saying what it
                    // last said, that the cards play.)
                    if std::panic::catch_unwind(run).is_err() {
                        *was_out.lock_ok() = None;
                        *was_clock.lock_ok() = None;
                        let mut st = said.lock_ok();
                        for part in ["input", "output"] {
                            if st[part].is_object() {
                                st[part]["error"] = json!(CARDS_ENDED);
                            }
                        }
                    }
                })
                .expect("a thread")
        };
        let _ = rx.recv();
        Cards {
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
            time,
            status,
        }
    }

    /// The cards' state: devices, drift correction, errors.
    pub fn status(&self) -> Value {
        self.status.lock_ok().clone()
    }

    /// Where [`Cards::status`] is kept (updated twice a second), for a watch that
    /// outlives the borrow (the desk's failure watch, §M.27).
    pub fn status_cell(&self) -> Arc<Mutex<Value>> {
        self.status.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A card that can't be opened at the start is tried again, as a lost one is (code
    /// review: the output card was tried once and never again); a card that runs is left.
    #[test]
    fn a_card_that_did_not_open_is_tried_again() {
        let mut again = idn_audio::reopen::Reopen::default();
        let mut r: std::io::Result<u32> = Err(std::io::Error::other("not there yet"));
        let tries = std::cell::Cell::new(0);
        let open = || {
            tries.set(tries.get() + 1);
            Ok(7)
        };
        // Not at once (it was just tried), but once it has been away LOST_FOR.
        assert!(!keep_open(
            &mut r,
            &mut again,
            "output",
            |_| (false, true),
            open
        ));
        std::thread::sleep(idn_audio::reopen::LOST_FOR + Duration::from_millis(50));
        assert!(keep_open(
            &mut r,
            &mut again,
            "output",
            |_| (false, true),
            open
        ));
        assert_eq!((tries.get(), r.as_ref().ok()), (1, Some(&7)));
        // Open and running: never opened again.
        assert!(!keep_open(
            &mut r,
            &mut again,
            "output",
            |_| (false, true),
            open
        ));
        assert_eq!(tries.get(), 1);
    }
}
