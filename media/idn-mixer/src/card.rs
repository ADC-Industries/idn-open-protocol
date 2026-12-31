//! A sound card on the desk directly (spec/extensions/idn-mixer.md §M.6), without the
//! routing matrix: its inputs on channels of the desk, the desk's outputs on its outputs.
//! Both go by the numbers of their samples, on the desk's timeline
//! ([`idn_audio::timed_desk`]): each block of the desk runs as the input card's sound for it
//! arrives.

use idn_audio::timed_desk::DeskCards;
use idn_audio::{Capture, CaptureConfig, DeviceState, Playback, PlaybackConfig};
use idn_common::sync::LockOk as _;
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

/// The desk a card is opened for: its block (samples) and its rate (Hz).
#[derive(Debug, Clone, Copy)]
pub struct Sizes {
    pub block: usize,
    pub rate: u32,
}

/// The cards, running on a thread of their own (some audio systems tie a device's stream
/// to the thread that opened it); stopped when dropped.
pub struct Cards {
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
    status: Arc<Mutex<Value>>,
}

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
    /// Opens the cards asked for, for a desk of these `sizes`; one that can't be opened says
    /// why in [`Cards::status`] and is tried again. Their sound goes to and from the desk
    /// through `desk`.
    pub fn start(
        input: Option<CardIn>,
        output: Option<CardOut>,
        sizes: Sizes,
        desk: DeskCards,
    ) -> Cards {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(json!({})));
        let (tx, rx) = channel::<()>();
        let thread = {
            let (stop, status) = (stop.clone(), status.clone());
            std::thread::Builder::new()
                .name("idn-mixer-cards".into())
                .spawn(move || {
                    let run = std::panic::AssertUnwindSafe(|| {
                        keep_cards(input, output, sizes, &desk, &stop, &status, &tx);
                    });
                    // (A panic ended the thread alone: the status went on saying what it
                    // last said, that the cards play.)
                    if std::panic::catch_unwind(run).is_err() {
                        let mut st = status.lock_ok();
                        for part in ["input", "output"] {
                            if st[part].is_object() {
                                st[part]["error"] = json!(CARDS_ENDED);
                            }
                        }
                        drop(st);
                        desk.set_output(None);
                    }
                })
                .expect("a thread")
        };
        let _ = rx.recv();
        Cards {
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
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

/// The capture on the card `c`, into the desk's rings by its samples' numbers.
fn open_capture(c: &CardIn, sizes: Sizes, desk: &DeskCards) -> std::io::Result<Capture> {
    let cfg = CaptureConfig {
        device: c.device.clone(),
        channels: c.channels,
        sample_rate: sizes.rate,
        // The card's period the desk's block (128 frames whatever the block), each handed on
        // as it comes.
        block_ms: 0,
        device_buffer: Some(sizes.block as u32),
        // None here: the desk's timeline follows the card, else the taking end evens its
        // drift out.
        max_correction_ppm: 0.0,
        ..Default::default()
    };
    Capture::start_leading(&cfg, desk.capture_sink())
}

/// The playback on the card `o`, handed to the desk: at the desk's rate where the card offers
/// it (then nothing is converted) and with the desk's block as its buffer, as the input.
/// `same_card`: the desk's inputs come from it too.
fn open_playback(
    o: &CardOut,
    sizes: Sizes,
    desk: &DeskCards,
    same_card: bool,
) -> std::io::Result<Playback> {
    let p = Playback::start(&PlaybackConfig {
        device: o.device.clone(),
        device_buffer: Some(sizes.block as u32),
        sample_rate: Some(sizes.rate),
        ..Default::default()
    })?;
    // (The card the inputs come from: its own numbers play with no converter.)
    let timed = if same_card {
        p.timed().on_the_leading_card()
    } else {
        p.timed()
    };
    desk.set_output(Some((timed, usize::from(p.device_channels()))));
    Ok(p)
}

/// The cards' thread: opens them (then tells `opened`), opens each again when it is lost,
/// and writes `status`, until `stop`.
fn keep_cards(
    input: Option<CardIn>,
    output: Option<CardOut>,
    sizes: Sizes,
    desk: &DeskCards,
    stop: &AtomicBool,
    status: &Mutex<Value>,
    opened: &std::sync::mpsc::Sender<()>,
) {
    // One card for both ways (the same device named, or the system's default for both): its
    // outputs run on its inputs' clock.
    let same_card = matches!((&input, &output), (Some(i), Some(o)) if i.device == o.device);
    let mut capture = input.map(|c| {
        let r = open_capture(&c, sizes, desk);
        (c, r)
    });
    let mut playback = output.map(|o| {
        let r = open_playback(&o, sizes, desk, same_card);
        (o, r)
    });
    // Their tries when lost or not open (idn_audio::reopen: a start grace, backing off).
    let mut again_in = idn_audio::reopen::Reopen::default();
    let mut again_out = idn_audio::reopen::Reopen::default();
    let _ = opened.send(());
    let mut first = true;
    while !stop.load(Ordering::Relaxed) {
        // The input card lost or not open: opened again (it stayed silent for good).
        if let Some((c, r)) = &mut capture {
            keep_open(
                r,
                &mut again_in,
                "input",
                |cap: &Capture| {
                    let lost = cap.status().state == DeviceState::Lost;
                    (lost, cap.stats().frames_in > 0)
                },
                || open_capture(c, sizes, desk),
            );
        }
        // The output card the same (one that didn't open at the start was never tried again;
        // one that ended started the whole desk again): the desk's outputs move to the new
        // one. Nothing plays on it while it is closed.
        if let Some((o, r)) = &mut playback {
            keep_open(
                r,
                &mut again_out,
                "output",
                |p: &Playback| {
                    let lost = p.status().state == DeviceState::Lost;
                    (lost, p.clock().is_some_and(|c| c.0 > 0))
                },
                || {
                    desk.set_output(None);
                    open_playback(o, sizes, desk, same_card)
                },
            );
        }
        let mut st = json!({});
        if let Some((c, r)) = &capture {
            st["input"] = match r {
                Ok(cap) => input_state(c, cap, desk),
                Err(e) => json!({"device": c.device, "error": e.to_string()}),
            };
        }
        if let Some((o, r)) = &playback {
            st["output"] = match r {
                Ok(p) => output_state(p),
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
    desk.set_output(None);
}

/// The input card's state.
fn input_state(c: &CardIn, cap: &Capture, desk: &DeskCards) -> Value {
    let s = cap.stats();
    // Lost: said as an error (the failure watch's card_lost). A standing problem the same (a
    // device with no clock, faster than its rate, paced by the capture).
    let cs = cap.status();
    let lost = (cs.state == DeviceState::Lost)
        .then_some(cs.text)
        .or(s.problem);
    let (missing, unwaited) = desk.counts();
    json!({"device": s.device, "channels": s.channels, "first_channel": c.first + 1,
           "error": lost, "device_rate": s.device_rate, "correction_ppm": s.correction_ppm,
           "errors": s.errors, "resyncs": s.resyncs,
           "engine": {"missing_samples": missing, "blocks_not_waited_for": unwaited,
                      "waits_ms": desk.waits_ns() as f64 / 1e6}})
}

/// The output card's state.
fn output_state(p: &Playback) -> Value {
    let s = p.stats();
    // Lost: said as an error (the failure watch's card_lost).
    let ps = p.status();
    let lost = ps.state == DeviceState::Lost;
    json!({"device": s.device, "channels": p.device_channels(),
           "error": lost.then_some(ps.text), "device_errors": s.errors,
           "engine": p.timed_line()})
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
