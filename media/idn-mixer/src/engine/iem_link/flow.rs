//! The flow thread: each block to the IDN output, and coded for the phones while any
//! listens.

use super::out::{OutMaker, Wanted, hand_on};
use super::*;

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
    seq: u32,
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
        let same_ids = *self.ids == **ids;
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
                    idn_iem::codec::Encoder::new(idn_iem::FRAME_SAMPLES, idn_iem::BITRATE)
                        .map_err(|e| idn_open_protocol::log::log(&format!("mixer: IEM: {e}")))
                        .ok()
                })
                .collect();
            if enc.len() == ids.len() {
                self.enc = enc;
                self.acc = vec![Vec::with_capacity(idn_iem::FRAME_SAMPLES * 4); ids.len()];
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
}

/// Blocks the flow thread's queue holds, and its pool of spare buffers for the clock
/// thread: 20 ms or more of them at the desk's rate, whatever the block, as the output
/// thread's queue. (It was 8: under 3 ms of 32 samples at 96 kHz, and a block past them is
/// lost to the ears.)
pub(super) fn flow_blocks(rate: u32, block: usize) -> usize {
    (rate as usize / 50).div_ceil(block.max(1)).max(8)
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
        seq: 0,
        looked: Instant::now(),
        last_block: Instant::now(),
    };
    let mut frame = vec![0f32; idn_iem::FRAME_SAMPLES];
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
        // Where this block's frames go: one look (a count bumped, nothing built).
        let to = sh.iem.ready.lock_ok().clone();
        let (uni, multi) = (to.unicast.len(), to.multicast);
        let Some(sock) = sh.iem.socket.clone().filter(|_| uni + multi > 0) else {
            f.acc.iter_mut().for_each(Vec::clear);
            hand_on(sh, &f.out, &pool, &ends.spare, b.audio, b.stamp, block);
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
        hand_on(sh, &f.out, &pool, &ends.spare, b.audio, b.stamp, block);
        while f
            .acc
            .first()
            .is_some_and(|a| a.len() >= idn_iem::FRAME_SAMPLES)
            && f.enc.len() == f.acc.len()
        {
            let (time, flags) = match idn_open_protocol::node::clock::site_now() {
                Some(t) => (t.max(0) as u64, wire::TIME_SITE),
                None => (idn_open_protocol::ptp::mono_ns().max(0) as u64, 0),
            };
            // (The frame's first sample was taken the waiting samples' time ago.)
            let behind = f.acc[0].len() as u64 * 1_000_000_000 / u64::from(idn_iem::RATE);
            let mut entries = Vec::with_capacity(f.acc.len());
            for ((a, e), ch) in f.acc.iter_mut().zip(&mut f.enc).zip(&f.chans) {
                frame.copy_from_slice(&a[..idn_iem::FRAME_SAMPLES]);
                a.drain(..idn_iem::FRAME_SAMPLES);
                for v in &mut frame {
                    *v = if v.is_finite() {
                        v.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
                if let Ok(data) = e.encode(&frame) {
                    entries.push(wire::Entry {
                        id: ch.id,
                        data: data.to_vec(),
                    });
                }
            }
            let mut packets = wire::pack_frame(
                sh.iem.flow,
                f.layout,
                f.seq,
                time.saturating_sub(behind),
                flags,
                idn_iem::FRAME_SAMPLES as u16,
                entries,
            );
            f.seq = f.seq.wrapping_add(1);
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
mod spare_tests {
    use super::{flow_blocks, ready_spares};
    use idn_common::sync::BoostMutex;

    /// The flow's queue holds 20 ms or more whatever the block and the rate, and 8 blocks
    /// at least.
    #[test]
    fn the_flows_queue_is_sized_by_time() {
        for rate in [44_100, 48_000, 96_000] {
            for block in [16, 32, 64, 128, 256, 1024] {
                let n = flow_blocks(rate, block);
                assert!(
                    n >= 8 && n * block * 50 >= rate as usize,
                    "{rate} {block}: {n}"
                );
            }
        }
        assert_eq!(flow_blocks(48_000, 128), 8);
        assert_eq!(flow_blocks(96_000, 32), 60);
    }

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
