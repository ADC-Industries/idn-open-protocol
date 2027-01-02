//! The engine's 2 ms clock, how late its blocks start, how often it falls behind,
//! and how often its thread is woken late.

use super::*;
use crate::engine::endpoints::Goes;
use crate::engine::keep_up::KeepUp;
use crate::said::say;
use std::sync::mpsc::TrySendError;

/// How late the clock's blocks start, the worst over the last 10 s (µs), in atomics: the
/// clock thread writes it and the status reads it with no lock between them.
#[derive(Default)]
pub(in crate::engine) struct WorstLate {
    /// The worst over the 10 s just ended, and over the 10 s running.
    pub(super) ended: AtomicU64,
    pub(super) running: AtomicU64,
}

impl WorstLate {
    /// A block that started `late_us` late; `new_window`: the 10 s running ended before
    /// it (the worst so far becomes the one just ended).
    pub(in crate::engine) fn note(&self, late_us: u64, new_window: bool) {
        if new_window {
            // (The ended one first: a reader in between sees the old worst twice, never
            // none.)
            self.ended
                .store(self.running.load(Ordering::Relaxed), Ordering::Relaxed);
            self.running.store(0, Ordering::Relaxed);
        }
        self.running.fetch_max(late_us, Ordering::Relaxed);
    }

    /// The worst over the last 10 to 20 s, µs.
    pub(in crate::engine) fn worst(&self) -> u64 {
        self.ended
            .load(Ordering::Relaxed)
            .max(self.running.load(Ordering::Relaxed))
    }
}

/// The desk's clock as frames run, and how it fell behind real time, since the desk
/// started (the state's `samples_run` and `behind`), in atomics: the clock thread writes
/// them, the status and the failure watch read them, with no lock between them.
///
/// A block is *behind* when its processing starts more than the desk's `behind_ms` after
/// the moment it was due: the moment the clock the desk follows (site time, its card, or
/// this machine's own) reached the block's first frame, which is that clock's
/// start plus the frames of the blocks before it at the desk's rate. Blocks skipped after
/// a stall ([`KeepUpConfig::catch_up`]) are behind, by how late the first of them was. Not
/// counted: the block, or the blocks skipped, just as site time stepped (set forward or
/// back), and the blocks an export runs while it has the desk. Blocks behind one after
/// another are one time the desk fell behind; a block on time ends it.
pub(in crate::engine) struct Behind {
    /// Frames of the blocks the clock ran: processed, or passed on silent while an export
    /// has the desk. Not the skipped ones.
    samples_run: AtomicU64,
    /// Times the desk fell behind.
    count: AtomicU64,
    /// The latest start of a block behind, µs: of all, and of the newest time behind
    /// (growing while it lasts).
    worst_us: AtomicU64,
    last_us: AtomicU64,
    /// Frames of the blocks behind and of those skipped: the desk's time spent behind.
    frames: AtomicU64,
    /// The latest block start behind since the failure watch last took it, µs.
    round_worst_us: AtomicU64,
    /// Blocks behind since the failure watch last took them (those skipped together are one),
    /// and by how much the desk fell behind, µs: of blocks behind one after another the
    /// latest start alone, as each only is as late as the one before left it.
    round_blocks: AtomicU64,
    round_fell_us: AtomicU64,
    /// The last block was behind.
    now: AtomicBool,
    /// The desk's `behind_ms`, µs, as each edit swaps the settings in.
    threshold_us: AtomicU64,
}

impl Behind {
    /// None run yet, the threshold the desk's `behind_ms`.
    pub(in crate::engine) fn new(threshold_ms: f32) -> Behind {
        let b = Behind {
            samples_run: AtomicU64::new(0),
            count: AtomicU64::new(0),
            worst_us: AtomicU64::new(0),
            last_us: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            round_worst_us: AtomicU64::new(0),
            round_blocks: AtomicU64::new(0),
            round_fell_us: AtomicU64::new(0),
            now: AtomicBool::new(false),
            threshold_us: AtomicU64::new(0),
        };
        b.set_threshold_ms(threshold_ms);
        b
    }

    /// The desk's `behind_ms` changed.
    pub(in crate::engine) fn set_threshold_ms(&self, ms: f32) {
        let us = (f64::from(ms) * 1000.0).round().max(0.0) as u64;
        self.threshold_us.store(us, Ordering::Relaxed);
    }

    /// `frames` more run.
    pub(in crate::engine) fn ran(&self, frames: u64) {
        self.samples_run.fetch_add(frames, Ordering::Relaxed);
    }

    /// Blocks of `frames` in all that started `late_us` after they were due (one block,
    /// or those skipped together); `in_run`: the clock thread's own mark of blocks behind
    /// one after another. Whether they were behind.
    pub(in crate::engine) fn note(&self, late_us: u64, frames: u64, in_run: &mut bool) -> bool {
        if late_us <= self.threshold_us.load(Ordering::Relaxed) {
            *in_run = false;
            self.now.store(false, Ordering::Relaxed);
            return false;
        }
        // (By how much this one is later than all before it in its run.)
        let further_us = if *in_run {
            late_us.saturating_sub(self.last_us.fetch_max(late_us, Ordering::Relaxed))
        } else {
            *in_run = true;
            // (Its lateness before the count: a reader that sees the new count sees it.)
            self.last_us.store(late_us, Ordering::Relaxed);
            self.count.fetch_add(1, Ordering::Release);
            late_us
        };
        self.worst_us.fetch_max(late_us, Ordering::Relaxed);
        self.round_worst_us.fetch_max(late_us, Ordering::Relaxed);
        self.frames.fetch_add(frames, Ordering::Relaxed);
        self.now.store(true, Ordering::Relaxed);
        // (After the count: a reader that sees these sees the time behind they are of.)
        self.round_fell_us.fetch_add(further_us, Ordering::Release);
        self.round_blocks.fetch_add(1, Ordering::Release);
        true
    }

    /// Frames the clock ran since the desk started.
    pub(in crate::engine) fn samples_run(&self) -> u64 {
        self.samples_run.load(Ordering::Relaxed)
    }

    /// Times the desk fell behind since it started.
    pub(in crate::engine) fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    /// The latest block start behind since this was last called, ms (0: none).
    pub(in crate::engine) fn take_round_worst_ms(&self) -> f64 {
        self.round_worst_us.swap(0, Ordering::Relaxed) as f64 / 1000.0
    }

    /// Blocks behind since this was last called (those skipped together are one), and by how
    /// much the desk fell behind, ms: the latest start of each time behind, added up, of one
    /// that goes on only what it grew by. Taken before [`state`](Self::state), whose count
    /// then has every time behind they are of.
    pub(in crate::engine) fn take_round_fell(&self) -> (u64, f64) {
        let blocks = self.round_blocks.swap(0, Ordering::Acquire);
        let us = self.round_fell_us.swap(0, Ordering::Acquire);
        (blocks, us as f64 / 1000.0)
    }

    /// As the state gives it, the frames as time at `rate` Hz.
    pub(in crate::engine) fn state(&self, rate: u32) -> crate::engine::BehindState {
        let ms = |us: &AtomicU64| us.load(Ordering::Relaxed) as f64 / 1000.0;
        let count = self.count();
        crate::engine::BehindState {
            now: self.now.load(Ordering::Relaxed),
            count,
            worst_ms: ms(&self.worst_us),
            last_ms: ms(&self.last_us),
            total_ms: self.frames.load(Ordering::Relaxed) as f64 * 1000.0 / f64::from(rate.max(1)),
            threshold_ms: ms(&self.threshold_us),
        }
    }
}

/// Why a block took longer than its period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) enum Slow {
    /// Its own work: more processor time than the period.
    Work,
    /// The thread wasn't given the processor (or waited for something not measured).
    NotRun,
    /// The wait for the desk's lock made it late: without it the block was in time.
    Waited,
    /// The wait for the plugin host's results made it late: without it (and any for the
    /// lock) the block was in time.
    Plugins,
}

/// What a block waited for, as far as it is measured.
#[derive(Debug, Clone, Copy, Default)]
struct Waits {
    /// The desk's lock, and the plugin host's results for the block before.
    lock: Duration,
    plugins: Duration,
}

/// Why a block that took `took` of its `period` was slow (`None`: it wasn't). `cpu`: the
/// processor time the thread used for it, where the system says. Without it a block that no
/// wait explains counts as not run (an interruption by the system), and as work only
/// once the three before it, one after another, were such blocks too: a desk that
/// can't keep up is late block after block. Real-time is given up for work alone, and then
/// for 100 ms of it in a row, so an interruption costs nothing.
fn slow_kind(
    took: Duration,
    cpu: Option<Duration>,
    waits: Waits,
    period: Duration,
) -> Option<Slow> {
    /// How many such blocks in a row may be the system's doing.
    const SEVERAL: u32 = 3;
    thread_local! {
        /// How many of them the calling thread, the clock's, has had in a row.
        static IN_A_ROW: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let before = IN_A_ROW.replace(0);
    if took <= period {
        return None;
    }
    Some(if cpu.is_some_and(|c| c > period) {
        Slow::Work
    } else if took.saturating_sub(waits.lock) <= period {
        Slow::Waited
    } else if took.saturating_sub(waits.lock + waits.plugins) <= period {
        Slow::Plugins
    } else if cpu.is_some() {
        Slow::NotRun
    } else {
        IN_A_ROW.set(before.saturating_add(1));
        if before >= SEVERAL {
            Slow::Work
        } else {
            Slow::NotRun
        }
    })
}

/// The processor time the calling thread has used, where it is fine enough to measure one
/// block (Linux).
fn cpu_time() -> Option<Duration> {
    cfg!(target_os = "linux").then(idn_open_protocol::thread_cpu_time)
}

/// The blocks over their period, by why ([`Slow`]), in atomics: the clock thread writes
/// them, the status reads them.
#[derive(Default)]
pub(in crate::engine) struct SlowBlocks {
    work: AtomicU64,
    not_run: AtomicU64,
    waited: AtomicU64,
    plugins: AtomicU64,
}

impl SlowBlocks {
    fn note(&self, kind: Slow) {
        let n = match kind {
            Slow::Work => &self.work,
            Slow::NotRun => &self.not_run,
            Slow::Waited => &self.waited,
            Slow::Plugins => &self.plugins,
        };
        n.fetch_add(1, Ordering::Relaxed);
    }

    /// How many there are of each so far.
    pub(in crate::engine) fn counts(&self) -> SlowCounts {
        SlowCounts {
            work: self.work.load(Ordering::Relaxed),
            not_run: self.not_run.load(Ordering::Relaxed),
            waited: self.waited.load(Ordering::Relaxed),
            plugins: self.plugins.load(Ordering::Relaxed),
        }
    }
}

/// How many blocks were over their period so far, by why ([`Slow`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::engine) struct SlowCounts {
    pub work: u64,
    pub not_run: u64,
    pub waited: u64,
    pub plugins: u64,
}

impl SlowCounts {
    /// As the state gives them: `{work, not_run, waited, plugins}`.
    pub(in crate::engine) fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "work": self.work,
            "not_run": self.not_run,
            "waited": self.waited,
            "plugins": self.plugins,
        })
    }

    /// Those since `before` was looked at.
    pub(in crate::engine) fn since(&self, before: &SlowCounts) -> SlowCounts {
        SlowCounts {
            work: self.work.saturating_sub(before.work),
            not_run: self.not_run.saturating_sub(before.not_run),
            waited: self.waited.saturating_sub(before.waited),
            plugins: self.plugins.saturating_sub(before.plugins),
        }
    }
}

/// How late a wake of the clock's thread counts as held at least, however short the block: a
/// system's timers may be that coarse.
const HELD_MIN: Duration = Duration::from_millis(1);

/// The clock's thread woken late ([`crate::engine::ClockHeldState`]), in atomics: the clock
/// thread writes them, the status and the failure watch, which says it in the log, read
/// them. A lateness and its CPU are one number, so they are never two wakes' ([`HeldAt`]).
#[derive(Default)]
pub(in crate::engine) struct Held {
    count: AtomicU64,
    worst: AtomicU64,
    last: AtomicU64,
    /// The latest since the failure watch last took it.
    round_worst: AtomicU64,
}

/// One late wake: how late, and the CPU the thread then ran on (Linux, Windows).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(in crate::engine) struct HeldAt {
    pub ms: f64,
    pub cpu: Option<u32>,
}

impl HeldAt {
    /// The µs above 16 bits of the CPU's number and one (0: not known): the later of two is
    /// the larger.
    fn pack(late_us: u64, cpu: Option<u32>) -> u64 {
        let cpu = cpu
            .and_then(|c| u16::try_from(c).ok())
            .and_then(|c| c.checked_add(1));
        (late_us.min(u64::MAX >> 16) << 16) | u64::from(cpu.unwrap_or(0))
    }

    fn unpack(v: u64) -> HeldAt {
        HeldAt {
            ms: (v >> 16) as f64 / 1000.0,
            cpu: ((v & 0xffff) as u32).checked_sub(1),
        }
    }
}

impl Held {
    /// The thread ran `late` after it was to be woken (blocks of `period`), on the CPU
    /// `cpu` finds: counted when that is more than a block and [`HELD_MIN`].
    pub(in crate::engine) fn woke(
        &self,
        late: Duration,
        period: Duration,
        cpu: impl FnOnce() -> Option<u32>,
    ) {
        if late <= period.max(HELD_MIN) {
            return;
        }
        let at = HeldAt::pack(late.as_micros() as u64, cpu());
        self.last.store(at, Ordering::Relaxed);
        self.worst.fetch_max(at, Ordering::Relaxed);
        self.round_worst.fetch_max(at, Ordering::Relaxed);
        // (After its numbers: a reader that sees the new count sees them.)
        self.count.fetch_add(1, Ordering::Release);
    }

    /// The latest since this was last called (0 ms: none).
    pub(in crate::engine) fn take_round_worst(&self) -> HeldAt {
        HeldAt::unpack(self.round_worst.swap(0, Ordering::Relaxed))
    }

    /// As the state gives it.
    pub(in crate::engine) fn state(&self) -> crate::engine::ClockHeldState {
        let count = self.count.load(Ordering::Acquire);
        let worst = HeldAt::unpack(self.worst.load(Ordering::Relaxed));
        let last = HeldAt::unpack(self.last.load(Ordering::Relaxed));
        crate::engine::ClockHeldState {
            count,
            worst_ms: worst.ms,
            worst_cpu: worst.cpu,
            last_ms: last.ms,
            last_cpu: last.cpu,
        }
    }
}

/// The desk run for one block, `planar` in and the buses into `out`, and the IEM flow's
/// part handed to its thread (`iem_kept`: the buffer for its next block), with the times
/// `untouched`: the outputs', but for the last stage, which that sound doesn't go through.
/// The block after is due at `next_due`. `player`: told, before the desk is let go, which
/// channels its next block goes on. Takes the desk's lock, twice: let go while it waits for the plugin host.
///
/// Says how much later the outputs' last stage has made them, in samples, and how long
/// it waited for what.
fn desk_block(
    sh: &Shared,
    planar: &[Vec<f32>],
    out: &mut [Vec<f32>],
    iem_kept: &mut Option<Vec<Vec<f32>>>,
    player: &mut player::ClockFeed,
    untouched: Goes,
    next_due: Instant,
) -> (usize, Waits) {
    // The plugin host's results for the last block waited for with the desk let go
    //: a control thread can take the desk meanwhile, and the block waits
    // for the host alone, not for a control thread that waited for the host.
    let before = Instant::now();
    let d = sh.desk.lock_ok();
    let mut waits = Waits {
        lock: before.elapsed(),
        ..Waits::default()
    };
    let ask = d.plugin_ask();
    drop(d);
    let before = Instant::now();
    let fetched = ask.map(crate::desk::PluginAsk::wait);
    waits.plugins = before.elapsed();
    let before = Instant::now();
    let mut d = sh.desk.lock_ok();
    waits.lock += before.elapsed();
    let fetched = fetched.map(|(f, host)| {
        d.give_back(host);
        f
    });
    d.next_due(Some(next_due));
    // (The desk's meters are said as it ends: `Said`, tried, never waited for.)
    d.process_fetched(planar, out, fetched);
    let last = d.last_delay();
    player.look(&d, planar.len());
    // The IEM flow (§M.26): the marked channels before their faders, to its thread
    // (with a buffer it handed back, made ready there for the flow's channels: nothing
    // allocated here once running).
    if d.iem_len() > 0 {
        let mut buf = iem_kept
            .take()
            .or_else(|| iem_spare(sh))
            .unwrap_or_default();
        let ids = d.iem_tap(&mut buf);
        drop(d);
        let block = iem_link::Block {
            ids,
            audio: buf,
            goes: untouched,
        };
        *iem_kept = match sh.iem.to_flow.try_send(block) {
            // (The next block's buffer looked for now, and again then if there was none, or
            // the flow's thread had the pool at this moment.)
            Ok(()) => iem_spare(sh),
            Err(e) => {
                sh.iem.dropped.fetch_add(1, Ordering::Relaxed);
                // Its buffer kept for the next block, not freed here.
                let (TrySendError::Full(b) | TrySendError::Disconnected(b)) = e;
                Some(b.audio)
            }
        };
    } else {
        drop(d);
    }
    (last, waits)
}

/// The times the block `timed`, of `bs` samples at `hz`, goes to the network with: its
/// `stamp`, and its numbers, the desk's last stage holding it back by `late` samples.
fn goes_with(
    timed: &idn_audio::timed_desk::Due,
    stamp: i64,
    (hz, bs): (u32, usize),
    late: usize,
) -> Goes {
    Goes {
        stamp,
        account: timed.account(hz, bs, late),
    }
}

/// A buffer the IEM flow's thread handed back, if one is there now: tried, never waited for.
fn iem_spare(sh: &Shared) -> Option<Vec<Vec<f32>>> {
    sh.iem.spare.try_lock_ok()?.try_recv().ok()
}

/// The outputs leave the clock thread for the network: a block handed to the output thread,
/// which sends it and hands back buffers for a block. (The sound card's part goes from the
/// clock thread itself.) The block's buffers go on, shared, with the network sends (the
/// desk's own output and every endpoint: none copies a channel), and come back to `pool`
/// when the last receiver has sent them: the buffers handed back are those (shared sound
/// buffers; a block was allocated anew and copied for each endpoint).
/// Nothing is allocated here per block (67 allocations a block, on this thread).
struct Outputs {
    /// Each block with its times.
    to_out: std::sync::mpsc::SyncSender<(Vec<Vec<f32>>, Goes)>,
    /// Buffers for a block, handed back by the output thread.
    spare: std::sync::mpsc::Receiver<Vec<Vec<f32>>>,
    /// Joined when the clock stops, so the desk's output (in `Shared`) goes before the
    /// publisher when the console drops.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Outputs {
    /// The output thread started, for blocks of `bs` samples on `outputs` channels.
    fn start(sh: &Arc<Shared>, bs: usize, outputs: usize) -> Outputs {
        let hz = sh.rate;
        // Blocks in hand: as many as the clock makes at once when it catches up, whatever the
        // block and the rate.
        let depth = sh.cfg.keep_up.blocks_held(hz, bs);
        // (Each block with its times.)
        let (to_out, from_clock) = std::sync::mpsc::sync_channel::<(Vec<Vec<f32>>, Goes)>(depth);
        let (to_clock, spare) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(depth);
        // (As many as its queue holds: none is made once it runs.)
        for _ in 0..depth {
            let _ = to_clock.try_send(vec![vec![0f32; bs]; outputs]);
        }
        // (Room for the blocks in hand and those receivers still hold.)
        let pool = idn_open_protocol::api::SamplePool::new(2 * depth * outputs.max(1));
        // Joined when the clock stops, so the desk's output (in `Shared`) goes before the
        // publisher when the console drops.
        let out_thread = {
            let sh = sh.clone();
            std::thread::Builder::new()
                .name("idn-mixer-out".into())
                .spawn(move || {
                    // It feeds the network: real-time as the clock is (it asks for itself;
                    // the clock's priority isn't passed on).
                    idn_common::rt::audio_this_thread();
                    idn_common::rt::flush_denormals();
                    while let Ok((block, goes)) = from_clock.recv() {
                        let _ = to_clock
                            .try_send((0..block.len()).map(|_| pool.take_silent(bs)).collect());
                        let block: Vec<_> = block.into_iter().map(|c| pool.share(c)).collect();
                        // Cut by the site clock: the clock marks say so (§C.3).
                        let paced_by_site = sh.paced_by_site.load(Ordering::Relaxed);
                        sh.endpoints.send(&block, hz, paced_by_site, goes);
                        // An offline desk has no output of its own on the network: the
                        // endpoints it was given only, beside its card (§M.33).
                        if sh.cfg.offline {
                            continue;
                        }
                        let _ = sh
                            .out
                            .send_audio(AudioBlock::shared(hz, block), goes.options(paced_by_site));
                    }
                })
                .ok()
        };
        Outputs {
            to_out,
            spare,
            thread: out_thread,
        }
    }

    /// The block in `out` to the output thread, with its times `goes`, a spare one in its
    /// place. `false` when that thread is too far behind: the block isn't sent, and `out`,
    /// silent again, is the next one's. (A new one was made for each block then, and freed,
    /// on the clock thread.)
    fn send(&self, out: &mut Vec<Vec<f32>>, goes: Goes) -> bool {
        let sent = match self.spare.try_recv() {
            Ok(next) => {
                let block = std::mem::replace(out, next);
                match self.to_out.try_send((block, goes)) {
                    Ok(()) => true,
                    Err(TrySendError::Full((b, _)) | TrySendError::Disconnected((b, _))) => {
                        *out = b;
                        false
                    }
                }
            }
            Err(_) => false,
        };
        if !sent {
            out.iter_mut().for_each(|c| c.fill(0.0));
        }
        sent
    }

    /// Silence in place of a block (a spare block is silent; none spare: none sent).
    fn send_silence(&self, goes: Goes) {
        if let Ok(silent) = self.spare.try_recv() {
            let _ = self.to_out.try_send((silent, goes));
        }
    }

    /// The output thread ended, the blocks in hand sent: it ends once its channel closes.
    fn finish(self) {
        drop(self.to_out);
        if let Some(t) = self.thread {
            let _ = t.join();
        }
    }
}

/// The 2 ms clock: take a block from the inputs, run the desk, send the buses.
///
/// A block's steps, in order, and the locks each takes, let go before the next step. Those
/// it waits for in `Shared` are [`BoostMutex`]es: on Linux a holder runs at this thread's
/// priority while it waits (elsewhere they are ordinary locks), so that the wait is what the
/// holder still has to do, not what else the system gives its processor to. A control thread
/// must still hold none of them for long.
///
/// The desk, and what runs beside it ([`beside`](crate::engine::beside)), are this thread's
/// own while it runs the blocks: their locks are only the token of that, taken by another
/// thread while no clock runs them. A lock said to be tried is gone on without when held.
///
/// 1. The block's due time and the wait for it ([`idn_audio::timed_desk::DeskSide::wait`]:
///    until the input card's sound for it is there). Late blocks are made one after another
///    without a wait, up to [`KeepUpConfig::catch_up`]; later than that, blocks are skipped
///    (told to the recording's intake, which counts them).
/// 2. The inputs (the card's and the network sources' rings: none), the
///    network-audio device's rings (none), the track player's stems (what is rendered ahead,
///    tried: held, a copy of the block made at the last one is played; where they go was
///    read in step 5 of the block before).
/// 3. The recording's intake: none (a queue to its writer; full, the block is counted lost
///    for the recording).
/// 4. The soundcheck: what is read ahead, tried as the player's.
/// 5. The desk ([`desk_block`]), let go while the plugin host works (its results waited for,
///    half a millisecond at the most). Under it, the meters for those that read them
///    ([`Said`]), tried (held, the next block's are put there), and the IEM flow's spare
///    buffers, tried.
/// 6. The outputs: the card's ring, then [`Outputs`]: none (a queue to the output thread).
///
/// The status (`clock_source`, `net_audio`) is given with `try_lock` only. What panels read
/// (the settings, the sizes, the meters) is in [`Said`]: they never hold the desk for it.
pub(in crate::engine) fn run(sh: &Arc<Shared>) {
    idn_common::rt::flush_denormals();
    // (What noise suppression makes once for each thread that runs it: a setting may turn it
    // on in any block.)
    idn_dsp::denoise::ready_this_thread();
    let (n, outputs) = sh.said.io();
    // Samples a block (32 to 256) and the rate, as the desk was made.
    let bs = sh.said.block();
    let hz = sh.rate;
    let period = Duration::from_micros(bs as u64 * 1_000_000 / u64::from(hz));
    // What it follows from here (started again after a panic: what the run before
    // followed is no longer).
    *sh.clock_source.lock_ok() = "own";
    let (base, base_mono) = (Instant::now(), idn_open_protocol::ptp::mono_ns());
    let mut k: u64 = 0;
    // What it follows and the network-audio device's state, waiting to be handed to the
    // status: put there with `try_lock` each block until taken, so this thread never
    // waits on a lock a status reader holds.
    let (mut source_due, mut net_due) = (false, false);
    // When the 10 s of the worst late start began (`WorstLate`).
    let mut late_since = Instant::now();
    // The track player's part of each block (§M.32), its lists made here.
    let mut player_feed = player::ClockFeed::new();
    player_feed.look(&sh.desk.lock_ok(), n);
    // (Read once: a lookup in the environment every block or frame otherwise.)
    let crash_test = idn_common::switches::on("IDN_CLOCK_CRASH_TEST");
    // A network-audio device as the desk's sound card (R.33): its rings, block by block.
    let mut net = sh
        .cfg
        .network_audio
        .clone()
        .map(|c| crate::netaudio::NetAudio::new(c, bs, outputs, hz).looked_for_apart());
    let mut net_scratch = vec![0f32; bs];
    let mut planar = vec![vec![0f32; bs]; n];
    let mut out = vec![vec![0f32; bs]; outputs];
    // The buffer for the IEM flow's next block.
    let mut iem_kept: Option<Vec<Vec<f32>>> = None;
    // By how many samples the desk's last stage held the block before back.
    let mut last_late = sh.said.last_delay();
    let outputs_to = Outputs::start(sh, bs, outputs);
    // What the other threads ask of the desk is taken here from now on, between two
    // blocks ([`crate::engine::asks`]); an answer that could not be handed back at once
    // is kept for the next block. The desk as it then is, is copied for them in the same
    // breath, and every 20 ms for what changes by itself.
    let _takes = sh.mail.begin();
    let mut mail_kept = idn_sound::mail::Kept::none();
    let take_ask = |mut ask: crate::engine::Ask| {
        let no = sh.mail.count() + 1;
        let mut d = sh.desk.lock_ok();
        #[cfg(test)]
        asks::TestCrash::look(sh, &ask, false);
        asks::take(&mut d, &mut sh.beside.lock_ok(), &mut ask);
        #[cfg(test)]
        asks::TestCrash::look(sh, &ask, true);
        asks::show(sh, &d, no);
        (no, ask)
    };
    let show_every = (u64::from(hz) / 50 / bs as u64).max(1);
    // Blocks in a row that started a period or more late, and how many make 100 ms.
    let mut behind = 0u32;
    let behind_limit = (0.1 * hz as f32) as u32 / bs as u32;
    // Blocks in a row whose own work fitted their period, and how many make 30 s.
    let mut calm = 0u32;
    let calm_limit = 30 * hz / bs as u32;
    // The clock couldn't be put back to normal priority: not tried at every block.
    let mut stays_realtime = false;
    // Blocks started past the desk's `behind_ms` one after another (`Behind`).
    let mut behind_run = false;
    // Which late blocks are made, and when it pauses for a moment.
    let mut keep_up = KeepUp::new(&sh.cfg.keep_up, period);
    // Its sources and its cards on the timeline: each block runs as the input card's sound
    // for it arrives, without one as its time comes.
    let mut cards = sh.card_engine.desk_side();
    let card_first = sh.cfg.card_in.as_ref().map_or(0, |c| c.first);
    // Started again after a panic: where the run before left a recording (0: it left none).
    let mut resumes = sh.recorded_to.load(Ordering::Relaxed);
    while !sh.stop.load(Ordering::Relaxed) {
        // In 64 bits: `period * k as u32` wrapped after 2³² blocks (99 days), and the
        // clock then skipped ahead for ever, the desk silent.
        let from = base.elapsed();
        let Some(timed) = cards.wait(k, &sh.stop) else {
            break;
        };
        keep_up.waited(from, base.elapsed());
        let due_mono = timed.due_mono;
        // On site time: the outputs' marks know (§C.3).
        sh.paced_by_site
            .store(timed.source() == "site", Ordering::Relaxed);
        // Its time stepped (site time set forward or back): blocks skipped for it weren't
        // the desk falling behind.
        let stepped = timed.stepped;
        let due = base + Duration::from_nanos(due_mono.saturating_sub(base_mono).max(0) as u64);
        if k.is_multiple_of(500) {
            source_due = true;
            net_due = net.is_some();
        }
        if source_due && let Some(mut c) = sh.clock_source.try_lock_ok() {
            *c = timed.source();
            source_due = false;
        }
        if net_due
            && let Some(n) = &net
            && let Some(mut g) = sh.net_audio.try_lock_ok()
        {
            *g = Some(n.snapshot());
            net_due = false;
        }
        // Blocking for a moment now and then, where no wait did. Real-time through RealtimeKit,
        // the process may run 200 ms without blocking (RLIMIT_RTTIME), then the kernel stops
        // it. (Whatever the flag says: it follows the thread's priority a moment late, and a
        // clock that skipped this while still real-time was stopped so.) Not at every block:
        // on a busy machine without real-time priority each pause gives the processor away,
        // and the wait for the next turn can be as long as a block, so that a late desk never
        // caught up. Not on Windows: there is no such limit, and the shortest sleep takes a
        // good part of a block.
        let asked = Instant::now();
        if cfg!(not(windows))
            && let Some(pause) = keep_up.breath(asked.saturating_duration_since(base))
        {
            std::thread::sleep(pause);
            keep_up.breathed(base.elapsed());
        }
        // (Looked at after the pause: one that ran far too long had its block run as if on
        // time, with a due time long gone.)
        let now = Instant::now();
        // Its CPU held by something else, however late the desk already was: woken late from
        // the wait or from this pause, the later of the two.
        let late = now.saturating_duration_since(asked).max(timed.woken_late);
        sh.held.woke(late, period, idn_common::rt::cpu_now);
        let skip = keep_up.skip(now.saturating_duration_since(due));
        if skip > 0 {
            // Far behind (a stall): on from now, without the blocks whose time has gone by.
            if !stepped {
                sh.late.fetch_add(skip, Ordering::Relaxed);
                let late = (now - due).as_micros() as u64;
                sh.behind.note(late, skip * bs as u64, &mut behind_run);
            }
            // (Its recording kept in time: silence for the blocks that never ran, up to
            // the desk's `record_gap_max_s`; more ends it. Not for a step of the time it
            // follows, which is no time gone by.)
            // (Nor while the gap since the run before is still to be told: it has these.)
            if !stepped
                && resumes == 0
                && let Some(r) = &sh.beside.lock_ok().recorder
            {
                r.lost(skip * bs as u64);
            }
            k += skip;
            continue;
        }
        // An export has the desk (§M.33): its pass runs the blocks, not this clock. (No
        // recording misses them: neither starts while the other runs.)
        if sh.render.parks_clock() {
            sh.clock_beat.beat();
            // (The pass changes the desk itself: no change is taken here meanwhile.)
            sh.mail.turn(&mut mail_kept, false, take_ask);
            // Silence goes out meanwhile, block by block: the card stays fed, and a
            // receiver of one of its endpoints doesn't count the source lost for the
            // length of the pass. (A spare block is silent; none spare: none sent.)
            // Numbered as the last block was, so that a receiver's count goes on.
            let stamp = idn_open_protocol::api::timestamp_at(due_mono);
            outputs_to.send_silence(goes_with(&timed, stamp, (hz, bs), last_late));
            sh.behind.ran(bs as u64);
            k += 1;
            continue;
        }
        let t0 = Instant::now();
        let cpu0 = cpu_time();
        sh.clock_beat.beat();
        // The number of the block's first sample, which changes begin at.
        sh.desk.lock_ok().begins_at(timed.first);
        // What was asked of the desk, if anything waits: done before this block. (Its
        // time counts as the block's.) Then the copy the other threads read, when it is
        // due, or when an ask was done that a reader kept it from showing.
        sh.mail.turn(&mut mail_kept, true, take_ask);
        let asked = sh.mail.count();
        if k.is_multiple_of(show_every) || sh.seen_asks.load(Ordering::Acquire) < asked {
            asks::show(sh, &sh.desk.lock_ok(), asked);
        }
        // For trying the restart (lab): one panic about 5 s in, with `IDN_CLOCK_CRASH_TEST`.
        if crash_test && k >= 5 * u64::from(hz) / bs as u64 && sh.clock_beat.restarts() == 0 {
            panic!("IDN_CLOCK_CRASH_TEST: the desk's clock stops, as asked");
        }
        // Real-time and its blocks' own work more than their period for 100 ms (the desk
        // can't keep up): back to normal priority, so the threads feeding it get their
        // turn. (Counted on the processor time used ([`Slow::Work`]), not on a block that
        // waited for a lock or wasn't run, nor on starting late: catching up after one stall
        // under 50 ms started every block late and dropped real-time for good.)
        // (Where the system won't let it go back, it stays real-time, and says so once.)
        if behind >= behind_limit && sh.realtime.load(Ordering::Relaxed) && !stays_realtime {
            if idn_common::rt::normal_this_thread() {
                sh.realtime.store(false, Ordering::Relaxed);
                say(
                    "mixer: the desk can't keep up with its blocks; its clock back to normal \
                     priority",
                );
            } else {
                stays_realtime = true;
                say(
                    "mixer: the desk can't keep up with its blocks, and its clock couldn't be \
                     put back to normal priority: it stays real-time",
                );
            }
            calm = 0;
        }
        // The system's limit on real-time work without a pause was near: it put every
        // real-time thread of the process back to normal priority.
        if idn_common::rt::limit_reached() {
            sh.realtime.store(false, Ordering::Relaxed);
            calm = 0;
            say(
                "mixer: a real-time thread worked too long without a pause; the sound \
                 threads are back to normal priority",
            );
        }
        // Keeping up again for 30 s: real-time asked again. (It was given up for the life
        // of the desk after one overload.) Asked from another thread where the ask takes
        // time; the flag follows the answer.
        if !sh.realtime.load(Ordering::Relaxed) && calm >= calm_limit {
            calm = 0;
            let sh = sh.clone();
            idn_common::rt::audio_this_thread_then(move |got| {
                if got {
                    sh.realtime.store(true, Ordering::Relaxed);
                    say("mixer: the desk keeps up again; its clock is real-time again");
                }
            });
        }
        {
            let late = t0.saturating_duration_since(due).as_micros() as u64;
            let new_window = t0.saturating_duration_since(late_since) >= Duration::from_secs(10);
            if new_window {
                late_since = t0;
            }
            sh.start_late.note(late, new_window);
            // Behind real time (the same lateness, against the desk's `behind_ms`).
            if !stepped {
                sh.behind.note(late, bs as u64, &mut behind_run);
            }
        }
        // The input card's sound and the network sources', summed into the channels' buffers.
        planar.iter_mut().for_each(|x| x.fill(0.0));
        cards.read(&timed, &mut planar, card_first);
        cards.read_net(&timed, &mut planar);
        // (Sent stamped with the block's due moment, below.)
        let stamp = idn_open_protocol::api::timestamp_at(due_mono);
        let goes = |late| goes_with(&timed, stamp, (hz, bs), late);
        // The network's block from the device's rings, onto its channels (and where this
        // block's outputs go, below).
        let net_tick = net.as_mut().and_then(|na| {
            let t = na.tick(idn_open_protocol::node::clock::site_now())?;
            na.read(&t, &mut planar, &mut net_scratch);
            Some(t)
        });
        // The track player's stems in place of their channels' inputs (§M.32).
        let mut beside = sh.beside.lock_ok();
        if let Some(p) = &mut beside.player {
            player_feed.run(p, &mut planar);
        }
        // Multitrack recording: the inputs as they came (§M.13), the player's stems
        // included, but not the channels for the musicians' ears only.
        if let Some(r) = &beside.recorder {
            if resumes != 0 {
                r.resumed(resumes, due_mono);
            }
            r.push_except(&planar, player_feed.quiet(), Some(due_mono));
        }
        resumes = 0;
        let block_ns = bs as i64 * 1_000_000_000 / i64::from(hz);
        sh.recorded_to.store(due_mono + block_ns, Ordering::Relaxed);
        beside.soundcheck_block(&mut planar);
        drop(beside);
        let (last, waits) = desk_block(
            sh,
            &planar,
            &mut out,
            &mut iem_kept,
            &mut player_feed,
            goes(0),
            due + period,
        );
        if let (Some(n), Some(t)) = (&mut net, &net_tick) {
            n.write(t, &out, idn_open_protocol::node::clock::site_now());
        }
        last_late = last;
        cards.play(&timed, &out, last);
        if !outputs_to.send(&mut out, goes(last)) {
            sh.out_dropped.fetch_add(1, Ordering::Relaxed);
        }
        let took = t0.elapsed();
        let cpu = cpu_time()
            .zip(cpu0)
            .map(|(end, start)| end.saturating_sub(start));
        sh.block_us
            .store(took.as_micros() as u64, Ordering::Relaxed);
        // Over its time: the DSP over its budget (§M.27's `overloaded`).
        let slow = slow_kind(took, cpu, waits, period);
        if let Some(kind) = slow {
            sh.slow_blocks.fetch_add(1, Ordering::Relaxed);
            sh.slow_by.note(kind);
        }
        // Real-time is given up, and asked again, for the desk's own work only.
        let too_much = slow == Some(Slow::Work);
        behind = if too_much { behind + 1 } else { 0 };
        calm = if too_much { 0 } else { calm.saturating_add(1) };
        sh.behind.ran(bs as u64);
        k += 1;
    }
    outputs_to.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_block_is_told_by_why() {
        let ms = Duration::from_millis;
        let lock = |lock| Waits {
            lock: ms(lock),
            ..Waits::default()
        };
        let kind = |took, cpu, held| slow_kind(ms(took), Some(ms(cpu)), lock(held), ms(2));
        // In time, whatever it was made of.
        assert_eq!(kind(2, 2, 1), None);
        // More processor time than the period, a lock wait beside it or not.
        assert_eq!(kind(3, 3, 0), Some(Slow::Work));
        assert_eq!(kind(9, 3, 5), Some(Slow::Work));
        // Little work, little waiting: not run.
        assert_eq!(kind(9, 1, 0), Some(Slow::NotRun));
        // In time but for the lock.
        assert_eq!(kind(5, 1, 4), Some(Slow::Waited));
        // In time but for the plugin host, the lock beside it or not; not with it alone.
        let host = |took, held, plugins| {
            let waits = Waits {
                lock: ms(held),
                plugins: ms(plugins),
            };
            slow_kind(ms(took), Some(ms(1)), waits, ms(2))
        };
        assert_eq!(host(5, 0, 4), Some(Slow::Plugins));
        assert_eq!(host(5, 2, 2), Some(Slow::Plugins));
        assert_eq!(host(5, 4, 4), Some(Slow::Waited));
        assert_eq!(host(9, 1, 1), Some(Slow::NotRun));
        // Where the processor time isn't known.
        let unknown = |took, held| slow_kind(ms(took), None, lock(held), ms(2));
        assert_eq!(unknown(5, 4), Some(Slow::Waited));
        // An interruption, and again after blocks in time: not the desk's work.
        for _ in 0..5 {
            assert_eq!(unknown(9, 0), Some(Slow::NotRun));
            assert_eq!(unknown(3, 0), Some(Slow::NotRun));
            assert_eq!(unknown(1, 0), None);
        }
        // Block after block: its work, from the fourth on.
        for _ in 0..3 {
            assert_eq!(unknown(3, 0), Some(Slow::NotRun));
        }
        for _ in 0..100 {
            assert_eq!(unknown(3, 0), Some(Slow::Work));
        }
        assert_eq!(unknown(1, 0), None);
        assert_eq!(unknown(3, 0), Some(Slow::NotRun));
    }
}
