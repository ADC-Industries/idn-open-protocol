//! The audio thread's work: the device's samples to blocks at the rate sent, their
//! timecodes, and the drift correction.

use super::pacer::Pacer;
use super::{BlockSink, RESYNC_MS, State};
use cpal::Sample;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::AudioBlock;
use idn_open_protocol::audio::resample::{Rate, deinterleave};
use idn_open_protocol::audio::servo::Servo;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The audio thread's state.
pub(crate) struct Work {
    rate: Rate,
    servo: Servo,
    planar: Vec<Vec<f32>>,
    /// A device's integer samples as f32, reused (no allocation on the audio thread).
    conv: Vec<f32>,
    dev_ch: usize,
    out_rate: u32,
    /// Frames produced at the output rate.
    out_frames: u64,
    /// The clock the captured sound is fitted to: the site's time while
    /// this machine's site clock is usable, so what is sent keeps the site's rate (a desk
    /// on the site clock then finds nothing to correct), else this machine's own.
    clock: idn_open_protocol::audio::pace::SiteRate,
    /// On that clock, seconds: when the first samples came, and the last.
    start: Option<f64>,
    last: Option<f64>,
    /// The lead's standing offset (buffering), averaged over the second and third
    /// seconds and subtracted from later readings; the servo runs from then.
    baseline: Option<f64>,
    baseline_acc: (f64, u32),
    /// The largest lead seen (ms, as `baseline`): a callback on time with nothing left
    /// over in the resampler. The blocks' times are counted from it: the device
    /// delivers in its own size and the blocks go out in ours, so what waits for the
    /// next block goes up and down, and the mean lead is half a block late on it.
    head: f64,
    /// The timecode of the first sample sent (100 ns since the epoch); later blocks
    /// count samples from it.
    base_tc: Option<i64>,
    /// The block handed to the sink, its channels from `pool` (code review; shared buffers):
    /// a sink that only reads it allocates nothing and takes no lock (each is filled again in
    /// place), and one that sends it on (`std::mem::take`) copies nothing: the buffers come
    /// back when the last receiver has sent them.
    block: AudioBlock,
    pool: idn_open_protocol::api::SamplePool,
    sink: BlockSink,
    state: Arc<State>,
    /// Whether the device delivers faster than its rate, and the waits holding it there.
    pacer: Pacer,
    /// The sound engine's taking end and where its blocks go, when the capture runs on
    /// it: the rate conversion, the servo and the timecodes above are then not used.
    timed: Option<(idn_sound::ends::CardIn, super::TimedSink)>,
    /// The card leads the timeline while there is no site clock: its own count numbers
    /// its sound then.
    lead: Option<idn_sound::lead::Lead>,
    /// How long before the call a card's block ended, as the card says (sound engine).
    input_delay_ns: i64,
    /// What of it is always there, on the site clock.
    held: crate::held::Held,
    /// The device's rate, for the same.
    timed_rate: u32,
    /// The device's errors as last seen here (sound engine): a new one is lost frames.
    faults: u64,
}

impl Work {
    pub(crate) fn new(
        rate: Rate,
        servo: Servo,
        dev_ch: usize,
        send_ch: usize,
        out_rate: u32,
        sink: BlockSink,
        state: Arc<State>,
    ) -> Self {
        // (The device's rate as its opener set it; 0 in tests: nothing paced.)
        let pacer = Pacer::new(state.stats.lock_ok().device_rate);
        Work {
            pacer,
            rate,
            servo,
            planar: vec![Vec::new(); send_ch],
            conv: Vec::new(),
            dev_ch,
            out_rate,
            out_frames: 0,
            clock: idn_open_protocol::audio::pace::SiteRate::new(),
            start: None,
            last: None,
            baseline: None,
            baseline_acc: (0.0, 0),
            head: f64::NEG_INFINITY,
            base_tc: None,
            block: AudioBlock::new(out_rate, vec![Vec::new(); send_ch]),
            // (A few blocks' worth: receivers hold a block until it is sent.)
            pool: idn_open_protocol::api::SamplePool::new(8 * send_ch.max(1)),
            sink,
            state,
            timed: None,
            lead: None,
            input_delay_ns: 0,
            held: Default::default(),
            timed_rate: 0,
            faults: 0,
        }
    }

    /// The capture runs on the sound engine's taking end from here on, for a device of
    /// `dev_rate`.
    pub(crate) fn timed(&mut self, dev_rate: u32, sink: super::TimedSink) -> std::io::Result<()> {
        let card = idn_sound::ends::CardIn::new(
            idn_sound::play::Edge::Foreign,
            dev_rate,
            self.out_rate,
            self.planar.len(),
            Default::default(),
            Default::default(),
        )
        .ok_or_else(|| {
            std::io::Error::other(format!(
                "no conversion from {dev_rate} Hz to {} Hz",
                self.out_rate
            ))
        })?;
        crate::timed::name_machine_clock();
        // Room for the card's blocks, made here: its callback takes no memory.
        let room = crate::timed::ROOM_FRAMES;
        for p in &mut self.planar {
            p.reserve(room);
        }
        self.conv.reserve(room * self.dev_ch.max(1));
        for b in &mut self.block.channels {
            self.pool.refill(b, room, |v| v.fill(0.0));
        }
        self.timed = Some((card, sink));
        self.timed_rate = dev_rate;
        Ok(())
    }

    /// The card leads from here on (after [`timed`](Self::timed)), if it runs at the
    /// rate its sound goes out at: `mark` names its clock.
    pub(crate) fn leads(&mut self, dev_rate: u32, mark: u64) {
        if dev_rate != self.out_rate || self.timed.is_none() {
            return;
        }
        let (lead, led) = idn_sound::lead::Lead::new(dev_rate, mark, Default::default());
        crate::timed::set_led(Some(led), lead.clock());
        self.lead = Some(lead);
    }

    /// The device's own clock calls [`feed`](Self::feed) (an ASIO driver's buffer switch,
    /// Windows' low-latency mode): it never waits there, however fast the device is found.
    /// (A wait held up the driver, and what it plays with it.)
    pub(crate) fn never_waits(&mut self) {
        self.pacer.waits = false;
    }

    /// [`feed`](Self::feed) for a card's callback: `info` says when the block's first
    /// frame was at the card, so the sound engine numbers the block by that and not by
    /// the time of the call.
    pub(crate) fn feed_from<T: cpal::SizedSample + 'static>(
        &mut self,
        data: &[T],
        info: &cpal::InputCallbackInfo,
    ) where
        f32: cpal::FromSample<T>,
    {
        if self.timed.is_some() {
            let t = info.timestamp();
            let since_first = t.callback.duration_since(t.capture).as_nanos() as i64;
            let frames = (data.len() / self.dev_ch.max(1)) as i64;
            let block = frames * 1_000_000_000 / i64::from(self.timed_rate.max(1));
            // (A card that says nothing gives the same instant twice: no delay then.)
            self.input_delay_ns = (since_first - block).clamp(0, 500_000_000);
        }
        self.feed(data);
    }

    pub(crate) fn feed<T: cpal::SizedSample + 'static>(&mut self, data: &[T])
    where
        f32: cpal::FromSample<T>,
    {
        // A device faster than its rate held to it: the wait here, before the block goes
        // out (as a card's comes at its period's end). Only sound far ahead of real time
        // waits ([`MAX_AHEAD_S`]), or a device found too fast ([`TOO_FAST`]): a device
        // whose clock is right never does, so its real-time callback is never held up.
        // (One with no clock delivers from the reading thread itself, as ALSA's `null`
        // in cpal's own loop: the wait reads it more slowly.)
        let frames = data.len() / self.dev_ch.max(1);
        let mono = idn_open_protocol::ptp::mono_ns() as f64 / 1e9;
        let (wait, verdict) = self.pacer.block(frames, mono);
        if let Some(v) = verdict {
            crate::said::rate(&self.state, v, self.pacer.waits);
        }
        if wait > 0.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(wait));
        }
        let now = self.clock.elapsed().as_secs_f64();
        self.feed_at(data, now);
    }

    /// [`feed`](Self::feed) with the time the samples came, in seconds on the clock they
    /// are fitted to (the tests' own clock).
    fn feed_at<T: cpal::SizedSample + 'static>(&mut self, data: &[T], now: f64)
    where
        f32: cpal::FromSample<T>,
    {
        let start = *self.start.get_or_insert(now);
        let base_tc = *self
            .base_tc
            .get_or_insert_with(|| (idn_common::epoch::now().as_nanos() / 100) as i64);
        let frames = data.len() / self.dev_ch.max(1);
        // Device samples → planar f32, the channels we send.
        for p in &mut self.planar {
            p.clear();
        }
        if std::any::TypeId::of::<T>() == std::any::TypeId::of::<f32>() {
            // SAFETY: T is f32 (checked just above); same size and alignment.
            let d = unsafe { std::slice::from_raw_parts(data.as_ptr() as *const f32, data.len()) };
            deinterleave(d, self.dev_ch, &mut self.planar);
        } else {
            self.conv.clear();
            self.conv.extend(data.iter().map(|s| f32::from_sample(*s)));
            deinterleave(&self.conv, self.dev_ch, &mut self.planar);
        }
        for p in &mut self.planar {
            p.resize(frames, 0.0); // channels the device lacks: silence
        }
        if self.timed.is_some() {
            let faults = self.state.live.errors.load(Ordering::Relaxed);
            if faults != self.faults {
                // The card lost frames: its count no longer stands where the fits have
                // it.
                self.faults = faults;
                if let Some((card, _)) = &mut self.timed {
                    card.card_fault();
                }
                if let Some(lead) = &mut self.lead {
                    lead.card_fault();
                }
            }
        }
        // The card that leads counts every block, also while a site clock leads instead.
        let led = self.lead.as_mut().map(|lead| {
            let at = idn_open_protocol::ptp::mono_ns() - self.input_delay_ns;
            (lead.block(frames, i128::from(at)), lead.clock())
        });
        if let (Some((first, clock)), Some((_, sink)), false) =
            (led, &mut self.timed, crate::timed::site_leads())
        {
            // Its own count is the timeline: no fit and no converter. The block waited
            // to fill, and for as long as the card says it holds its input.
            let added = frames as i64 * 1_000_000_000 / i64::from(self.timed_rate.max(1))
                + self.input_delay_ns;
            let account = idn_sound::time::Account::taken(first, self.out_rate, clock)
                .after(added.clamp(0, i64::from(u32::MAX)) as u32);
            let block = &mut self.block;
            block.sample_rate = self.out_rate;
            block
                .channels
                .resize_with(self.planar.len(), Default::default);
            for (b, row) in block.channels.iter_mut().zip(&self.planar) {
                self.pool.refill(b, row.len(), |v| v.copy_from_slice(row));
            }
            let l = &self.state.live;
            l.blocks_out.fetch_add(1, Ordering::Relaxed);
            sink(block, account, Duration::from_nanos(added.max(0) as u64));
            l.frames_in.fetch_add(frames as u64, Ordering::Relaxed);
            l.correction_ppm.store(0f64.to_bits(), Ordering::Relaxed);
            return;
        }
        if let Some((card, sink)) = &mut self.timed {
            // Numbered by when the block's last frame was at the card: the time of this
            // call, less the card's own delay where it says one.
            let (now, clock) = crate::timed::now();
            let at = now - i128::from(self.input_delay_ns);
            if let Some((account, rows)) = card.block(&self.planar, at, clock) {
                let block = &mut self.block;
                block.sample_rate = self.out_rate;
                block.channels.resize_with(rows.len(), Default::default);
                for (b, row) in block.channels.iter_mut().zip(rows) {
                    self.pool.refill(b, row.len(), |v| v.copy_from_slice(row));
                }
                let age = (now - account.taken_at()).clamp(0, 1_000_000_000) as u64;
                // (Numbered by when it was at the card: what the card held it for since then
                // was added to it.)
                let account = self.held.on(account, now, clock, self.input_delay_ns);
                self.state.live.blocks_out.fetch_add(1, Ordering::Relaxed);
                sink(block, account, Duration::from_nanos(age));
            }
            let l = &self.state.live;
            l.frames_in.fetch_add(frames as u64, Ordering::Relaxed);
            l.correction_ppm
                .store((-card.drift_ppm()).to_bits(), Ordering::Relaxed);
            // (Each new start of the numbering after the first is a break in it.)
            l.resyncs
                .store(card.starts().saturating_sub(1), Ordering::Relaxed);
            return;
        }
        self.rate.push(&self.planar);
        let (out_rate, mut produced, mut block_n) = (self.out_rate, 0u64, 0usize);
        let (sink, block, pool) = (&mut self.sink, &mut self.block, &self.pool);
        let st = &self.state;
        let sent = self.out_frames;
        // When a block's first sample was taken, on the line the servo holds the
        // samples to (the clock less the standing lead): how long before now. Not the
        // moment it is delivered, which moves by milliseconds when the device's
        // delivery does while no sound was lost or gained. Before the line is known
        // (the first seconds): the block's length ago.
        let elapsed = now - start;
        let baseline = self.baseline.map(|b| b.max(self.head));
        let r = self.rate.pull(|planar, n| {
            let tc = base_tc + ((sent + produced) as i128 * 10_000_000 / out_rate as i128) as i64;
            let age = match baseline {
                Some(base) => elapsed + base / 1000.0 - (sent + produced) as f64 / out_rate as f64,
                None => n as f64 / out_rate as f64,
            };
            let age = Duration::from_secs_f64(age.clamp(0.0, 1.0));
            produced += n as u64;
            block_n = block_n.max(n);
            block.sample_rate = out_rate;
            block.channels.resize_with(planar.len(), Default::default);
            for (b, c) in block.channels.iter_mut().zip(planar) {
                // (The last block's own buffer, when the sink only read it.)
                pool.refill(b, n, |v| v.copy_from_slice(&c[..n]));
            }
            st.live.blocks_out.fetch_add(1, Ordering::Relaxed);
            sink(block, tc, age);
        });
        if r.is_err() {
            st.error();
        }
        self.out_frames += produced;
        // The drift servo: produced samples against the clock, after a second of settling.
        let lead_ms = (self.out_frames as f64 / out_rate as f64 - elapsed) * 1000.0;
        if (1.0..3.0).contains(&elapsed) && self.baseline.is_none() {
            self.baseline_acc.0 += lead_ms;
            self.baseline_acc.1 += 1;
            self.head = self.head.max(lead_ms);
        } else if elapsed >= 3.0 {
            let (sum, n) = self.baseline_acc;
            let mut base =
                *self
                    .baseline
                    .get_or_insert(if n > 0 { sum / n as f64 } else { lead_ms });
            if (lead_ms - base).abs() > RESYNC_MS {
                // The timecodes moved on by the sound lost (or back by what came late),
                // so they stay with the clock (behind it by every gap, for
                // as long as the capture ran).
                if let Some(tc) = &mut self.base_tc {
                    *tc += ((base - lead_ms) * 10_000.0) as i64;
                }
                base = lead_ms;
                self.baseline = Some(base);
                self.head = base;
                self.servo.reset();
                st.live.resyncs.fetch_add(1, Ordering::Relaxed);
            }
            // (Never ahead of the servo's line by more than a block: a reading beyond
            // that is the clock's, not sound taken early.)
            let most = base + block_n as f64 * 1000.0 / out_rate as f64;
            self.head = self.head.max(lead_ms.min(most));
            let dt = self.last.map_or(0.0, |l| now - l);
            let rel = self.servo.update(lead_ms - base, dt);
            self.rate.set_relative(rel);
        }
        self.last = Some(now);
        let l = &st.live;
        l.frames_in.fetch_add(frames as u64, Ordering::Relaxed);
        l.correction_ppm
            .store(self.servo.ppm().to_bits(), Ordering::Relaxed);
        l.lead_ms
            .store(self.servo.lead_ms().to_bits(), Ordering::Relaxed);
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        // A card that led no longer does.
        if let Some(lead) = &self.lead {
            crate::timed::set_led(None, lead.clock());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::CaptureStats;
    use std::sync::{Mutex, mpsc};

    /// `Work` fed straight (no device): the sink's blocks joined back together must be
    /// the input, sample for sample after the filter's delay, whatever size the device
    /// delivers in, and the timecodes must count samples exactly.
    fn run(calls: &[usize]) -> (Vec<f32>, Vec<(i64, usize)>, Vec<f32>) {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 960, 0.002).unwrap(),
            Servo::new(0.0), // no clock in a test: no correction
            2,
            1,
            48000,
            Box::new(move |b: &mut AudioBlock, tc: i64, _| {
                tx.send((tc, b.channels[0].clone())).unwrap()
            }),
            state.clone(),
        );
        let mut input = Vec::new();
        let mut t = 0usize;
        for &n in calls {
            let data: Vec<f32> = (0..n)
                .flat_map(|i| {
                    let v = ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin();
                    [v, -v]
                })
                .collect();
            t += n;
            input.extend((0..n).map(|i| data[2 * i]));
            w.feed(&data);
        }
        let mut out = Vec::new();
        let mut tcs = Vec::new();
        while let Ok((tc, b)) = rx.try_recv() {
            tcs.push((tc, b.len()));
            out.extend(b.iter().copied());
        }
        // The counters the audio thread keeps without a lock, as read back.
        let st = state.stats();
        assert_eq!((st.frames_in, st.blocks_out), (t as u64, tcs.len() as u64));
        (input, tcs, out)
    }

    fn check(calls: &[usize]) {
        let (input, tcs, out) = run(calls);
        let total: usize = calls.iter().sum();
        assert!(out.len() >= total - 960, "{} of {total}", out.len());
        // The best lag is the filter delay; at it, no sample may be off (a lost frame
        // shows as a phase jump of a whole sample: error ~0.13 at 997 Hz).
        let err_at = |d: usize| {
            (d + 2000..out.len())
                .map(|i| (out[i] - input[i - d]).abs())
                .fold(0.0f32, f32::max)
        };
        let (d, err) = (0..400usize)
            .map(|d| (d, err_at(d)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert!(err < 0.02, "{calls:?}: max error {err} at lag {d}");
        // Timecodes: each block starts where the previous ended, to the sample.
        let mut expect = tcs[0].0;
        for (tc, n) in &tcs {
            assert!((tc - expect).abs() <= 1, "timecode {tc} expected {expect}");
            expect = tc + (*n as i64 * 10_000_000 / 48000);
        }
    }

    /// Input lost for 200 ms (a stalled device): the timecodes after it move on by that
    /// much, so they stay with the clock (200 ms behind from then on).
    #[test]
    fn timecodes_move_on_by_lost_input() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 960, 0.002).unwrap(),
            Servo::new(0.0),
            1,
            1,
            48000,
            Box::new(move |b: &mut AudioBlock, tc: i64, _| {
                tx.send((tc, b.channels[0].len())).unwrap()
            }),
            state.clone(),
        );
        let data = vec![0.25f32; 960];
        let ms = |m: u64| m as f64 / 1000.0;
        // 20 ms a call: 4 s, then 200 ms with nothing, then 1 s more.
        for k in 0..200 {
            w.feed_at(&data, ms(20 * k));
        }
        for k in 0..50 {
            w.feed_at(&data, ms(4_200 + 20 * k));
        }
        let tcs: Vec<(i64, usize)> = rx.try_iter().collect();
        let frames: usize = tcs.iter().map(|t| t.1).sum();
        let (first, last) = (tcs[0], tcs[tcs.len() - 1]);
        let end = last.0 + (last.1 as i64 * 10_000_000 / 48000);
        // How far the timecodes moved beyond the samples counted, in ms.
        let moved = (end - first.0 - (frames as i64 * 10_000_000 / 48000)) as f64 / 10_000.0;
        assert!((moved - 200.0).abs() < 25.0, "moved {moved} ms");
        assert_eq!(state.stats().resyncs, 1);
    }

    /// The device starts to deliver 2.4 ms later (its blocks the same, nothing lost):
    /// each block's first sample is still said to be taken when it was, by the count
    /// of samples, not 2.4 ms later (a receiver playing by time would move its sound
    /// by that, and back again while the servo takes the lead back).
    #[test]
    fn a_blocks_time_stays_with_its_samples_when_delivery_moves() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let now = Arc::new(Mutex::new(0.0f64));
        let at = now.clone();
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 96, 0.002).unwrap(),
            Servo::new(0.0),
            1,
            1,
            48000,
            Box::new(move |_: &mut AudioBlock, tc: i64, age: Duration| {
                tx.send((tc, *at.lock().unwrap() - age.as_secs_f64()))
                    .unwrap()
            }),
            state.clone(),
        );
        let data = vec![0.25f32; 96];
        let feed = |w: &mut Work, t: f64| {
            *now.lock().unwrap() = t;
            w.feed_at(&data, t);
        };
        // 2 ms a call for 6 s; then every call 2.4 ms later, for 2 s.
        for k in 0..3000 {
            feed(&mut w, k as f64 * 0.002);
        }
        for k in 3000..4000 {
            feed(&mut w, k as f64 * 0.002 + 0.0024);
        }
        // When each block was taken against its timecode (the count of samples): the
        // same before and after, within what the servo stretched in those 2 s.
        let v: Vec<(i64, f64)> = rx.try_iter().collect();
        let off = |(tc, taken): (i64, f64)| (taken - (tc - v[0].0) as f64 / 1e7) * 1000.0;
        let mean = |s: &[(i64, f64)]| s.iter().map(|&x| off(x)).sum::<f64>() / s.len() as f64;
        let n = v.len();
        let before = mean(&v[n * 5 / 8..n * 6 / 8 - 10]);
        let after = mean(&v[n * 6 / 8 + 10..]);
        assert!((after - before).abs() < 0.3, "moved {} ms", after - before);
        assert_eq!(state.stats().resyncs, 0);
    }

    /// A device that delivers 512 frames at a time, sent on in blocks of 480: what
    /// waits for the next block goes up and down, and every block's first sample is
    /// still said to be at least the block's length old (it was said about half a
    /// block younger, by the mean: a receiver playing by time kept that much less).
    #[test]
    fn a_blocks_first_sample_is_at_least_a_block_old() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(CaptureStats::default()),
        });
        let mut w = Work::new(
            Rate::new(48000, 48000, 1, 480, 0.002).unwrap(),
            Servo::new(0.0),
            1,
            1,
            48000,
            Box::new(move |_: &mut AudioBlock, _: i64, age: Duration| {
                tx.send(age.as_secs_f64() * 1000.0).unwrap()
            }),
            state.clone(),
        );
        let data = vec![0.25f32; 512];
        for k in 0..800 {
            w.feed_at(&data, k as f64 * 512.0 / 48000.0);
        }
        let ages: Vec<f64> = rx.try_iter().collect();
        let late = &ages[ages.len() / 2..];
        let (least, most) = late
            .iter()
            .fold((f64::MAX, 0.0f64), |(a, b), &x| (a.min(x), b.max(x)));
        assert!(least > 9.5, "least {least} ms");
        assert!(most < 23.0, "most {most} ms");
    }

    #[test]
    fn blocks_of_any_device_size_are_continuous() {
        check(&[960; 60]);
        check(&[480; 120]);
        check(&[16384; 4]); // a device with a huge buffer, delivering in bursts
        check(&[1000, 24, 960, 3000, 1, 960, 960, 7000]);
    }
}
