//! The HDR program's sender (R.24, idn-switcher.md §S.34): its pictures made BT.2100 on
//! the CPU, or taken as the GPU composed them (P216 or P016), and sent with their stamps,
//! 4:2:2 or 4:2:0 as the program output takes them (§S.2a).

use super::*;

/// An HDR program's sender (R.24 stage 1): each picture (8-bit BT.709 4:2:2, as composed)
/// made BT.2100 PQ or HLG, 16-bit (`color::to_hdr`), on this thread, and sent as P216
/// with its stamps, or as P016 (each pair of chroma rows averaged, rounded up) while the
/// output takes 4:2:0. A picture that comes while one is being made replaces the waiting
/// one (late, as a late frame clock skips).
pub(super) struct HdrSender {
    /// The waiting job (the newest replaces it) and whether to end; the thread's wake-up.
    slot: Arc<HdrSlot>,
}

impl Drop for HdrSender {
    fn drop(&mut self) {
        self.slot.0.lock_ok().1 = true;
        self.slot.1.notify_one();
    }
}

/// The HDR sender's waiting job and whether to end, and its wake-up.
type HdrSlot = (std::sync::Mutex<(Option<HdrJob>, bool)>, std::sync::Condvar);

/// A picture for the HDR program's sender: composed in 8 bits (made HDR there), or in HDR
/// on the GPU already (P216, or P016 when `is_420`; its size and stamps); each with
/// whether it goes out 4:2:0 (`want_420`).
pub(super) enum HdrJob {
    Planes(PlanarFrame, bool),
    Sixteen {
        data: Vec<u16>,
        is_420: bool,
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

impl HdrSender {
    /// (`alive` is let go once its thread has let go of `out`.)
    pub(super) fn new(
        out: Arc<Output>,
        transfer: idn_open_protocol::color::Transfer,
        alive: Alive,
    ) -> HdrSender {
        let slot: Arc<HdrSlot> = Arc::default();
        let rx_slot = slot.clone();
        // The jobs as they come, the newest only when one is being made meanwhile.
        let rx = std::iter::from_fn(move || {
            let (m, cv) = &*rx_slot;
            let mut g = m.lock_ok();
            loop {
                if let Some(j) = g.0.take() {
                    return Some(j);
                }
                if g.1 {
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
                            data,
                            is_420,
                            size,
                            stamps: (tc, ts),
                            want_420,
                        } => {
                            let mut v = sixteen_bit(&data, is_420, size, want_420);
                            (v.timecode, v.timestamp) = (tc, ts);
                            let _ = out.send(v);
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
        HdrSender { slot }
    }

    fn put(&self, j: HdrJob) {
        self.slot.0.lock_ok().0 = Some(j);
        self.slot.1.notify_one();
    }

    /// A program composed in 8 bits (4:2:2), made HDR here; sent 4:2:0 when `want_420`.
    pub(super) fn send(&self, f: PlanarFrame, want_420: bool) {
        self.put(HdrJob::Planes(f, want_420));
    }

    /// A program composed in HDR on the GPU (P016 when `is_420`, else P216); sent 4:2:0
    /// when `want_420`.
    pub(super) fn send_hdr16(
        &self,
        data: Vec<u16>,
        is_420: bool,
        size: (usize, usize),
        stamps: (Option<i64>, Option<i64>),
        want_420: bool,
    ) {
        self.put(HdrJob::Sixteen {
            data,
            is_420,
            size,
            stamps,
            want_420,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{p016_to_p216, p216_to_p016};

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
}
