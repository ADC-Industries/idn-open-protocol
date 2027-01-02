//! The flow thread: each block to the IDN output, and coded for the phones while any
//! listens.

use super::out::{OutMaker, Wanted, hand_on};
use super::*;

/// The frame lengths there are, ms, and their samples at 48 kHz.
const FRAMES: [(f64, usize); 4] = [(2.5, 120), (5.0, 240), (10.0, 480), (20.0, 960)];

/// The samples of a frame of `ms`.
pub(in crate::engine) fn frame_samples(ms: f64) -> Result<usize, String> {
    let samples = FRAMES.iter().find(|f| f.0 == ms).map(|f| f.1);
    samples.ok_or_else(|| "frame_ms: 2.5, 5, 10 or 20".into())
}

impl Hub {
    /// The length of the frames coded for the phones, samples at 48 kHz: the one place the
    /// flow and its description take it from.
    pub(in crate::engine) fn frame_samples(&self) -> usize {
        let asked = f64::from_bits(self.desk_frame_ms.load(Ordering::Relaxed));
        // (0: the desk says none.)
        let ms = if asked > 0.0 {
            asked
        } else {
            self.cfg.frame_ms
        };
        frame_samples(ms).unwrap_or(idn_iem::FRAME_SAMPLES)
    }

    /// The desk's `iem_frame_ms` (`None`: the link's own, [`IemConfig::frame_ms`]); taken
    /// up by the flow at its next look.
    pub(in crate::engine) fn set_frame_ms(&self, ms: Option<f64>) {
        self.desk_frame_ms
            .store(ms.unwrap_or(0.0).to_bits(), Ordering::Relaxed);
    }
}

/// Time without a block longer than this, ns, is no gap in the sound but a flow that stood
/// still (no channel marked) or another clock: not counted. (A phone takes no frame far ahead
/// of the number it knows; it bridges such a stop by the time in the packets.)
const MOST_MISSING_NS: i64 = 5_000_000_000;

/// Time without a block from this on, ns, is a gap whatever the desk's clock knows of it (no
/// channel was marked for a moment, an export had the desk): no single time is off by that
/// much.
const SURE_NS: i64 = 20_000_000;

/// The frames' numbers. They count the desk's sound, sent or not: while nobody listens, and
/// over blocks that never came, the count goes on, and the next frame begins on a whole
/// frame of it. So a receiver takes sound that is missing for that, never for lateness.
///
/// Samples are counted in parts of one ([`idn_iem::RATE`] parts to a sample of the desk), so
/// that no rate leaves a rest.
struct Numbers {
    rate: u64,
    /// The next frame's number.
    seq: u32,
    /// What went by of the frame of that number and is not sent, in parts. (Less than a
    /// sample: a converter's rest, no reason to leave anything out.)
    gone: u64,
    /// When the last block was due, on this machine's steady clock, by the times of those
    /// before it too.
    due: Option<i64>,
    /// Of the blocks the desk's clock knows it left out, those that are counted.
    told: u64,
}

impl Numbers {
    fn new(rate: u32) -> Numbers {
        Numbers {
            rate: u64::from(rate.max(1)),
            seq: 0,
            gone: 0,
            due: None,
            told: 0,
        }
    }

    /// `parts` went by, not sent, with frames of `frame` samples: how many whole frames.
    fn pass(&mut self, parts: u64, frame: usize) -> u32 {
        let whole = frame as u64 * self.rate;
        self.gone += parts;
        let frames = (self.gone / whole) as u32;
        self.gone %= whole;
        self.seq = self.seq.wrapping_add(frames);
        frames
    }

    /// `samples` of the desk went by.
    fn desk(&mut self, samples: u64, frame: usize) -> u32 {
        self.pass(samples * u64::from(idn_iem::RATE), frame)
    }

    /// `samples` at 48 kHz that waited for a whole frame were let go of.
    fn let_go(&mut self, samples: usize, frame: usize) -> u32 {
        self.pass(samples as u64 * self.rate, frame)
    }

    /// How many samples at 48 kHz are still to be let go of before a frame is sent, so that
    /// it begins on a whole frame.
    fn before_a_frame(&self, frame: usize) -> usize {
        if self.gone < self.rate {
            return 0;
        }
        (frame as u64 * self.rate - self.gone).div_ceil(self.rate) as usize
    }

    /// A block of `block` samples of the desk was due at `due` (`None`: it can't be told).
    /// `left_out`: how many blocks the desk's clock is known to have left out so far. Gives
    /// the desk's samples missing between the last block and this one: whole blocks.
    ///
    /// The times say where blocks are missing. One of them alone may be off by some
    /// milliseconds, where a thread was set aside as it looked at the clocks: less than
    /// [`SURE_NS`] is a gap only as far as the desk's clock knows of blocks left out. (Taken
    /// for one, the count ran ahead of the sound for good, and two frames were let go of.)
    fn missing(&mut self, due: Option<i64>, block: usize, left_out: u64) -> u64 {
        let period = block as i64 * 1_000_000_000 / self.rate as i64;
        let known = left_out.saturating_sub(self.told);
        let Some(last) = self.due.filter(|_| period > 0) else {
            (self.due, self.told) = (due, left_out);
            return 0;
        };
        // Where it belongs if nothing is missing.
        let next = last + period;
        let beyond = due.map(|due| due - next);
        let blocks = match beyond {
            // (No time to go by: what is known.)
            None => known as i64,
            Some(ns) if !(-SURE_NS..=MOST_MISSING_NS).contains(&ns) => {
                (self.due, self.told) = (due, left_out);
                return 0;
            }
            Some(ns) => {
                let blocks = (ns.max(0) + period / 2) / period;
                if ns < SURE_NS {
                    blocks.min(known as i64)
                } else {
                    blocks
                }
            }
        };
        self.told += known.min(blocks as u64);
        let there = next + blocks * period;
        // (The blocks' line, not one block's time: it follows a clock that runs a little
        // otherwise, and hardly moves with one that was off.)
        self.due = Some(match due {
            Some(due) if (due - there).abs() < SURE_NS => there + (due - there) / 8,
            Some(due) => due,
            None => there,
        });
        blocks as u64 * block as u64
    }
}

/// When a block stamped `stamp` was due, on this machine's steady clock. `None`: this
/// thread was set aside as it looked, each time.
fn due_of(stamp: i64) -> Option<i64> {
    use idn_open_protocol::{api::timestamp_at, ptp::mono_ns};
    (0..3).find_map(|_| {
        let now = mono_ns();
        let there = timestamp_at(now);
        // (The stamps may be the system's clock, read inside.)
        (mono_ns() - now < 50_000).then(|| now - (there - stamp) * 100)
    })
}

/// The time a block stamped `stamp` was due (`due`: the same on the steady clock) as the
/// packets say it, and their flags: the site's while this machine follows the site clock.
fn wire_time(stamp: i64, due: Option<i64>) -> (u64, u8) {
    if idn_open_protocol::node::clock::site_usable_mapping().is_some() {
        let utc = i128::from(idn_open_protocol::ptp::UTC_OFFSET_S) * 1_000_000_000;
        let site = i128::from(stamp) * 100 + utc;
        return (site.clamp(0, i128::from(u64::MAX)) as u64, wire::TIME_SITE);
    }
    let mono = due.unwrap_or_else(idn_open_protocol::ptp::mono_ns);
    (mono.max(0) as u64, 0)
}

/// From this on, ns, a frame is late by the desk itself, beyond what is usual: less a phone
/// learns to wait for, as it does with a network.
const LATE_FROM_NS: i64 = idn_sound::delay::SENT_LATE_FROM_NS;

/// And it is until it is late by no more than this again, ns.
const LATE_UNTIL_NS: i64 = 2_000_000;

/// Whether the desk itself is late with its frames, for the packets' flag
/// ([`wire::SENT_LATE`]): a machine short of processor sends in bursts, and a phone is to wait
/// for that only while it lasts.
#[derive(Default)]
struct SentLate {
    /// How long after a block is due its frames usually go, ns: the least of late. It grows by
    /// a millisecond a second where all are later.
    usual: Option<i64>,
    /// When that was last looked at, ns.
    at: i64,
    late: bool,
}

impl SentLate {
    /// A frame of a block that was due at `due` (`None`: it can't be told) goes at `now`, both
    /// on this machine's steady clock. `true`: late.
    fn note(&mut self, due: Option<i64>, now: i64) -> bool {
        let Some(due) = due else {
            return self.late;
        };
        let after = now.saturating_sub(due).max(0);
        let passed = now.saturating_sub(self.at).max(0);
        self.at = now;
        let usual = match self.usual {
            Some(usual) => after.min(usual.saturating_add(passed / 1_000)),
            None => after,
        };
        self.usual = Some(usual);
        let from = if self.late {
            LATE_UNTIL_NS
        } else {
            LATE_FROM_NS
        };
        self.late = after - usual > from;
        self.late
    }
}

/// What the flow thread keeps.
struct Flow {
    ids: Arc<Vec<usize>>,
    chans: Vec<FlowChannel>,
    layout: u16,
    out: OutMaker,
    /// Each channel's encoder and its samples waiting for a whole frame (48 kHz).
    enc: Vec<idn_iem::codec::Encoder>,
    acc: Vec<Vec<f32>>,
    conv: Option<idn_open_protocol::audio::resample::Rate>,
    /// The frames' length, samples at 48 kHz.
    frame: usize,
    numbers: Numbers,
    sent_late: SentLate,
    looked: Instant,
    last_block: Instant,
}

impl Flow {
    /// The channel list, the IDN output (asked for) and the encoders for the channels of
    /// `ids` (names from the settings now).
    fn relayout(&mut self, sh: &Shared, ids: &Arc<Vec<usize>>, rate: u32, block: usize) {
        let s = sh.said.settings();
        let chans = crate::iem::describe(&s, ids);
        let layout = sh.iem.layout_of(&chans, sh.said.channels_latency());
        self.looked = Instant::now();
        let frame = sh.iem.frame_samples();
        let same_ids = *self.ids == **ids && self.frame == frame;
        if self.frame != frame {
            // (The numbers count frames of one length: the next begins a frame of the new
            // one.)
            self.numbers.gone = 0;
            self.frame = frame;
        } else if !same_ids {
            // (What waited under the old list goes with it: less than a frame.)
            let waiting = self.acc.first().map_or(0, Vec::len);
            self.numbers.let_go(waiting, frame);
        }
        self.ids = ids.clone();
        if layout == self.layout && self.chans == chans && same_ids {
            return;
        }
        self.layout = layout;
        self.chans = chans;
        if !same_ids {
            // Encoders and frames afresh for the new list (a frame's channels together).
            // (All or none: one missing, no frame was ever encoded and the waiting
            // samples grew a block every period for as long as anyone listened
            // 3.)
            let enc: Vec<_> = (0..ids.len())
                .filter_map(|_| {
                    idn_iem::codec::Encoder::new(frame, idn_iem::BITRATE)
                        .map_err(|e| idn_open_protocol::log::log(&format!("mixer: IEM: {e}")))
                        .ok()
                })
                .collect();
            if enc.len() == ids.len() {
                self.enc = enc;
                self.acc = vec![Vec::with_capacity(frame * 4); ids.len()];
            } else {
                self.enc = Vec::new();
                self.acc = Vec::new();
            }
            // (None made at another rate: the phones get nothing, not the desk's rate
            // played as 48 kHz, its pitch and speed wrong.)
            self.conv = None;
            if rate != idn_iem::RATE && !ids.is_empty() {
                match idn_open_protocol::audio::resample::Rate::new(
                    rate,
                    idn_iem::RATE,
                    ids.len(),
                    block,
                    0.0,
                ) {
                    Ok(c) => self.conv = Some(c),
                    Err(e) => idn_open_protocol::log::log(&format!(
                        "mixer: IEM: no converter from {rate} Hz to {} Hz ({e}): nothing is sent to the phones",
                        idn_iem::RATE
                    )),
                }
            }
        }
        let labels: Vec<String> = self.chans.iter().map(FlowChannel::label).collect();
        // Its sound: the desk's IEM channels (idn-routing.md §A.16).
        let origin = idn_open_protocol::node::routing::AudioOrigin {
            kind: "desk".into(),
            device: sh.cfg.name.clone(),
            channels: labels.clone(),
        };
        self.out.ask(Wanted {
            ids: ids.clone(),
            labels,
            origin,
        });
    }

    /// What waits for a whole frame is let go of, and `samples` of the desk with it, counted.
    /// Gives how many frames went by.
    fn pass(&mut self, samples: u64) -> u32 {
        let waiting = self.acc.first().map_or(0, Vec::len);
        self.acc.iter_mut().for_each(Vec::clear);
        self.numbers.let_go(waiting, self.frame) + self.numbers.desk(samples, self.frame)
    }
}

/// The pool of spare buffers made ready for a new list of `chans` channels of `block`
/// samples, here on the flow thread: those in it reshaped, then as many new ones as it
/// holds (`depth`). (The clock thread made a buffer's channels as it tapped them, and the pool
/// began with four empty ones: a stall of this thread, or a channel marked, allocated
/// there.)
fn ready_spares(
    pool: &BoostMutex<Receiver<Vec<Vec<f32>>>>,
    back: &SyncSender<Vec<Vec<f32>>>,
    chans: usize,
    block: usize,
    depth: usize,
) {
    let shape = |mut a: Vec<Vec<f32>>| {
        a.resize_with(chans, Vec::new);
        for c in &mut a {
            c.reserve(block.saturating_sub(c.len()));
        }
        a
    };
    // (One at a time: the clock thread takes from the pool every block.)
    for _ in 0..depth {
        let Ok(a) = pool.lock_ok().try_recv() else {
            break;
        };
        if back.try_send(shape(a)).is_err() {
            break;
        }
    }
    for _ in 0..depth {
        if back.try_send(shape(Vec::new())).is_err() {
            break;
        }
    }
}

/// The flow thread: each block to the IDN output, and coded for the phones while any
/// listens.
pub(super) fn flow(sh: &Arc<Shared>, ends: FlowEnds) {
    // However the thread ends (stopped, its sender gone, a panic): the phones' meters are
    // no longer measured, so none are sent (not the last levels, frozen).
    struct MetersEnd<'a>(&'a Hub);
    impl Drop for MetersEnd<'_> {
        fn drop(&mut self) {
            self.0.meters.lock_ok().forget();
        }
    }
    let _meters_end = MetersEnd(&sh.iem);
    // The ears' sound: real-time as the clock that hands it the blocks (it waits for each).
    // (Channels coded for the phones can fill its time: a pause now and then all the same.)
    idn_common::rt::audio_this_thread();
    idn_common::rt::flush_denormals();
    let mut pause = idn_common::pause::Pause::new();
    let rate = sh.rate;
    let block = sh.said.block();
    let mut f = Flow {
        ids: Arc::default(),
        chans: Vec::new(),
        layout: 0,
        out: OutMaker::start(sh),
        enc: Vec::new(),
        acc: Vec::new(),
        conv: None,
        frame: sh.iem.frame_samples(),
        numbers: Numbers::new(rate),
        sent_late: SentLate::default(),
        looked: Instant::now(),
        last_block: Instant::now(),
    };
    let mut frame = vec![0f32; idn_iem::MAX_FRAME_SAMPLES];
    // The buffers of blocks sent to the IDN output, back from it for the clock thread.
    let pool = idn_open_protocol::api::SamplePool::new(4 * ends.depth * 16);
    // What a meter keeps of itself over a block (idn-iem.md §I.7.1).
    let fall =
        idn_iem::levels::meter_fall(block as f32 / rate as f32, idn_iem::levels::METER_TIME_S);
    while !sh.stop.load(Ordering::Relaxed) {
        pause.turn();
        let b = match ends.blocks.recv_timeout(Duration::from_millis(100)) {
            Ok(b) => b,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // No channel marked now (the clock thread sends nothing): the output goes.
                if !f.ids.is_empty() && f.last_block.elapsed() > Duration::from_millis(500) {
                    f.relayout(sh, &Arc::default(), rate, block);
                }
                // (Nor meters: the phones' list empties; an empty list is what there is
                // now, sent to a phone reading them.)
                if f.last_block.elapsed() > Duration::from_millis(500) {
                    sh.iem.meters.lock_ok().none_now();
                }
                continue;
            }
            Err(_) => break,
        };
        f.last_block = Instant::now();
        if *b.ids != *f.ids || f.looked.elapsed() > Duration::from_millis(500) {
            let new = *b.ids != *f.ids;
            f.relayout(sh, &b.ids, rate, block);
            if new {
                ready_spares(&sh.iem.spare, &ends.spare, b.ids.len(), block, ends.depth);
            }
        }
        // The phones' meters, while one reads them (here, not on the clock thread).
        {
            let mut m = sh.iem.meters.lock_ok();
            if m.wanted() {
                m.measure(&b.ids, &b.audio, fall);
            }
        }
        // When the block was due; the blocks before it that never came here are counted.
        let due = due_of(b.goes.stamp);
        // (Left out by the clock when it was far behind, or not taken by the queue here: both
        // are counted before the next block is handed over.)
        let left_out = sh.late.load(Ordering::Relaxed) + sh.iem.dropped.load(Ordering::Relaxed);
        let missing = f.numbers.missing(due, block, left_out);
        if missing > 0 {
            let passed = f.pass(missing);
            sh.iem
                .frames
                .fetch_add(u64::from(passed), Ordering::Relaxed);
        }
        // Where this block's frames go: one look (a count bumped, nothing built).
        let to = sh.iem.ready.lock_ok().clone();
        let (uni, multi) = (to.unicast.len(), to.multicast);
        let Some(sock) = sh.iem.socket.clone().filter(|_| uni + multi > 0) else {
            // (The REPLYs' number goes on with the frames'.)
            let passed = f.pass(block as u64);
            sh.iem
                .frames
                .fetch_add(u64::from(passed), Ordering::Relaxed);
            hand_on(sh, &f.out, &pool, &ends.spare, b.audio, b.goes, block);
            continue;
        };
        // To 48 kHz, onto each channel's waiting samples.
        match &mut f.conv {
            Some(c) => {
                c.push(&b.audio);
                let acc = &mut f.acc;
                let _ = c.pull(|o, n| {
                    for (a, x) in acc.iter_mut().zip(o) {
                        a.extend_from_slice(&x[..n]);
                    }
                });
            }
            None if rate == idn_iem::RATE => {
                for (a, x) in f.acc.iter_mut().zip(&b.audio) {
                    a.extend_from_slice(x);
                }
            }
            // At another rate with no converter (said when it failed): nothing encoded.
            None => f.acc.iter_mut().for_each(Vec::clear),
        }
        hand_on(sh, &f.out, &pool, &ends.spare, b.audio, b.goes, block);
        // Sound is sent again: from the next whole frame of the desk's count on.
        let before = f.numbers.before_a_frame(f.frame);
        if before > 0 {
            let n = f.acc.first().map_or(0, Vec::len).min(before);
            f.acc.iter_mut().for_each(|a| drop(a.drain(..n)));
            let passed = f.numbers.let_go(n, f.frame);
            sh.iem
                .frames
                .fetch_add(u64::from(passed), Ordering::Relaxed);
        }
        let samples = f.frame;
        while f.acc.first().is_some_and(|a| a.len() >= samples) && f.enc.len() == f.acc.len() {
            // The end of the waiting samples is the block's: when that was due, not when this
            // thread came to it.
            let (time, flags) = wire_time(b.goes.stamp, due);
            // (The frame's first sample was taken the waiting samples' time ago.)
            let behind = f.acc[0].len() as u64 * 1_000_000_000 / u64::from(idn_iem::RATE);
            let mut entries = Vec::with_capacity(f.acc.len());
            let frame = &mut frame[..samples];
            for ((a, e), ch) in f.acc.iter_mut().zip(&mut f.enc).zip(&f.chans) {
                frame.copy_from_slice(&a[..samples]);
                a.drain(..samples);
                for v in frame.iter_mut() {
                    *v = if v.is_finite() {
                        v.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
                if let Ok(data) = e.encode(frame) {
                    entries.push(wire::Entry {
                        id: ch.id,
                        data: data.to_vec(),
                    });
                }
            }
            // (Looked at as late as can be: it is the coding that takes this thread's time.)
            let late = f.sent_late.note(due, idn_open_protocol::ptp::mono_ns());
            if late {
                sh.iem.late_frames.fetch_add(1, Ordering::Relaxed);
            }
            let flags = flags | if late { wire::SENT_LATE } else { 0 };
            let mut packets = wire::pack_frame(
                sh.iem.flow,
                f.layout,
                f.numbers.seq,
                time.saturating_sub(behind),
                flags,
                samples as u16,
                entries,
            );
            f.numbers.seq = f.numbers.seq.wrapping_add(1);
            sh.iem.frames.fetch_add(1, Ordering::Relaxed);
            // (Tagged in place, for the group and for each phone.)
            for p in &mut packets {
                if let Some(g) = sh.iem.group.filter(|_| multi > 0) {
                    sh.iem.flow_key.seal(p);
                    sh.iem.send(&sock, p, SocketAddr::V4(g));
                }
                for (a, key) in &to.unicast {
                    key.seal(p);
                    sh.iem.send(&sock, p, *a);
                }
            }
        }
    }
}

#[cfg(test)]
mod number_tests {
    use super::{Numbers, frame_samples};

    /// Runs `blocks` of the desk at `rate`, `heard` for those somebody listens to, and gives
    /// each frame sent: its number and the desk's count (at 48 kHz) of its first sample.
    fn sent(rate: u32, block: usize, heard: &[bool]) -> Vec<(u32, f64)> {
        let frame = 240;
        let mut n = Numbers::new(rate);
        let (mut waiting, mut frames) = (0usize, Vec::new());
        // (What a converter gives: the samples that are whole by the end of each block.)
        let at = |k: usize| k as u64 * block as u64 * 48_000 / u64::from(rate);
        for (k, heard) in heard.iter().enumerate() {
            if !heard {
                n.let_go(waiting, frame);
                n.desk(block as u64, frame);
                waiting = 0;
                continue;
            }
            waiting += (at(k + 1) - at(k)) as usize;
            let left = waiting.min(n.before_a_frame(frame));
            n.let_go(left, frame);
            waiting -= left;
            while waiting >= frame {
                frames.push((n.seq, at(k + 1) as f64 - waiting as f64));
                n.seq += 1;
                waiting -= frame;
            }
        }
        frames
    }

    /// Pauses of any length, at any rate and block: a frame's number times its length is its
    /// place in the desk's count, to a sample or two.
    #[test]
    fn a_frame_s_number_is_its_place_in_the_desk_s_sound() {
        for (rate, block) in [(48_000, 32), (48_000, 128), (96_000, 64), (44_100, 128)] {
            // One pause of 7 blocks, one of 300, one of a single block.
            let heard: Vec<bool> = (0..3_000)
                .map(|k| !((500..507).contains(&k) || (900..1_200).contains(&k) || k == 2_000))
                .collect();
            let frames = sent(rate, block, &heard);
            assert!(frames.len() > 100);
            for (seq, at) in &frames {
                let off = at - f64::from(*seq) * 240.0;
                assert!(off.abs() <= 4.0, "{rate} {block}: {seq} is {off} off");
            }
            assert!(frames.windows(2).any(|w| w[1].0 > w[0].0 + 1));
        }
    }

    /// Nobody listens from the start: the count goes on, and the first frame has its number.
    #[test]
    fn the_count_goes_on_while_nobody_listens() {
        let mut n = Numbers::new(96_000);
        // A second in blocks of 64: 200 frames of 5 ms.
        let passed: u32 = (0..1_500).map(|_| n.desk(64, 240)).sum();
        assert_eq!((passed, n.seq, n.gone), (200, 200, 0));
        assert_eq!(n.before_a_frame(240), 0);
        n.desk(64, 240);
        // (32 samples at 48 kHz went by of the next one.)
        assert_eq!(n.before_a_frame(240), 208);
        assert_eq!((n.let_go(200, 240), n.before_a_frame(240)), (0, 8));
        assert_eq!((n.let_go(8, 240), n.before_a_frame(240)), (1, 0));
        assert_eq!(n.seq, 201);
    }

    /// Blocks that never came are counted by when the next was due.
    #[test]
    fn blocks_that_never_came_are_counted() {
        let mut n = Numbers::new(48_000);
        let period = 128 * 1_000_000_000 / 48_000;
        // (What was left out before the first block is no gap.)
        assert_eq!(n.missing(Some(0), 128, 7), 0);
        assert_eq!(n.missing(Some(period + 20_000), 128, 7), 0);
        // Three the desk's clock knows of.
        assert_eq!(n.missing(Some(5 * period), 128, 10), 3 * 128);
        assert_eq!(n.missing(Some(6 * period), 128, 10), 0);
        // One more, and no time to go by.
        assert_eq!(n.missing(None, 128, 11), 128);
        assert_eq!(n.missing(Some(9 * period), 128, 11), 0);
        // Twenty it knows nothing of: too long a time to be one that was off.
        assert_eq!(n.missing(Some(30 * period), 128, 11), 20 * 128);
        // Set back, or far on: another clock, not a gap.
        assert_eq!(n.missing(Some(0), 128, 11), 0);
        assert_eq!(n.missing(Some(period), 128, 11), 0);
        assert_eq!(n.missing(Some(i64::MAX / 2), 128, 11), 0);
    }

    /// A block's time that is off by some milliseconds is no gap, and hides none: the count
    /// stays with the desk's sound.
    #[test]
    fn a_time_that_is_off_is_no_gap() {
        let mut n = Numbers::new(48_000);
        let period = 128 * 1_000_000_000 / 48_000;
        let (mut counted, mut left_out) = (0, 0);
        let mut at = 0;
        for k in 0..2_000 {
            at += 1;
            if k % 97 == 50 {
                // Two blocks left out.
                (at, left_out) = (at + 2, left_out + 2);
            }
            // Every seventh is told late, by 1.5 to 9 ms.
            let off = if k % 7 == 3 {
                1_500_000 * (1 + k % 6)
            } else {
                0
            };
            counted += n.missing(Some(at * period + off), 128, left_out);
            // (One hidden by a time that was off is counted with a block soon after.)
            assert!(counted <= left_out * 128);
            if k % 97 == 60 {
                assert_eq!(counted, left_out * 128, "block {k}");
            }
        }
        assert!(left_out > 30);
    }

    #[test]
    fn the_frame_lengths_there_are() {
        for (ms, samples) in [(2.5, 120), (5.0, 240), (10.0, 480), (20.0, 960)] {
            assert_eq!(frame_samples(ms), Ok(samples));
        }
        // Each length the setting takes is one of these, and no other.
        for ms in crate::iem::FRAME_MS_ALLOWED {
            assert_eq!(frame_samples(ms), Ok((ms * 48.0) as usize));
        }
        assert!(frame_samples(7.0).is_err());
        assert!(frame_samples(f64::NAN).is_err());
    }
}

#[cfg(test)]
mod late_tests {
    use super::SentLate;

    const MS: i64 = 1_000_000;

    /// Frames of 5 ms, sent `after(k)` ms after they were due: which are late.
    fn late(frames: i64, after: impl Fn(i64) -> i64) -> Vec<i64> {
        let mut s = SentLate::default();
        let frame = |k: i64| 5 * MS * k;
        (0..frames)
            .filter(|k| s.note(Some(frame(*k)), frame(*k) + after(*k) * MS))
            .collect()
    }

    /// A thread that stood still for 40 ms: all it then sends at once is late, down to the last
    /// that is not in time again. A few milliseconds are not.
    #[test]
    fn what_is_sent_after_a_stop_is_late() {
        let stop = |k: i64| match k {
            100..108 => 3 + 40 - 5 * (k - 100),
            200..202 => 3 + 9 - 5 * (k - 200),
            _ => 3,
        };
        assert_eq!(late(400, stop), (100..108).collect::<Vec<_>>());
    }

    /// A desk that always takes long is not late, and one that takes longer from some time on
    /// is so for a while only.
    #[test]
    fn what_is_usual_is_not_late() {
        assert!(late(400, |_| 25).is_empty());
        let slower = late(20_000, |k| if k < 1_000 { 3 } else { 23 });
        assert_eq!(slower.first(), Some(&1_000));
        assert!(slower.last().is_some_and(|k| (4_400..4_800).contains(k)));
    }

    /// A block whose time can't be told is as the one before it.
    #[test]
    fn a_time_that_is_not_known_changes_nothing() {
        let mut s = SentLate::default();
        assert!(!s.note(Some(0), 3 * MS));
        assert!(!s.note(None, 60 * MS));
        assert!(s.note(Some(5 * MS), 60 * MS));
        assert!(s.note(None, 61 * MS));
    }
}

#[cfg(test)]
mod spare_tests {
    use super::ready_spares;
    use idn_common::sync::BoostMutex;

    /// A new list of channels: the pool of spare buffers made ready for it on the flow
    /// thread, full, each with its channels and room for a block, the old list's among
    /// them reshaped (the clock thread made them as it tapped).
    #[test]
    fn spares_are_made_ready_for_a_new_list() {
        let (back, pool) = std::sync::mpsc::sync_channel(12);
        back.try_send(vec![vec![0.0f32; 32]; 2]).unwrap();
        let pool = BoostMutex::new(pool);
        ready_spares(&pool, &back, 5, 32, 12);
        let got: Vec<Vec<Vec<f32>>> =
            std::iter::from_fn(|| pool.lock_ok().try_recv().ok()).collect();
        assert_eq!(got.len(), 12);
        assert!(
            got.iter()
                .all(|a| a.len() == 5 && a.iter().all(|c| c.capacity() >= 32))
        );
    }
}
