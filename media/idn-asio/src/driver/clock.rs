//! The driver's clock: the thread that calls the program every buffer, the thread that
//! sends its outputs, and how they start and stop.

use super::position::system_time_after;
use super::{Clock, Driver};
use crate::Switch;
use crate::c_functions::dr;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{AudioBlock, AudioOptions, SamplePool};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

thread_local! {
    /// The clock this thread is (its number, 0: none): the program's callback runs on it.
    /// Per clock, not just "a clock": a program holding two IDN drivers may stop one from
    /// the other's callback.
    static ON_CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// On an IDN driver's clock thread (any driver's: inside a program's callback).
pub(crate) fn on_a_clock() -> bool {
    ON_CLOCK.with(|c| c.get()) != 0
}

/// On another IDN driver's clock thread than `p`'s: a call to `p` that would wait for its
/// clock, or change what its clock uses, is refused there (§A.4).
pub(crate) fn on_another_clock(p: *mut c_void) -> bool {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    on_a_clock() && !unsafe { dr(p) }.on_my_clock()
}

/// Clock numbers (never 0).
static CLOCKS: AtomicU64 = AtomicU64::new(1);

impl Driver {
    /// On this driver's own clock thread (inside the program's callback).
    fn on_my_clock(&self) -> bool {
        let id = self.clock_id.load(Ordering::Acquire);
        id != 0 && ON_CLOCK.with(|c| c.get()) == id
    }

    /// Starts the clock: every buffer, the inputs filled, `switch(ctx, half, …)` called,
    /// the outputs sent.
    pub fn start(&self, switch: Switch, ctx: *mut c_void) -> Result<(), String> {
        // (From inside the callback: refused; a stop there waits for it to return.)
        let _c = self
            .control()
            .map_err(|_| "start the clock again after the buffer switch returns".to_owned())?;
        if self.running() {
            return Ok(());
        }
        // A sender left by a stop from inside the callback: ended first.
        if self.sender.lock_ok().is_some() {
            self.stop_locked();
        }
        let frames = self
            .buffers
            .lock_ok()
            .as_ref()
            .map(|b| b.frames)
            .ok_or("no buffers")?;
        let (rate, outputs) = (self.rate(), self.config.outputs as usize);
        let stop = Arc::new(AtomicBool::new(false));
        let (buffers, position, epoch) = (self.buffers.clone(), self.position.clone(), self.epoch);
        let base_ns = self.base_ns;
        // What times the buffers (R.26): the desk on this machine, else site time, else
        // this machine's clock.
        let desk = self.net.lock_ok().as_ref().map(|n| n.desk.clone());
        let reference: Option<idn_open_protocol::audio::pace::ClockRef> =
            desk.map(|d| Arc::new(move || d.read()) as _);
        // What plays the inputs, and how many there are (none without a network side).
        let (routed, inputs) = match self.net.lock_ok().as_ref() {
            Some(n) => (
                Some(n.routed.clone()),
                usize::from(self.config.inputs.max(1)),
            ),
            None => (None, 0),
        };
        // The program's sound out: through a channel to the sender, so a slow network never
        // holds up the program's next buffer. Bounded: a sender stuck that long loses
        // blocks rather than the machine its memory (12 MB/s grew).
        // (The clock thread fills buffers handed to it by the sender, which makes them: it
        // allocated one per channel each buffer, ~1500 a second at 32 frames, on the
        // raised-priority thread.)
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, Vec<Vec<f32>>, i64)>(64);
        let (spare_tx, spare_rx) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(64);
        // Blocks made now, for the clock to fill (it never allocates): about 100 ms of
        // them (8 were 5 ms at 32 frames: a sender held off by a busy program lost
        // buffers), each channel with its room.
        let blocks = (rate as usize / 10).div_ceil(frames.max(1)).clamp(8, 64);
        for _ in 0..blocks {
            let _ = spare_tx.try_send((0..outputs).map(|_| Vec::with_capacity(frames)).collect());
        }
        // The output, where it stays: one there only later (the Node answered while the
        // program ran) is sent to from the next block on.
        let out = {
            let net = self.net.lock_ok();
            net.as_ref().map(|n| n.out.clone()).unwrap_or_default()
        };
        // The buffers of blocks sent, back from the network when it has sent them, for the
        // clock's next blocks (room for the blocks in hand and those receivers still hold;
        // shared sound buffers).
        let pool = SamplePool::new(2 * blocks * outputs.max(1));
        // The clock follows site time: the buffers are cut by the site clock, which the
        // sound's clock marks are told (idn-clock.md §C.3).
        let paced = Arc::new(AtomicBool::new(false));
        let paced_tx = paced.clone();
        let sender = std::thread::Builder::new()
            .name("idn-asio-send".into())
            .spawn(move || {
                // As urgent as the clock that hands it the blocks: held off by a busy
                // program, its blocks reached the receivers late. (It waits for each.)
                idn_common::rt::audio_this_thread_quick();
                while let Ok((sample_rate, b, due_mono)) = rx.recv() {
                    let held = out.lock_ok();
                    let Some(o) = held.as_ref() else {
                        let _ = spare_tx.try_send(b);
                        continue;
                    };
                    // The block goes on to the network as it is (taken, not copied: code
                    // review); the clock gets an empty one in its place, from the pool.
                    let (block, empty) = to_send(&pool, sample_rate, b, frames);
                    let _ = spare_tx.try_send(empty);
                    // Stamped with the time its buffer was due on the clock that cuts
                    // them (its first sample's, counted in buffers), not the moment
                    // this thread sends it: that moves with every late wake-up, and a
                    // receiver playing by time moves its sound with it.
                    let opts = AudioOptions {
                        timestamp: Some(idn_open_protocol::api::timestamp_at(due_mono)),
                        paced_by_site: paced_tx.load(Ordering::Relaxed),
                        ..AudioOptions::default()
                    };
                    // (A panic here ended the sender, the output with it.)
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        o.send_audio(block, opts)
                    }));
                }
            })
            .map_err(|e| e.to_string())?;
        let ctx = ctx as usize;
        let stop2 = stop.clone();
        let id = CLOCKS.fetch_add(1, Ordering::Relaxed);
        self.clock_id.store(id, Ordering::Release);
        // There before its thread starts: a stop from its very first callback finds it.
        *self.clock.lock_ok() = Some(Clock {
            stop: stop.clone(),
            thread: None,
        });
        let thread = std::thread::Builder::new()
            .name("idn-asio-clock".into())
            .spawn(move || {
                ON_CLOCK.with(|c| c.set(id));
                // Above the program's own threads: it is the program's sound card. (The way
                // that never waits, and never through RealtimeKit: its limit on work
                // without a pause is the whole process's, and the program's own work runs
                // here.)
                idn_common::rt::audio_this_thread_quick();
                let mut pause = idn_common::pause::Pause::new();
                // Started again after a panic in the driver's own work (the program's
                // callback can't unwind into here: a panic there ends the host anyway).
                let beat = idn_common::heartbeat::Heartbeat::new();
                let mut runs = 0u32;
                // A block taken back from a full channel (kept across restarts), and the
                // inputs' interleaving room (made here, not in the loop).
                let mut spare: Option<Vec<Vec<f32>>> = None;
                let mut interleaved: Vec<f32> = Vec::with_capacity(frames * inputs);
                // What plays the inputs: this thread's own while it runs.
                let mut pulled = routed.as_ref().and_then(|r| r.take());
                idn_common::heartbeat::keep_running(
                    "the IDN ASIO driver's clock",
                    &stop2,
                    &beat,
                    || {
                        runs += 1;
                        let period =
                            Duration::from_nanos(frames as u64 * 1_000_000_000 / rate as u64);
                        let mut pacer = idn_open_protocol::audio::pace::Pacer::new(
                            "asio: the driver's",
                            "desk",
                            frames as u32,
                            rate,
                            reference.clone(),
                        );
                        let (base, base_mono) = (Instant::now(), idn_open_protocol::ptp::mono_ns());
                        // After a restart, a block in place of one the failed run held.
                        if runs > 1 && spare.is_none() {
                            spare =
                                Some((0..outputs).map(|_| Vec::with_capacity(frames)).collect());
                        }
                        // Buffers since this run started (the pacer's count), and the first
                        // one's number: 0 at the start; after a restart, on from the last
                        // position (the host's time never runs back, and the halves keep
                        // alternating).
                        let mut k: u64 = 0;
                        let k0 = if runs == 1 {
                            position.set(0, position.get().1);
                            0
                        } else {
                            idn_open_protocol::log::log(&format!(
                                "asio: the driver's clock was started again after an error ({}×)",
                                runs - 1
                            ));
                            position.samples() / frames as u64 + 1
                        };
                        if let Some(p) = &mut pulled {
                            p.begin_anew();
                        }
                        while !stop2.load(Ordering::Relaxed) {
                            beat.beat();
                            // (Buffers behind their time run with no sleep between.)
                            pause.turn();
                            // In 64 bits: `period * k as u32` wrapped after 2³² buffers (33 days
                            // of 32-frame buffers), and the clock then spun without a buffer.
                            let due_mono = pacer.due(k);
                            let on_site =
                                pacer.source() == idn_open_protocol::audio::pace::Source::Site;
                            paced.store(on_site, Ordering::Relaxed);
                            let due = base
                                + Duration::from_nanos(
                                    due_mono.saturating_sub(base_mono).max(0) as u64
                                );
                            if let Some(d) = due.checked_duration_since(Instant::now()) {
                                if !idn_open_protocol::audio::pace::sleep_unless_stopped(d, &stop2)
                                {
                                    break;
                                }
                            } else if Instant::now() - due > period * 8 {
                                // Far behind (a stall): on from now rather than rushing.
                                k += ((Instant::now() - due).as_nanos() / period.as_nanos()) as u64;
                                if let Some(p) = &mut pulled {
                                    p.skipped();
                                }
                                continue;
                            }
                            let half = ((k0 + k) % 2) as usize;
                            let mut g = buffers.lock_ok();
                            // Gone, or made again at another size: this clock is done.
                            let Some(b) = g.as_mut().filter(|b| b.frames == frames) else {
                                break;
                            };
                            // The inputs from the routing matrix.
                            if inputs > 0 {
                                interleaved.resize(frames * inputs, 0.0);
                                interleaved.fill(0.0);
                                // (The program has it at the switch, which was due then:
                                // the time its outputs are stamped with too.)
                                if let Some(p) = &mut pulled {
                                    p.add_due(&mut interleaved, due_mono, 0);
                                }
                                for (c, ch) in b.inputs.iter_mut().enumerate() {
                                    for (i, v) in ch[half].iter_mut().enumerate() {
                                        *v = interleaved[i * inputs + c.min(inputs - 1)];
                                    }
                                }
                            }
                            // Let go while the program runs: it may call back into the driver
                            // (`idn_asio_buffer`, creating or disposing buffers, which stop this
                            // clock first, so the buffers can't change meanwhile), and no Rust
                            // reference to them may be live while it writes them.
                            drop(g);
                            let samples = (k0 + k) * frames as u64;
                            let now = system_time_after(base_ns, epoch.elapsed());
                            position.set(samples, now);
                            // The program reads the inputs and writes the outputs of this half.
                            // SAFETY: `ctx` is the driver object (object.rs), whose last
                            // Release stops this clock before it goes; no Rust reference to the
                            // buffers' memory is live while the program writes them.
                            unsafe { switch(ctx as *mut c_void, half as i32, samples, now) };
                            if outputs > 0 {
                                let g = buffers.lock_ok();
                                let Some(b) = g.as_ref() else { break };
                                // A block handed back by the sender (made beforehand: no
                                // allocation on this thread); none free (the network
                                // stalled): this buffer isn't sent.
                                if let Some(mut channels) =
                                    spare.take().or_else(|| spare_rx.try_recv().ok())
                                {
                                    for (to, h) in channels.iter_mut().zip(&b.outputs) {
                                        to.clear();
                                        to.extend_from_slice(&h[half]);
                                    }
                                    if let Err(e) = tx.try_send((rate, channels, due_mono)) {
                                        // Full or gone: kept for the next buffer.
                                        let (std::sync::mpsc::TrySendError::Full((_, c, _))
                                        | std::sync::mpsc::TrySendError::Disconnected((
                                            _,
                                            c,
                                            _,
                                        ))) = e;
                                        spare = Some(c);
                                    }
                                }
                            }
                            k += 1;
                        }
                    },
                );
                // (Before the sender ends, which the next start waits for.)
                if let (Some(r), Some(p)) = (&routed, pulled) {
                    r.give_back(p);
                }
                drop(tx);
            });
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                self.clock.lock_ok().take();
                // (Its channel went with the closure: the sender ends.)
                let _ = sender.join();
                return Err(e.to_string());
            }
        };
        // Its thread, unless a stop from its first callback took the clock already (then it
        // ends by itself; the sender is joined by the next stop or start).
        if let Some(c) = self.clock.lock_ok().as_mut()
            && Arc::ptr_eq(&c.stop, &stop)
        {
            c.thread = Some(thread);
        }
        *self.sender.lock_ok() = Some(sender);
        Ok(())
    }

    pub fn stop(&self) {
        // From inside a callback (this driver's, or another IDN driver's in the same
        // program): only told to end, never waited for (it ends when its callback returns;
        // its sender is joined by the next stop or start, from another thread). Waiting
        // here, two drivers stopping each other from their callbacks hung both.
        if on_a_clock() {
            if let Some(c) = self.clock.lock_ok().take() {
                c.stop.store(true, Ordering::Relaxed);
            }
            return;
        }
        let _c = self.control.lock_ok();
        self.stop_locked();
    }

    /// `stop`, the control lock held (or not needed).
    pub(super) fn stop_locked(&self) {
        // Taken out, then joined with no other lock held (the clock's thread calls the
        // program, which may call in here).
        let clock = self.clock.lock_ok().take();
        if let Some(mut c) = clock {
            c.stop.store(true, Ordering::Relaxed);
            if let Some(t) = c.thread.take() {
                // Called from the program's callback, on the clock's own thread: it ends
                // when the callback returns (joining itself would hang or panic). The
                // sender then ends with it, and is joined by the next stop or start.
                if self.on_my_clock() {
                    return;
                }
                let _ = t.join();
            }
        }
        // Not from the clock's own thread, even when the clock was already taken (a second
        // stop from the callback): the sender ends only when the clock's thread does, so
        // joining it there waited for ever.
        if self.on_my_clock() {
            return;
        }
        // The sender done with the output, before the next start.
        let sender = self.sender.lock_ok().take();
        if let Some(s) = sender {
            let _ = s.join();
        }
    }

    pub fn running(&self) -> bool {
        self.clock.lock_ok().is_some()
    }
}

/// The program's buffer `b` as a block for the network, its channels shared with it (not
/// copied) and going back to `pool` once sent, and an empty block for the clock to fill in
/// its place: each channel a buffer of the pool's with room for `frames` (the clock fills
/// it without allocating; none is made per buffer when the pool has one back).
fn to_send(
    pool: &SamplePool,
    sample_rate: u32,
    b: Vec<Vec<f32>>,
    frames: usize,
) -> (AudioBlock, Vec<Vec<f32>>) {
    let empty = (0..b.len())
        .map(|_| {
            let mut v = pool.take(0);
            v.reserve(frames);
            v
        })
        .collect();
    let shared = b.into_iter().map(|c| pool.share(c)).collect();
    (AudioBlock::shared(sample_rate, shared), empty)
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// A block sent and let go by the network: its buffers are the clock's again (no new
    /// one), empty and with room for a buffer.
    #[test]
    fn a_sent_blocks_buffers_come_back_for_the_clock() {
        let pool = SamplePool::new(8);
        let frames = 64;
        let program = vec![vec![0.5f32; frames], vec![-0.5f32; frames]];
        let at: Vec<*const f32> = program.iter().map(|c| c.as_ptr()).collect();
        let (block, empty) = to_send(&pool, 48_000, program, frames);
        // Sent as it was, not copied.
        assert_eq!(block.sample_rate, 48_000);
        assert_eq!(block.channels[0].as_ptr(), at[0]);
        assert_eq!(block.channels[1][frames - 1], -0.5);
        assert_eq!(empty.len(), 2);
        assert!(empty.iter().all(|c| c.is_empty() && c.capacity() >= frames));
        // Still held by the network: nothing back yet.
        assert_eq!(pool.spare(), 0);
        drop(block);
        assert_eq!(pool.spare(), 2);
        // The next block's empty ones are those buffers.
        let (_next, again) = to_send(&pool, 48_000, empty, frames);
        assert!(again.iter().all(|c| at.contains(&c.as_ptr())));
        assert!(again.iter().all(|c| c.is_empty() && c.capacity() >= frames));
    }
}
