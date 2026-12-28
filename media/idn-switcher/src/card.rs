//! A sound card as the program's sound (spec/extensions/idn-switcher.md §S.6, stage 3):
//! two of its inputs (a mono card's one on both sides), drift-corrected by `idn-audio`,
//! into the program's sound like any other source. And the monitor's sound card (§S.24).

use idn_audio::{Capture, CaptureConfig, Playback, PlaybackConfig};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::Samples;
use idn_open_protocol::audio::Lane;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long a card may take to open. One that takes longer (a driver that hangs) is refused,
/// and closed again should it open later.
const OPEN_LIMIT: Duration = Duration::from_secs(10);

/// How long a card's thread is waited for when it is stopped: a driver that hangs must not
/// hold up what stops it.
const CLOSE_LIMIT: Duration = Duration::from_secs(5);

/// What the thread opening a card answers on `rx`, waited for at most `limit`.
fn opened<T>(rx: &Receiver<Result<T, String>>, limit: Duration) -> Result<T, String> {
    match rx.recv_timeout(limit) {
        Ok(r) => r,
        Err(RecvTimeoutError::Timeout) => {
            Err(format!("it didn't open within {} s", limit.as_secs()))
        }
        Err(RecvTimeoutError::Disconnected) => Err("its thread stopped".into()),
    }
}

/// Blocks a card brought waiting for their lane, at most (10 ms each): more are dropped and
/// counted.
const WAITING: usize = 16;

/// A card's block: its rate, left and right.
type Pair = (u32, [Samples; 2]);

/// The way from a card's callback to its lane: a thread of its own pushes there, and may
/// wait for the lane's lock, which the frame clock takes too. (The callback pushed itself:
/// a frame clock put aside by a busy machine with the lock held kept the card waiting.)
#[derive(Clone)]
struct Inlet {
    tx: SyncSender<Pair>,
    lost: Arc<AtomicU64>,
}

impl Inlet {
    fn new() -> (Inlet, Receiver<Pair>) {
        let (tx, rx) = sync_channel(WAITING);
        let lost = Arc::new(AtomicU64::new(0));
        (Inlet { tx, lost }, rx)
    }

    /// One into `lane`, until every copy of it is dropped.
    fn into_lane(lane: Arc<Lane>) -> std::io::Result<Inlet> {
        let (inlet, rx) = Inlet::new();
        std::thread::Builder::new()
            .name("idn-switcher-card-in".into())
            .spawn(move || {
                idn_common::rt::audio_this_thread_quick();
                idn_common::rt::flush_denormals();
                for (rate, sides) in rx {
                    lane.push(rate, &sides, &[(0, 0), (1, 1)]);
                }
            })?;
        Ok(inlet)
    }

    /// A block from the card's callback: never waits, and allocates nothing.
    fn give(&self, rate: u32, left: &Samples, right: &Samples) {
        if self
            .tx
            .try_send((rate, [left.clone(), right.clone()]))
            .is_err()
        {
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A card's capture, on a thread of its own (some audio systems tie a device's stream to
/// the thread that opened it); stopped when dropped.
pub struct CardIn {
    pub device: Option<String>,
    pub first: u16,
    /// Where its sound goes (its latency follows the sound's delay).
    pub lane: Arc<Lane>,
    /// Its thread, stopped and waited for with it ([`CLOSE_LIMIT`]).
    worker: idn_common::worker::Worker,
    status: Arc<Mutex<Value>>,
}

impl Drop for CardIn {
    fn drop(&mut self) {
        self.worker.stop_within(CLOSE_LIMIT);
    }
}

impl CardIn {
    /// Opens `device` (`None`: the default capture device), its inputs `first` and
    /// `first + 1` (from 0) as left and right (the last input alone, or a mono card's
    /// only one, on both), into `lane`.
    pub fn start(device: Option<String>, first: u16, lane: Lane) -> Result<CardIn, String> {
        let lane = Arc::new(lane);
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(json!({})));
        let (tx, rx) = channel::<Result<(), String>>();
        let thread = {
            let (dev, lane, stop, status) =
                (device.clone(), lane.clone(), stop.clone(), status.clone());
            std::thread::Builder::new()
                .name("idn-switcher-card".into())
                .spawn(move || {
                    // The card's channels up to the two it uses, not all of them (a
                    // 32-input interface was captured and resampled whole for two).
                    let cfg = CaptureConfig { device: dev, channels: Some(first.saturating_add(2)), sample_rate: 48_000, block_ms: 10, ..Default::default() };
                    // How many inputs the card really has (0: not known yet): a card
                    // with fewer than asked gives silence for the rest.
                    let real = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let inlet = match Inlet::into_lane(lane) {
                        Ok(i) => i,
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    let lost_blocks = inlet.lost.clone();
                    // Opened (and again when lost: the same lane).
                    let open = || {
                        let (inlet, seen) = (inlet.clone(), real.clone());
                        Capture::start(&cfg, move |block, _timecode, _age| {
                            // Inputs `first` and the next; the last one alone on both
                            // sides (it took the card's first instead).
                            let n = match seen.load(Ordering::Relaxed) {
                                0 => block.channels.len(),
                                d => d.min(block.channels.len()),
                            }
                            .max(1);
                            let l = (first as usize).min(n - 1);
                            let r = if l + 1 < n { l + 1 } else { l };
                            if let (Some(left), Some(right)) = (block.channels.get(l), block.channels.get(r)) {
                                inlet.give(block.sample_rate, left, right);
                            }
                        })
                        .inspect(|c| real.store(c.stats().device_channels as usize, Ordering::Relaxed))
                    };
                    let r = open();
                    let mut cap = match r {
                        Ok(c) => {
                            // (Nobody waits for it any more: closed again.)
                            if tx.send(Ok(())).is_err() {
                                return;
                            }
                            Some(c)
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    let mut again = idn_audio::reopen::Reopen::default();
                    while !stop.load(Ordering::Relaxed) {
                        // Lost (its driver ended the stream, unplugged): opened again
                        // (idn_audio::reopen; it stayed silent).
                        let (lost, moved) = match &cap {
                            Some(c) => (c.status().state == idn_audio::DeviceState::Lost, c.stats().frames_in > 0),
                            None => (true, true),
                        };
                        if again.due(lost, moved) {
                            cap = None;
                            let line = match open() {
                                Ok(c) => {
                                    cap = Some(c);
                                    "switcher: the sound card opened again".to_owned()
                                }
                                Err(e) => format!("switcher: the sound card: {e} (tried again later)"),
                            };
                            again.opened();
                            if again.say(&line) {
                                idn_open_protocol::log::log(&line);
                            }
                        }
                        *status.lock_ok() = match &cap {
                            Some(cap) => {
                                let s = cap.stats();
                                // (A standing problem as its error: a device with no
                                // clock, faster than its rate and paced here.)
                                json!({"device": s.device, "channels": s.device_channels,
                                    "correction_ppm": s.correction_ppm, "errors": s.errors, "resyncs": s.resyncs,
                                    "dropped": lost_blocks.load(Ordering::Relaxed),
                                    "error": s.problem})
                            }
                            None => json!({"error": "lost: opening it again"}),
                        };
                        std::thread::sleep(Duration::from_millis(500));
                    }
                })
                .map_err(|e| e.to_string())?
        };
        let mut worker = idn_common::worker::Worker::from_parts(stop, thread);
        match opened(&rx, OPEN_LIMIT) {
            Ok(()) => Ok(CardIn {
                device,
                first,
                lane,
                worker,
                status,
            }),
            Err(e) => {
                // (Told to stop, not waited for: it may still be in the driver.)
                worker.stop_within(Duration::ZERO);
                Err(format!("sound card: {e}"))
            }
        }
    }

    /// The device, its channels, the drift correction.
    pub fn status(&self) -> Value {
        self.status.lock_ok().clone()
    }
}

/// The monitor on a sound card (§S.24), on a thread of its own like [`CardIn`]; stopped
/// when dropped.
pub struct CardOut {
    pub device: Option<String>,
    /// What the monitor plays into (its numbers are the card's): a new one when the card
    /// is opened again.
    lane: Arc<Mutex<Arc<Lane>>>,
    /// Its thread, stopped and waited for with it ([`CLOSE_LIMIT`]).
    worker: idn_common::worker::Worker,
    status: Arc<Mutex<Value>>,
}

impl Drop for CardOut {
    fn drop(&mut self) {
        self.worker.stop_within(CLOSE_LIMIT);
    }
}

impl CardOut {
    /// Opens `device` (`None`: the default playback device), the monitor's left and
    /// right on its first two outputs, holding `latency_ms` against the frame clock's
    /// jitter.
    pub fn start(device: Option<String>, latency_ms: u32) -> Result<CardOut, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(json!({})));
        let (tx, rx) = channel::<Result<Arc<Mutex<Arc<Lane>>>, String>>();
        let thread = {
            let (dev, stop, status) = (device.clone(), stop.clone(), status.clone());
            std::thread::Builder::new()
                .name("idn-switcher-monitor".into())
                .spawn(move || {
                    let cfg = PlaybackConfig {
                        device: dev,
                        latency_ms,
                        max_correction_ppm: 1000.0,
                        device_buffer: None,
                        ..Default::default()
                    };
                    let p = match Playback::start(&cfg) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    // A lane of its own: its numbers are the monitor's (the playback's
                    // own carries nothing).
                    let lane = Arc::new(Mutex::new(Arc::new(p.lane())));
                    // (Nobody waits for it any more: closed again.)
                    if tx.send(Ok(lane.clone())).is_err() {
                        return;
                    }
                    let mut p = Some(p);
                    let mut again = idn_audio::reopen::Reopen::default();
                    while !stop.load(Ordering::Relaxed) {
                        // Lost: opened again (idn_audio::reopen), its new lane taking the
                        // old one's place.
                        let lost = p.as_ref().is_none_or(|p| p.status().state == idn_audio::DeviceState::Lost);
                        if again.due(lost, false) {
                            p = None;
                            let line = match Playback::start(&cfg) {
                                Ok(n) => {
                                    *lane.lock_ok() = Arc::new(n.lane());
                                    p = Some(n);
                                    "switcher: the monitor's sound card opened again".to_owned()
                                }
                                Err(e) => format!("switcher: the monitor's sound card: {e} (tried again later)"),
                            };
                            again.opened();
                            if again.say(&line) {
                                idn_open_protocol::log::log(&line);
                            }
                        }
                        *status.lock_ok() = match &p {
                            Some(p) => {
                                let s = lane.lock_ok().stats();
                                json!({"device": s.device, "channels": p.device_channels(),
                                    "underruns": s.underruns, "held_silent": s.held_silent, "fill_ms": s.fill_ms, "correction_ppm": s.correction_ppm})
                            }
                            None => json!({"error": "lost: opening it again"}),
                        };
                        std::thread::sleep(Duration::from_millis(500));
                    }
                })
                .map_err(|e| e.to_string())?
        };
        let mut worker = idn_common::worker::Worker::from_parts(stop, thread);
        match opened(&rx, OPEN_LIMIT) {
            Ok(lane) => Ok(CardOut {
                device,
                lane,
                worker,
                status,
            }),
            Err(e) => {
                // (Told to stop, not waited for: it may still be in the driver.)
                worker.stop_within(Duration::ZERO);
                Err(format!("monitor sound card: {e}"))
            }
        }
    }

    /// The device, its buffer and drift correction.
    pub fn status(&self) -> Value {
        self.status.lock_ok().clone()
    }

    /// What the monitor plays into now.
    pub fn lane(&self) -> Arc<Lane> {
        self.lane.lock_ok().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lane whose lock is held, its thread waiting there: the card's callback isn't held up;
    /// what doesn't fit is dropped and counted, what fits comes in order.
    #[test]
    fn a_card_never_waits_for_its_lane() {
        let (inlet, rx) = Inlet::new();
        for k in 0..WAITING as u32 + 4 {
            let s = Samples::from(vec![k as f32; 8]);
            inlet.give(48_000, &s, &s);
        }
        assert_eq!(inlet.lost.load(Ordering::Relaxed), 4);
        drop(inlet);
        let got: Vec<f32> = rx.iter().map(|(_, sides)| sides[1][0]).collect();
        assert_eq!(got.len(), WAITING);
        assert!(got.iter().enumerate().all(|(k, v)| *v == k as f32));
    }

    /// A card that hangs on opening is refused after the limit; one that answers is taken,
    /// and its own error given.
    #[test]
    fn a_card_that_hangs_on_opening_is_refused_in_time() {
        let (tx, rx) = channel::<Result<u8, String>>();
        let e = opened(&rx, Duration::from_millis(20)).unwrap_err();
        assert!(e.contains("didn't open"), "{e}");
        tx.send(Ok(3)).unwrap();
        assert_eq!(opened(&rx, OPEN_LIMIT), Ok(3));
        tx.send(Err("busy".into())).unwrap();
        assert_eq!(opened(&rx, OPEN_LIMIT), Err("busy".into()));
        drop(tx);
        assert_eq!(opened(&rx, OPEN_LIMIT), Err("its thread stopped".into()));
    }
}
