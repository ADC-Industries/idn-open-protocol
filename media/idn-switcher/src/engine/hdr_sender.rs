//! The HDR program's sender (R.24, idn-switcher.md §S.34): its pictures made BT.2100 on
//! the CPU, or taken as the GPU composed them (P216 or P016 here, or still on the GPU), and
//! sent with their stamps, 4:2:2 or 4:2:0 as the program output takes them (§S.2a).

use super::*;

/// An HDR program's sender (R.24 stage 1): each picture (8-bit BT.709 4:2:2, as composed)
/// made BT.2100 PQ or HLG, 16-bit (`color::to_hdr`), on this thread, and sent as P216
/// with its stamps, or as P016 (each pair of chroma rows averaged, rounded up) while the
/// output takes 4:2:0. A picture that comes while one is being made replaces the waiting
/// one (late, as a late frame clock skips); while the program is recorded a few wait, so that
/// none is missing from the file for one that took long. Those left out are counted.
pub(super) struct HdrSender {
    /// What waits for the thread; its wake-up.
    slot: Arc<HdrSlot>,
    /// The most pictures waiting while the program is recorded.
    most: usize,
}

impl Drop for HdrSender {
    fn drop(&mut self) {
        self.slot.0.lock_ok().ended = true;
        self.slot.1.notify_one();
    }
}

/// What waits for the HDR sender's thread, and its wake-up.
type HdrSlot = (std::sync::Mutex<Waiting<HdrJob>>, std::sync::Condvar);

/// The most pictures waiting for the HDR sender's thread while the program is recorded, unless
/// it is set.
const WAITING: usize = 4;

/// [`WAITING`], or `IDN_SWITCHER_HDR_WAITING`'s (1 to 32).
fn waiting_most() -> usize {
    waiting_from(idn_common::switches::value("IDN_SWITCHER_HDR_WAITING").as_deref())
}

fn waiting_from(set: Option<&str>) -> usize {
    set.and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(WAITING, |n| n.clamp(1, 32))
}

/// Pictures of the HDR program left out for a newer one: its sender's thread couldn't keep up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LeftOut {
    pub(super) pictures: u64,
    /// Those while the program was recorded, and when the last of them was.
    pub(super) recorded: u64,
    pub(super) recorded_at: Option<Instant>,
}

/// The pictures waiting for the HDR sender's thread, the oldest first; those left out; and
/// whether the thread is to end.
struct Waiting<T> {
    jobs: std::collections::VecDeque<T>,
    left_out: LeftOut,
    ended: bool,
}

impl<T> Default for Waiting<T> {
    fn default() -> Self {
        Waiting {
            jobs: std::collections::VecDeque::new(),
            left_out: LeftOut::default(),
            ended: false,
        }
    }
}

impl<T> Waiting<T> {
    /// `job`, come at `now`, waits with at most `most` (one or more) in all: the oldest are left
    /// out for it, missing from a file when the program is `recorded`.
    fn put(&mut self, job: T, most: usize, recorded: bool, now: Instant) {
        while self.jobs.len() >= most.max(1) {
            self.jobs.pop_front();
            self.left_out.pictures += 1;
            if recorded {
                self.left_out.recorded += 1;
                self.left_out.recorded_at = Some(now);
            }
        }
        self.jobs.push_back(job);
    }
}

/// A picture composed in HDR on the GPU: read back (P216, or P016 when `is_420`), there, or
/// both.
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
pub(super) struct Sixteen {
    samples: Option<Vec<u16>>,
    #[cfg(feature = "gpu")]
    picture: Option<idn_open_protocol::gpu::GpuPicture>,
    is_420: bool,
}

#[cfg(feature = "gpu")]
impl From<crate::gpu::HdrProgram> for Sixteen {
    fn from(p: crate::gpu::HdrProgram) -> Sixteen {
        Sixteen {
            samples: p.samples,
            picture: p.picture,
            is_420: p.is_420,
        }
    }
}

/// A picture for the HDR program's sender: composed in 8 bits (made HDR there), or in HDR
/// on the GPU already (its size and stamps); each with whether it goes out 4:2:0
/// (`want_420`).
pub(super) enum HdrJob {
    Planes(PlanarFrame, bool),
    Sixteen {
        picture: Sixteen,
        size: (usize, usize),
        stamps: (Option<i64>, Option<i64>),
        want_420: bool,
    },
}

/// A P216 picture (`w` × `h`, `w` even) as P016: each pair of chroma rows averaged,
/// rounded up (an odd height's last row alone), as an encoder takes 4:2:2 down to 4:2:0
/// (idn-ffmpeg's P010 writer does the same: the picture doesn't depend on where it was
/// taken down).
pub(super) fn p216_to_p016(d: &[u16], w: usize, h: usize) -> Vec<u16> {
    let n = w * h;
    let mut out = Vec::with_capacity(n + w * h.div_ceil(2));
    out.extend_from_slice(&d[..n]);
    let c = &d[n..n + w * h];
    for r in 0..h.div_ceil(2) {
        let (a, b) = (2 * r * w, (2 * r + 1).min(h - 1) * w);
        out.extend((0..w).map(|i| (c[a + i] as u32 + c[b + i] as u32).div_ceil(2) as u16));
    }
    out
}

/// A P016 picture (`w` × `h`) as P216: each chroma row written twice.
pub(super) fn p016_to_p216(d: &[u16], w: usize, h: usize) -> Vec<u16> {
    let n = w * h;
    let mut out = vec![0; 2 * n];
    out[..n].copy_from_slice(&d[..n]);
    crate::frame::rows_twice(&d[n..], w, &mut out[n..]);
    out
}

/// The 16-bit picture `data` (P016 when `is_420`, else P216) as the frame to send, in the
/// layout wanted.
fn sixteen_bit(
    data: &[u16],
    is_420: bool,
    (w, h): (usize, usize),
    want_420: bool,
) -> idn_open_protocol::api::VideoFrame {
    use idn_open_protocol::api::VideoFrame as V;
    match (is_420, want_420) {
        (true, true) => V::p016(w, h, Arc::from(data)),
        (false, false) => V::p216(w, h, Arc::from(data)),
        (false, true) => V::p016(w, h, Arc::from(p216_to_p016(data, w, h))),
        (true, false) => V::p216(w, h, Arc::from(p016_to_p216(data, w, h))),
    }
}

/// A P216 (or P016, `is_420`) picture's planes apart: Y, Cb, Cr. (`w` even, as P216 has it.)
#[cfg(feature = "gpu")]
fn planes_apart(
    d: &[u16],
    is_420: bool,
    (w, h): (usize, usize),
) -> Vec<idn_open_protocol::shq::Plane16> {
    use idn_open_protocol::shq::Plane16;
    let (cw, ch) = (w / 2, if is_420 { h.div_ceil(2) } else { h });
    let (y, c) = d.split_at((w * h).min(d.len()));
    let (mut cb, mut cr) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    for [b, r] in c.as_chunks::<2>().0 {
        cb.push(*b);
        cr.push(*r);
    }
    let plane = |width, height, data| Plane16 {
        width,
        height,
        data,
    };
    vec![
        plane(w, h, y.to_vec()),
        plane(cw, ch, cb),
        plane(cw, ch, cr),
    ]
}

/// Whether an HDR program's picture that is on the GPU, 4:2:0 or not (`is_420`), is sent from
/// there, to an output that wants 4:2:0 or not (`want_420`): always where its samples aren't
/// here (`samples`), and where they are, when something takes it there (`taken`: receivers on this
/// machine, recorders and streams, each with all its bits).
#[cfg(feature = "gpu")]
fn from_gpu(samples: bool, (is_420, want_420): (bool, bool), taken: impl Fn() -> bool) -> bool {
    // In the other layout only for the frame after the feed changed: from memory, made the
    // one wanted. (4:2:2 where 4:2:0 is wanted goes as it is: every receiver takes it.)
    if samples {
        is_420 == want_420 && taken()
    } else {
        !is_420 || want_420
    }
}

/// The HDR program's picture `p` sent on `out`, stamped `stamps`, 4:2:0 when `want_420`: from
/// the GPU where it is there and that is of use, with its samples where they are here; else
/// from memory.
fn send_sixteen(
    out: &Output,
    p: Sixteen,
    size: (usize, usize),
    (tc, ts): (Option<i64>, Option<i64>),
    want_420: bool,
) {
    #[cfg(feature = "gpu")]
    if let Some(on_gpu) = &p.picture {
        let taken = || out.wants_gpu_pictures();
        if from_gpu(p.samples.is_some(), (p.is_420, want_420), taken) {
            let layout = match p.is_420 {
                true => Fourcc::Shq0,
                false => Fourcc::Shq2,
            };
            let precise = p
                .samples
                .as_deref()
                .map(|d| Arc::new(planes_apart(d, p.is_420, size)));
            let f = PlanarFrame {
                layout,
                width: size.0,
                height: size.1,
                planes: Arc::new(idn_open_protocol::picture::sizes_only(
                    &layout.plane_sizes(size.0, size.1),
                )),
                timestamp: ts,
                timecode: tc,
                own_clock: false,
                audio: None,
                coded: None,
                color: None,
            };
            let _ = out.send_planes_gpu_precise(f, precise, &on_gpu.buffer, &on_gpu.planes);
            return;
        }
    }
    // (Not read back, and not the layout wanted: that one frame isn't sent, rather than sent
    // as written. Nor one that is nowhere: nothing took the program as it was composed.)
    if let Some(data) = &p.samples {
        let mut v = sixteen_bit(data, p.is_420, size, want_420);
        (v.timecode, v.timestamp) = (tc, ts);
        let _ = out.send(v);
    }
}

impl HdrSender {
    /// (`alive` is let go once its thread has let go of `out`.)
    pub(super) fn new(
        out: Arc<Output>,
        transfer: idn_open_protocol::color::Transfer,
        alive: Alive,
    ) -> HdrSender {
        let slot: Arc<HdrSlot> = Arc::default();
        let rx_slot = slot.clone();
        // The jobs as they come, without those left out meanwhile.
        let rx = std::iter::from_fn(move || {
            let (m, cv) = &*rx_slot;
            let mut g = m.lock_ok();
            loop {
                if let Some(j) = g.jobs.pop_front() {
                    return Some(j);
                }
                if g.ended {
                    return None;
                }
                g = cv
                    .wait(g)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        });
        let spawned = std::thread::Builder::new()
            .name("idn-switcher-hdr".into())
            .spawn(move || {
                // (Let go in the other order: the output first.)
                let (_alive, out) = (alive, out);
                let conv = idn_open_protocol::color::to_hdr::ToHdr::new(transfer, 203.0);
                // A quarter of the cores (1080p PQ: 20 ms on four), at least two: bands
                // made on the library's worker pool and this thread (no thread started
                // per picture).
                let threads =
                    std::thread::available_parallelism().map_or(4, |n| (n.get() / 4).clamp(2, 8));
                for job in rx {
                    let (f, want_420) = match job {
                        HdrJob::Sixteen {
                            picture,
                            size,
                            stamps,
                            want_420,
                        } => {
                            send_sixteen(&out, picture, size, stamps, want_420);
                            continue;
                        }
                        HdrJob::Planes(f, want_420) => (f, want_420),
                    };
                    let (w, h) = (f.width, f.height);
                    let [y, cb, cr] =
                        [0, 1, 2].map(|k| f.planes.get(k).map(|p| &p.data[..]).unwrap_or(&[]));
                    let cw = w.div_ceil(2);
                    if y.len() < w * h || cb.len() < cw * h || cr.len() < cw * h {
                        continue;
                    }
                    let data = conv.picture(y, cb, cr, w, h, threads);
                    let mut v = sixteen_bit(&data, false, (w, h), want_420);
                    // Its memory for the next picture's.
                    idn_open_protocol::shq::Plane16 {
                        width: w,
                        height: 2 * h,
                        data,
                    }
                    .recycle();
                    (v.timecode, v.timestamp) = (f.timecode, f.timestamp);
                    let _ = out.send(v);
                }
            });
        if let Err(e) = spawned {
            idn_open_protocol::log::log(&format!(
                "switcher: the HDR program's sender didn't start ({e})"
            ));
        }
        let most = waiting_most();
        HdrSender { slot, most }
    }

    fn put(&self, j: HdrJob, recorded: bool) {
        let most = if recorded { self.most } else { 1 };
        (self.slot.0.lock_ok()).put(j, most, recorded, Instant::now());
        self.slot.1.notify_one();
    }

    /// The pictures left out so far.
    pub(super) fn left_out(&self) -> LeftOut {
        self.slot.0.lock_ok().left_out
    }

    /// A program composed in 8 bits (4:2:2), made HDR here; sent 4:2:0 when `want_420`.
    /// `recorded`: something takes every picture (a recording, a stream), so a few may wait.
    pub(super) fn send(&self, f: PlanarFrame, want_420: bool, recorded: bool) {
        self.put(HdrJob::Planes(f, want_420), recorded);
    }

    /// A program composed in HDR on the GPU; sent 4:2:0 when `want_420`. `recorded`: as
    /// [`send`](Self::send) has it.
    pub(super) fn send_hdr16(
        &self,
        picture: Sixteen,
        size: (usize, usize),
        stamps: (Option<i64>, Option<i64>),
        want_420: bool,
        recorded: bool,
    ) {
        let job = HdrJob::Sixteen {
            picture,
            size,
            stamps,
            want_420,
        };
        self.put(job, recorded);
    }
}

#[cfg(test)]
mod tests {
    use super::{LeftOut, Waiting, p016_to_p216, p216_to_p016, waiting_from};
    use std::time::{Duration, Instant};

    /// Not recorded, the newest picture replaces the one waiting; recorded, a few wait, and the
    /// oldest goes only for one more than that. Each left out is counted, those missing from a
    /// recording by themselves, with when the last one was.
    #[test]
    fn pictures_left_out_are_counted() {
        let t = Instant::now();
        let at = |n: u32| t + Duration::from_millis(u64::from(n));
        let mut w = Waiting::<u32>::default();
        w.put(1, 1, false, at(1));
        assert_eq!(w.left_out, LeftOut::default());
        w.put(2, 1, false, at(2));
        assert_eq!(w.jobs, [2]);
        let live = LeftOut {
            pictures: 1,
            ..LeftOut::default()
        };
        assert_eq!(w.left_out, live);
        for n in 3..=5 {
            w.put(n, 4, true, at(n));
        }
        assert_eq!(w.jobs, [2, 3, 4, 5]);
        assert_eq!(w.left_out, live, "room for all");
        w.put(6, 4, true, at(6));
        assert_eq!(w.jobs, [3, 4, 5, 6]);
        let recorded = LeftOut {
            pictures: 2,
            recorded: 1,
            recorded_at: Some(at(6)),
        };
        assert_eq!(w.left_out, recorded);
        // The recording stopped: what waits beside the newest is missing from nothing.
        w.put(7, 1, false, at(7));
        assert_eq!(w.jobs, [7]);
        assert_eq!(
            w.left_out,
            LeftOut {
                pictures: 6,
                ..recorded
            }
        );
    }

    #[test]
    fn how_many_wait_is_a_setting() {
        assert_eq!(waiting_from(None), 4);
        assert_eq!(waiting_from(Some("many")), 4);
        assert_eq!(waiting_from(Some(" 8 ")), 8);
        assert_eq!(waiting_from(Some("0")), 1);
        assert_eq!(waiting_from(Some("100")), 32);
    }

    /// An HDR program's recording gets every picture though one holds its sender's thread up
    /// while the next three come, in order, and none is counted as left out.
    #[test]
    fn a_recording_misses_no_picture_while_one_takes_long() {
        use super::{Alive, HdrSender, PlanarFrame, Plane};
        use idn_common::sync::LockOk as _;
        use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
        use std::sync::{Arc, Mutex, mpsc};
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .expect("a publisher");
        let out = Arc::new(Output::new(&publisher, OutputConfig::new("Hdr")).expect("an output"));
        let (came, seen) = mpsc::channel::<i64>();
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let _recorder = out.tap(move |f| {
            let _ = came.send(f.timecode);
            // The first holds the thread until the test lets it go on.
            let waits = gate.lock_ok();
            let _ = waits.recv();
        });
        let transfer = idn_open_protocol::color::Transfer::Pq;
        let sender = HdrSender::new(out.clone(), transfer, Alive::default());
        let plane = |width: usize, v: u8| Plane {
            width,
            height: 36,
            data: vec![v; width * 36],
        };
        let picture = |n: i64| PlanarFrame {
            width: 64,
            height: 36,
            planes: Arc::new(vec![plane(64, 235), plane(32, 128), plane(32, 128)]),
            timecode: Some(n),
            timestamp: Some(n),
            ..Default::default()
        };
        let next = || {
            seen.recv_timeout(Duration::from_secs(10))
                .expect("recorded")
        };
        sender.send(picture(1), false, true);
        assert_eq!(next(), 1);
        for n in 2..=4 {
            sender.send(picture(n), false, true);
        }
        for _ in 0..4 {
            go.send(()).expect("the recorder is there");
        }
        assert_eq!([next(), next(), next()], [2, 3, 4]);
        assert_eq!(sender.left_out(), LeftOut::default());
        drop(go);
    }

    /// P216 to P016 averages each pair of chroma rows, rounded up (the last of an odd
    /// height alone), and keeps luma; P016 to P216 writes each row twice, so a P016
    /// picture goes up and down again unchanged.
    #[test]
    fn sixteen_bit_chroma_down_and_up() {
        let (w, h) = (4usize, 3usize);
        let mut d: Vec<u16> = (0..12).collect();
        // Chroma rows (interleaved Cb, Cr): 1000.., 2001.., 3000..
        for r in 0..h as u16 {
            d.extend((0..w as u16).map(|i| 1000 * (r + 1) + i + (r % 2)));
        }
        let down = p216_to_p016(&d, w, h);
        assert_eq!(down.len(), w * h + w * 2);
        assert_eq!(&down[..12], &d[..12]);
        // (1000 + 2001) / 2 rounded up = 1501; then 1502, 1503, 1504.
        assert_eq!(&down[12..16], &[1501, 1502, 1503, 1504]);
        assert_eq!(&down[16..20], &d[20..24]);
        let up = p016_to_p216(&down, w, h);
        assert_eq!(up.len(), 2 * w * h);
        assert_eq!(&up[12..16], &up[16..20]);
        assert_eq!(&up[20..24], &down[16..20]);
        assert_eq!(p216_to_p016(&up, w, h), down);
    }

    /// An HDR program's picture on the GPU goes from there wherever something takes it there, a
    /// recorder as well as a receiver; from memory where nothing does, or for the one frame in
    /// the other layout; and one that isn't in memory never as if it were.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_picture_on_the_gpu_goes_from_there_where_it_is_taken() {
        use super::from_gpu;
        for same in [false, true] {
            assert!(from_gpu(true, (same, same), || true));
            assert!(!from_gpu(true, (same, same), || false));
            assert!(!from_gpu(true, (same, !same), || true));
            assert!(from_gpu(false, (same, same), || false));
        }
        assert!(from_gpu(false, (false, true), || false), "4:2:2 fits all");
        assert!(!from_gpu(false, (true, false), || true));
    }

    /// A recorder that takes pictures on the GPU gets an HDR program's there with its 16 bits,
    /// with its samples in this memory or without.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_recorder_gets_the_programs_16_bits_on_the_gpu() {
        use super::{Sixteen, send_sixteen};
        use idn_common::sync::LockOk as _;
        use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
        use idn_open_protocol::gpu::{GpuPicture, open_device, slot_layout};
        use idn_open_protocol::picture::{Depth, PictureDesc};
        use idn_open_protocol::shq::Fourcc;
        use std::sync::{Arc, Mutex};
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(hand) = open_device("hdr sender test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let out = Output::new(&publisher, OutputConfig::new("HDR recorded")).unwrap();
        out.use_gpu(Some(hand.clone()));
        type Came = Vec<(Option<GpuPicture>, bool)>;
        let came: Arc<Mutex<Came>> = Arc::default();
        let note = came.clone();
        let _tap = out.tap_gpu_precise_while(
            || true,
            move |f| {
                let all = (f.gpu.clone(), f.precise.is_some());
                note.lock_ok().push(all);
            },
        );
        let (w, h) = (64usize, 36usize);
        let desc = PictureDesc::sixteen(Fourcc::Shq2, w as u32, h as u32, 16);
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), desc.depth);
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let data = 0x6481u16.to_le_bytes().repeat(bytes as usize / 2);
        hand.queue.write_buffer(&buffer, 0, &data);
        let picture = GpuPicture::new(Arc::new(buffer), planes, desc);
        for samples in [None, Some(vec![0x6481u16; 2 * w * h])] {
            let here = samples.is_some();
            let p = Sixteen {
                samples,
                picture: Some(picture.clone()),
                is_420: false,
            };
            send_sixteen(&out, p, (w, h), (None, None), false);
            let got = std::mem::take(&mut *came.lock_ok());
            let [(Some(g), precise)] = &got[..] else {
                panic!("one picture, on the GPU (samples here: {here})");
            };
            assert_eq!((g.desc.depth, *precise), (Depth::Sixteen, here));
            let read = g.read_planes16_kept(&hand, &Default::default()).unwrap();
            assert!(read.iter().flatten().all(|&v| v == 0x6481));
        }
    }

    /// The planes taken apart are those the frame's layout asks for, sample for sample.
    #[cfg(feature = "gpu")]
    #[test]
    fn sixteen_bit_planes_apart() {
        use super::Fourcc;
        let (w, h) = (4usize, 3usize);
        for (is_420, layout, rows) in [(false, Fourcc::Shq2, 3), (true, Fourcc::Shq0, 2)] {
            let d: Vec<u16> = (0..(w * h + w * rows) as u16).collect();
            let p = super::planes_apart(&d, is_420, (w, h));
            let sizes: Vec<_> = p.iter().map(|p| (p.width, p.height)).collect();
            assert_eq!(sizes, layout.plane_sizes(w, h));
            assert!(p.iter().all(|p| p.data.len() == p.width * p.height));
            assert_eq!(p[0].data, d[..12]);
            assert_eq!(&p[1].data[..3], &[12, 14, 16]);
            assert_eq!(&p[2].data[..3], &[13, 15, 17]);
        }
    }
}
