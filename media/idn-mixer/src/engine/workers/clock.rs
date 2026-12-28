//! The engine's 2 ms clock, how late its blocks start, how often it falls behind,
//! and how often its thread is woken late.

use super::*;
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
/// the moment it was due: the moment the clock the desk follows (its card, site time, a
/// transmitter, or its own timer) reached the block's first frame, which is that clock's
/// start plus the frames of the blocks before it at the desk's rate. Blocks skipped after
/// a stall (50 ms or more late) are behind, by how late the first of them was. Not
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
        if *in_run {
            self.last_us.fetch_max(late_us, Ordering::Relaxed);
        } else {
            *in_run = true;
            // (Its lateness before the count: a reader that sees the new count sees it.)
            self.last_us.store(late_us, Ordering::Relaxed);
            self.count.fetch_add(1, Ordering::Release);
        }
        self.worst_us.fetch_max(late_us, Ordering::Relaxed);
        self.round_worst_us.fetch_max(late_us, Ordering::Relaxed);
        self.frames.fetch_add(frames, Ordering::Relaxed);
        self.now.store(true, Ordering::Relaxed);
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

/// One late wake: how late, and the CPU the thread then ran on (Linux).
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
    /// The thread, to be woken at `planned`, ran at `now` (blocks of `period`), on the CPU
    /// `cpu` finds: counted when that is later than a block and [`HELD_MIN`].
    pub(in crate::engine) fn woke(
        &self,
        planned: Instant,
        now: Instant,
        period: Duration,
        cpu: impl FnOnce() -> Option<u32>,
    ) {
        let late = now.saturating_duration_since(planned);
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

/// What the desk's settings say its clock follows, handed to the pacer (looked at every
/// 500 blocks). `clock_device`: the IDN audio transmitter the pacer was handed to follow
/// (the desk's `clock_device` while its `clock` is "device"). Takes the desk's lock, and
/// looks at the settings under it: a copy of them kept here could be the last one, freed
/// on this thread.
fn follow_settings(
    sh: &Shared,
    pacer: &mut idn_open_protocol::audio::pace::Pacer,
    clock_device: &mut Option<String>,
) {
    use idn_open_protocol::audio::pace::Source;
    let (prefer, device_changed) = {
        let d = sh.desk.lock_ok();
        let s = d.settings();
        let device =
            (s.clock == "device" && !s.clock_device.is_empty()).then_some(s.clock_device.as_str());
        // (Copied only when it changes: nothing allocated on this thread otherwise.)
        let changed = device != clock_device.as_deref();
        if changed {
            *clock_device = device.map(str::to_owned);
        }
        let prefer = match s.clock.as_str() {
            // An offline desk keeps no site's time: its card's, else its own.
            _ if sh.cfg.offline && sh.cfg.card_out.is_some() => Some(Source::Reference),
            _ if sh.cfg.offline => Some(Source::Own),
            "card" => Some(Source::Reference),
            "site" => Some(Source::Site),
            "own" => Some(Source::Own),
            "device" => Some(Source::Device),
            _ => None,
        };
        (prefer, changed)
    };
    // The transmitter followed: its sound's arrivals as its clock (no reading
    // while the desk doesn't receive it).
    if device_changed {
        pacer.set_device(
            clock_device
                .as_ref()
                .map(|name| (name.clone(), sh.arrivals.clock_of(name))),
        );
    }
    pacer.set_prefer(prefer);
}

/// Virtual soundcheck: the recording in place of its inputs (silent while paused), but
/// for the ones kept live. `live`: the desk inputs kept live, as last read (read again
/// with `try_lock`: held by a control thread, the copy before serves one block more).
/// Takes the soundcheck's lock.
fn soundcheck_block(sh: &Shared, planar: &mut [Vec<f32>], live: &mut Vec<bool>) {
    if let Some(sc) = sh.soundcheck.lock_ok().as_ref() {
        if let Some(l) = sh.live.try_lock_ok() {
            live.clone_from(&l);
        }
        let kept = |i: usize| live.get(i).copied().unwrap_or(false);
        match sc.next() {
            Some(block) => {
                for (i, v) in &block {
                    if let Some(p) = planar.get_mut(*i).filter(|_| !kept(*i)) {
                        let k = p.len().min(v.len());
                        p[..k].copy_from_slice(&v[..k]);
                    }
                }
                // (Freed by the soundcheck's reader, not here.)
                sc.done(block);
            }
            None => {
                for &i in &sc.inputs {
                    if let Some(p) = planar.get_mut(i).filter(|_| !kept(i)) {
                        p.fill(0.0);
                    }
                }
            }
        }
    }
}

/// The desk run for one block, `planar` in and the buses into `out`, and the IEM flow's
/// part handed to its thread (`iem_kept`: its buffer kept when that thread was too far
/// behind to take a block), stamped `stamp` as the outputs are; the block after is due at
/// `next_due`. `player`: told, before the desk is let go, which channels its next block
/// goes on. Takes the desk's lock, twice: let go while it waits for the plugin host.
fn desk_block(
    sh: &Shared,
    planar: &[Vec<f32>],
    out: &mut [Vec<f32>],
    iem_kept: &mut Option<Vec<Vec<f32>>>,
    player: &mut player::ClockFeed,
    stamp: i64,
    next_due: Instant,
) {
    // The plugin host's results for the last block waited for with the desk let go
    //: a control thread can take the desk meanwhile, and the block waits
    // for the host alone, not for a control thread that waited for the host.
    let ask = sh.desk.lock_ok().plugin_ask();
    let fetched = ask.map(crate::desk::PluginAsk::wait);
    let mut d = sh.desk.lock_ok();
    let fetched = fetched.map(|(f, host)| {
        d.give_back(host);
        f
    });
    d.next_due(Some(next_due));
    // (The desk's meters are said as it ends: `Said`, tried, never waited for.)
    d.process_fetched(planar, out, fetched);
    player.look(&d, planar.len());
    // The IEM flow (§M.26): the marked channels before their faders, to its thread
    // (with a buffer it handed back, made ready there for the flow's channels: nothing
    // allocated here once running).
    if d.iem_len() > 0 {
        let mut buf = match iem_kept.take() {
            Some(b) => b,
            None => sh.iem.spare.lock_ok().try_recv().unwrap_or_default(),
        };
        let ids = d.iem_tap(&mut buf);
        drop(d);
        if let Err(e) = sh.iem.to_flow.try_send(iem_link::Block {
            ids,
            audio: buf,
            stamp,
        }) {
            sh.iem.dropped.fetch_add(1, Ordering::Relaxed);
            // Its buffer kept for the next block, not freed here.
            let (TrySendError::Full(b) | TrySendError::Disconnected(b)) = e;
            *iem_kept = Some(b.audio);
        }
    } else {
        drop(d);
    }
}

/// The outputs leave the clock thread: a block handed to the output thread, which feeds
/// the sound card and sends to the network, and hands back buffers for a block. The
/// block's buffers go on, shared, with the network sends (the desk's own output and
/// every endpoint: none copies a channel), and come back to `pool` when the last
/// receiver has sent them: the buffers handed back are those (shared sound buffers;
/// a block was allocated anew and copied for each endpoint).
/// Nothing is allocated here per block (67 allocations a block, and the card's
/// resampler, on this thread).
struct Outputs {
    /// Each block with its stamp: the site time it was due, 100 ns.
    to_out: std::sync::mpsc::SyncSender<(Vec<Vec<f32>>, i64)>,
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
        // Blocks in hand: 10 ms or more of them at the desk's rate (4 of 128 and 15 of 32 at 48 kHz;
        // 480 was 5 ms at 96 kHz), whatever the block.
        let depth = ((hz as usize / 100) / bs).max(4);
        // (Each block with its stamp: the site time it was due, 100 ns.)
        let (to_out, from_clock) = std::sync::mpsc::sync_channel::<(Vec<Vec<f32>>, i64)>(2 * depth);
        let (to_clock, spare) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(2 * depth);
        // (As many as its queue holds: none is made once it runs.)
        for _ in 0..2 * depth {
            let _ = to_clock.try_send(vec![vec![0f32; bs]; outputs]);
        }
        // (Room for the blocks in hand and those receivers still hold.)
        let pool = idn_open_protocol::api::SamplePool::new(4 * depth * outputs.max(1));
        // Joined when the clock stops, so the desk's output (in `Shared`) goes before the
        // publisher when the console drops.
        let out_thread = {
            let sh = sh.clone();
            std::thread::Builder::new()
                .name("idn-mixer-out".into())
                .spawn(move || {
                    // It feeds the sound card and the network: real-time as the clock is
                    // (it asks for itself; the clock's priority isn't passed on).
                    idn_common::rt::audio_this_thread();
                    idn_common::rt::flush_denormals();
                    while let Ok((block, stamp)) = from_clock.recv() {
                        if let Some(card) = sh.card_out.lock_ok().as_ref() {
                            card.push_all(hz, &block);
                        }
                        let _ = to_clock
                            .try_send((0..block.len()).map(|_| pool.take_silent(bs)).collect());
                        let block: Vec<_> = block.into_iter().map(|c| pool.share(c)).collect();
                        // Cut by the site clock: the clock marks say so (§C.3).
                        let paced_by_site = sh.paced_by_site.load(Ordering::Relaxed);
                        sh.endpoints.send(&block, hz, paced_by_site, stamp);
                        // An offline desk has no output of its own on the network: its card,
                        // and the endpoints it was given, only (§M.33).
                        if sh.cfg.offline {
                            continue;
                        }
                        let _ = sh.out.send_audio(
                            AudioBlock::shared(hz, block),
                            AudioOptions {
                                paced_by_site,
                                // The moment the block was due, not the moment this thread
                                // got to send it: receivers playing by time measure against
                                // it (stamped at the send, the clock
                                // thread's and this thread's late starts read as drift).
                                timestamp: Some(stamp),
                                ..AudioOptions::default()
                            },
                        );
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

    /// The block in `out` to the output thread, due at site time `stamp`, a spare one in its
    /// place. `false` when that thread is too far behind: the block isn't sent, and `out`,
    /// silent again, is the next one's. (A new one was made for each block then, and freed,
    /// on the clock thread.)
    fn send(&self, out: &mut Vec<Vec<f32>>, stamp: i64) -> bool {
        let sent = match self.spare.try_recv() {
            Ok(next) => {
                let block = std::mem::replace(out, next);
                match self.to_out.try_send((block, stamp)) {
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
    fn send_silence(&self, stamp: i64) {
        if let Ok(silent) = self.spare.try_recv() {
            let _ = self.to_out.try_send((silent, stamp));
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
/// 1. What it follows ([`follow_settings`], every 500 blocks): the desk, waited for.
/// 2. The block's due time (every 100 ms with the count of the card or the transmitter it
///    may follow, waited for: a transmitter's is behind an ordinary lock, held for a few
///    numbers) and the wait for it; blocks skipped after a stall (the recorder, waited for,
///    to note the samples lost).
/// 3. The inputs (each lane's own, tried, with a block's worth of sound beside it), the
///    network-audio device's rings (none), the track player's stems (the player, waited for;
///    where they go was read in step 6 of the block before).
/// 4. The recorder, waited for (taken to queue the block; never waits for its writer).
/// 5. The soundcheck ([`soundcheck_block`]): the soundcheck, waited for, and `live`, tried
///    (held, the inputs kept live are the block before's).
/// 6. The desk ([`desk_block`]): the desk, waited for twice, let go while the plugin host
///    works. Under it, the meters for those that read them ([`Said`]), tried (held, the next
///    block's are put there), and the IEM flow's spare buffers, waited for (only the flow's
///    thread takes them too, a buffer at a time).
/// 7. The outputs ([`Outputs`]): none (a queue to the output thread).
///
/// The status (`clock_source`, `net_audio`) is given with `try_lock` only. The player and
/// the soundcheck each have a lock of their own inside, which their readers' threads sleep
/// on: an ordinary one, held for moments. What panels read (the settings, the sizes, the
/// meters) is in [`Said`]: they never hold the desk for it.
pub(in crate::engine) fn run(sh: &Arc<Shared>, input: &Mixer) {
    idn_common::rt::flush_denormals();
    let n = input.channels() as usize;
    let outputs = sh.said.io().1;
    // Samples a block (32 to 256) and the rate, as the desk was made.
    let bs = sh.said.block();
    let hz = sh.rate;
    let period = Duration::from_micros(bs as u64 * 1_000_000 / u64::from(hz));
    // When each block is due: its card, else site time, else its own timer (R.26); a
    // transmitter it receives when the engineer chose one.
    let mut pacer = idn_open_protocol::audio::pace::Pacer::new(
        "mixer: the desk's",
        "card",
        bs as u32,
        hz,
        sh.card_time.lock_ok().clone(),
    );
    // What it follows from here (started again after a panic: what the run before
    // followed is no longer).
    *sh.clock_source.lock_ok() = (pacer.source_name(), pacer.ppm());
    // The IDN audio transmitter the pacer was handed to follow (the desk's `clock_device`
    // while its `clock` is "device").
    let mut clock_device: Option<String> = None;
    let (base, base_mono) = (Instant::now(), idn_open_protocol::ptp::mono_ns());
    let mut k: u64 = 0;
    // What it follows and the network-audio device's state, waiting to be handed to the
    // status: put there with `try_lock` each block until taken, so this thread never
    // waits on a lock a status reader holds.
    let (mut source_due, mut net_due) = (false, false);
    // When the 10 s of the worst late start began (`WorstLate`).
    let mut late_since = Instant::now();
    // The desk inputs kept live during a soundcheck, as last read: read again with
    // `try_lock` each block (held by a control thread, the copy before serves one block
    // more). Room for every input from the start: nothing allocated after.
    let mut live: Vec<bool> = sh.live.lock_ok().clone();
    live.reserve(sh.said.io().0.max(n).saturating_sub(live.len()));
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
    // The IEM flow's buffer, kept when its thread was too far behind to take a block: the
    // next block's (it was freed here).
    let mut iem_kept: Option<Vec<Vec<f32>>> = None;
    let outputs_to = Outputs::start(sh, bs, outputs);
    // Blocks in a row that started a period or more late, and how many make 100 ms.
    let mut behind = 0u32;
    let behind_limit = (0.1 * hz as f32) as u32 / bs as u32;
    // Blocks in a row done within their period, and how many make 30 s.
    let mut calm = 0u32;
    let calm_limit = 30 * hz / bs as u32;
    // The clock couldn't be put back to normal priority: not tried at every block.
    let mut stays_realtime = false;
    // Blocks started past the desk's `behind_ms` one after another (`Behind`).
    let mut behind_run = false;
    while !sh.stop.load(Ordering::Relaxed) {
        // In 64 bits: `period * k as u32` wrapped after 2³² blocks (99 days), and the
        // clock then skipped ahead for ever, the desk silent.
        let due_mono = pacer.due(k);
        // On site time: the inputs' lanes and the outputs' marks know (§C.3, §C.4).
        let on_site = pacer.source() == idn_open_protocol::audio::pace::Source::Site;
        sh.paced_by_site.store(on_site, Ordering::Relaxed);
        input.set_site_paced(on_site);
        // Its time stepped (site time set forward or back): blocks skipped for it weren't
        // the desk falling behind.
        let stepped = pacer.stepped();
        let due = base + Duration::from_nanos(due_mono.saturating_sub(base_mono).max(0) as u64);
        if k.is_multiple_of(500) {
            follow_settings(sh, &mut pacer, &mut clock_device);
            source_due = true;
            net_due = net.is_some();
        }
        if source_due && let Some(mut c) = sh.clock_source.try_lock_ok() {
            *c = (pacer.source_name(), pacer.ppm());
            source_due = false;
        }
        if net_due
            && let Some(n) = &net
            && let Some(mut g) = sh.net_audio.try_lock_ok()
        {
            *g = Some(n.snapshot());
            net_due = false;
        }
        // When this thread asks to run again: the block's time, or at once when late.
        let asked = Instant::now();
        let planned = due.max(asked);
        if let Some(d) = due.checked_duration_since(asked) {
            if !idn_open_protocol::audio::pace::sleep_unless_stopped(d, &sh.stop) {
                break;
            }
        } else {
            // Late: still blocking for a moment each block. Real-time through RealtimeKit,
            // the process may run 200 ms without blocking (RLIMIT_RTTIME), then the kernel
            // stops it. (Whatever the flag says: it follows the thread's priority a moment
            // late, and a clock that skipped this while still real-time was stopped so.)
            std::thread::sleep(Duration::from_micros(1));
        }
        // (Looked at after the sleep: one that ran far too long had its block run as if on
        // time, with a due time long gone.)
        let now = Instant::now();
        // (Its CPU held by something else, however late the desk already was.)
        sh.held.woke(planned, now, period, idn_common::rt::cpu_now);
        if now
            .checked_duration_since(due)
            .is_some_and(|l| l > Duration::from_millis(50))
        {
            // Far behind (a stall): skip ahead rather than rush.
            let skip = ((now - due).as_nanos() / period.as_nanos()) as u64;
            if !stepped {
                sh.late.fetch_add(skip, Ordering::Relaxed);
                let late = (now - due).as_micros() as u64;
                sh.behind.note(late, skip * bs as u64, &mut behind_run);
            }
            // (Its recording kept in time: silence for the blocks that never ran, up to
            // the desk's `record_gap_max_s`; more ends it. Not for a step of the time it
            // follows, which is no time gone by.)
            if !stepped && let Some(r) = sh.recorder.lock_ok().as_ref() {
                r.lost(skip * bs as u64);
            }
            k += skip;
            continue;
        }
        // An export has the desk (§M.33): its pass runs the blocks, not this clock. (No
        // recording misses them: neither starts while the other runs.)
        if sh.render.parks_clock() {
            sh.clock_beat.beat();
            // Silence goes out meanwhile, block by block: the card stays fed, and a
            // receiver of one of its endpoints doesn't count the source lost for the
            // length of the pass. (A spare block is silent; none spare: none sent.)
            outputs_to.send_silence(idn_open_protocol::api::timestamp_at(due_mono));
            sh.behind.ran(bs as u64);
            k += 1;
            continue;
        }
        let t0 = Instant::now();
        sh.clock_beat.beat();
        // For trying the restart (lab): one panic about 5 s in, with `IDN_CLOCK_CRASH_TEST`.
        if crash_test && k >= 5 * u64::from(hz) / bs as u64 && sh.clock_beat.restarts() == 0 {
            panic!("IDN_CLOCK_CRASH_TEST: the desk's clock stops, as asked");
        }
        // Real-time and its blocks' own work more than their period for 100 ms (the desk
        // can't keep up): back to normal priority, so the threads feeding it get their
        // turn. (Counted on the work, not on starting late: catching up after one stall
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
        // Summed straight into the channels' buffers (not interleaved to be split).
        // (Taken at the block's due moment, as the lanes by time count it; and sent
        // stamped with it, below.)
        input.fill_planar_at(&mut planar, due_mono);
        let stamp = idn_open_protocol::api::timestamp_at(due_mono);
        // The network's block from the device's rings, onto its channels (and where this
        // block's outputs go, below).
        let net_tick = net.as_mut().and_then(|na| {
            let t = na.tick(idn_open_protocol::node::clock::site_now())?;
            na.read(&t, &mut planar, &mut net_scratch);
            Some(t)
        });
        // The track player's stems in place of their channels' inputs (§M.32).
        player_feed.run(sh, &mut planar);
        // Multitrack recording: the inputs as they came (§M.13), the player's stems
        // included, but not the channels for the musicians' ears only.
        if let Some(r) = sh.recorder.lock_ok().as_ref() {
            r.push_except(&planar, player_feed.quiet(), Some(due_mono));
        }
        soundcheck_block(sh, &mut planar, &mut live);
        desk_block(
            sh,
            &planar,
            &mut out,
            &mut iem_kept,
            &mut player_feed,
            stamp,
            due + period,
        );
        if let (Some(n), Some(t)) = (&mut net, &net_tick) {
            n.write(t, &out, idn_open_protocol::node::clock::site_now());
        }
        if !outputs_to.send(&mut out, stamp) {
            sh.out_dropped.fetch_add(1, Ordering::Relaxed);
        }
        let took = t0.elapsed();
        sh.block_us
            .store(took.as_micros() as u64, Ordering::Relaxed);
        // Over its time: the DSP over its budget (§M.27's `overloaded`).
        if took > period {
            sh.slow_blocks.fetch_add(1, Ordering::Relaxed);
        }
        behind = if took > period { behind + 1 } else { 0 };
        calm = if took > period {
            0
        } else {
            calm.saturating_add(1)
        };
        sh.behind.ran(bs as u64);
        k += 1;
    }
    outputs_to.finish();
}
