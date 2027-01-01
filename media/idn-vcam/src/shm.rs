//! The pictures' way from `idn-display` (the user's session) to the media source (inside
//! Windows' Frame Server, another session): a named shared memory the source makes for the
//! session at the screen, open to that session's user alone ([`name`]). (One for every
//! interactive user let another signed-in user watch or replace the camera's pictures.)
//!
//! Layout (little-endian): a 64-byte header — `IDNV`, version 1, width, height, pictures a
//! second (u32 each), 4 bytes free, a sequence number (u64: odd while a picture is being
//! written), the writer's clock when it last wrote (`GetTickCount64`, ms, u64) — then one
//! NV12 picture (`width × height × 3 / 2` bytes).

use idn_open_protocol::shq::Plane;
use std::sync::atomic::{AtomicU64, Ordering, fence};

/// The shared memory of Windows session `session` (the `Global\` namespace: across
/// sessions; the media source makes it, the session's idn-display writes it). A camera with
/// a class id of its own has a memory of its own.
pub fn name(session: u32) -> String {
    name_for(crate::CLSID_U128, session)
}

fn name_for(clsid: u128, session: u32) -> String {
    if clsid == crate::settings::DEFAULT_CLSID {
        format!("Global\\IDNCamera-v2-S{session}")
    } else {
        format!("Global\\IDNCamera-v2-{clsid:032X}-S{session}")
    }
}
pub const MAGIC: [u8; 4] = *b"IDNV";
pub const VERSION: u32 = 1;
pub const HEADER: usize = 64;
/// The camera's size and rate (what apps are offered).
pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const FPS: u32 = 30;
/// A writer silent this long: black.
pub const STALE_MS: u64 = 2000;

/// Header offsets.
pub const OFF_WIDTH: usize = 8;
pub const OFF_HEIGHT: usize = 12;
pub const OFF_FPS: usize = 16;
pub const OFF_SEQ: usize = 24;
pub const OFF_WRITTEN: usize = 32;

/// The whole size for `w × h`.
pub fn size(w: u32, h: u32) -> usize {
    HEADER + nv12_len(w, h)
}

pub fn nv12_len(w: u32, h: u32) -> usize {
    (w as usize * h as usize) * 3 / 2
}

/// A header for a camera of `w × h` at `fps`.
pub fn header(w: u32, h: u32, fps: u32) -> [u8; HEADER] {
    let mut b = [0u8; HEADER];
    b[0..4].copy_from_slice(&MAGIC);
    b[4..8].copy_from_slice(&VERSION.to_le_bytes());
    b[OFF_WIDTH..OFF_WIDTH + 4].copy_from_slice(&w.to_le_bytes());
    b[OFF_HEIGHT..OFF_HEIGHT + 4].copy_from_slice(&h.to_le_bytes());
    b[OFF_FPS..OFF_FPS + 4].copy_from_slice(&fps.to_le_bytes());
    b
}

/// Black NV12.
pub fn black(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::new();
    black_into(w, h, &mut v);
    v
}

/// [`black`] into a buffer kept from an earlier picture: every byte is written.
fn black_into(w: u32, h: u32, out: &mut Vec<u8>) {
    let y = w as usize * h as usize;
    out.clear();
    out.resize(y, 16);
    out.resize(y * 3 / 2, 128);
}

/// Packs Y'CbCr planes (any subsampling) as NV12 of `w × h` (even): fitted with the aspect
/// kept, centred, black around; nearest samples. Into `out`, a buffer kept from picture to
/// picture: nothing of what it held stays.
pub fn pack_nv12(planes: &[Plane], w: u32, h: u32, out: &mut Vec<u8>) {
    let (w, h) = (w as usize & !1, h as usize & !1);
    black_into(w as u32, h as u32, out);
    let [y, cb, cr] = match planes {
        [y, cb, cr, ..] if y.width > 0 && y.height > 0 && cb.width > 0 && cb.height > 0 => {
            [y, cb, cr]
        }
        _ => return,
    };
    let lb = idn_open_protocol::scale::Letterbox::fit(y.width, y.height, w, h, 2);
    for row in 0..lb.h {
        let sy = lb.src_y(row);
        let dst = (lb.y + row) * w + lb.x;
        for col in 0..lb.w {
            out[dst + col] = y.data[sy * y.width + lb.src_x(col)];
        }
    }
    let uv = w * h;
    for row in 0..lb.h / 2 {
        let sy = lb.src_y(row * 2);
        let cy = sy * cb.height / y.height;
        let dst = uv + ((lb.y / 2 + row) * w) + lb.x;
        for col in 0..lb.w / 2 {
            let sx = lb.src_x(col * 2);
            let cx = sx * cb.width / y.width;
            out[dst + col * 2] = cb.data[cy * cb.width + cx];
            out[dst + col * 2 + 1] = cr.data[cy * cr.width + cx];
        }
    }
}

/// Writes one NV12 picture (what of it fits the memory) as the newest one. `now_ms` is the
/// clock [`read`] looks at (`GetTickCount64`), asked once the picture is there.
///
/// # Safety
///
/// `view` points at `len` bytes ([`HEADER`] at least), 8-aligned, readable and writable and
/// mapped for the whole call; they are written elsewhere only by this function, by one
/// writer at a time.
pub unsafe fn write(view: *mut u8, len: usize, nv12: &[u8], now_ms: impl FnOnce() -> u64) {
    // SAFETY: the caller's promise: the header's two numbers are in the view and aligned,
    // and no more than `len` bytes are written.
    unsafe {
        let seq = &*(view.add(OFF_SEQ) as *const AtomicU64);
        let written = &*(view.add(OFF_WRITTEN) as *const AtomicU64);
        // Odd while writing, set rather than counted: a writer killed mid-picture
        // leaves it odd, and the next one (the same mapping, kept open by the
        // camera) would otherwise flip what odd means.
        let odd = seq.load(Ordering::Relaxed) | 1;
        seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        let n = nv12.len().min(len - HEADER);
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), view.add(HEADER), n);
        seq.store(odd + 1, Ordering::Release);
        written.store(now_ms(), Ordering::Release);
    }
}

/// The newest picture into `out` (NV12 of the camera's size): `None` if there is none
/// (no writer, or none for [`STALE_MS`] by the clock `now_ms`); `Some(false)` if every try
/// met a picture being written (`out` then holds a torn copy: the caller keeps its last
/// one).
///
/// # Safety
///
/// `view` as for [`write`], which may write it meanwhile.
pub unsafe fn read(
    view: *const u8,
    len: usize,
    out: &mut [u8],
    now_ms: impl FnOnce() -> u64,
) -> Option<bool> {
    // SAFETY: the caller's promise: the header's two numbers are in the view and aligned,
    // and no more than `len` bytes are read.
    unsafe {
        let seq = &*(view.add(OFF_SEQ) as *const AtomicU64);
        let written = &*(view.add(OFF_WRITTEN) as *const AtomicU64);
        let w = written.load(Ordering::Acquire);
        if w == 0 || now_ms().saturating_sub(w) > STALE_MS {
            return None;
        }
        let n = out.len().min(len - HEADER);
        for _ in 0..3 {
            let a = seq.load(Ordering::Acquire);
            if a % 2 == 1 {
                std::thread::yield_now();
                continue;
            }
            std::ptr::copy_nonoverlapping(view.add(HEADER), out.as_mut_ptr(), n);
            // The copy's reads before the check (a seqlock reader's fence: ARM64 may
            // otherwise let a torn copy pass).
            fence(Ordering::Acquire);
            if seq.load(Ordering::Relaxed) == a {
                return Some(true);
            }
        }
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    /// The shared memory without Windows: 8-aligned memory of this process, used through a
    /// pointer from several threads as the two programs use theirs.
    struct Memory {
        view: *mut u8,
        len: usize,
        _kept: Vec<u64>,
    }

    // SAFETY: the memory is used only through `write` and `read`, whose rules the tests
    // keep (one writer at a time).
    unsafe impl Sync for Memory {}

    impl Memory {
        fn new(w: u32, h: u32) -> Memory {
            let len = size(w, h);
            let mut kept = vec![0u64; len.div_ceil(8)];
            let view = kept.as_mut_ptr() as *mut u8;
            let head = header(w, h, FPS);
            // SAFETY: `kept` holds `len` bytes, the header the first of them.
            unsafe { std::ptr::copy_nonoverlapping(head.as_ptr(), view, HEADER) };
            Memory {
                view,
                len,
                _kept: kept,
            }
        }

        fn write(&self, nv12: &[u8], now: u64) {
            // SAFETY: `len` bytes, 8-aligned, alive as long as `self`; one writer.
            unsafe { write(self.view, self.len, nv12, || now) }
        }

        fn read(&self, out: &mut [u8], now: u64) -> Option<bool> {
            // SAFETY: as above.
            unsafe { read(self.view, self.len, out, || now) }
        }

        fn seq(&self) -> &AtomicU64 {
            // SAFETY: in the header, 8-aligned.
            unsafe { &*(self.view.add(OFF_SEQ) as *const AtomicU64) }
        }
    }

    /// Picture `n` of a test: its number all over.
    fn numbered(n: u64, len: usize) -> Vec<u8> {
        n.to_le_bytes().into_iter().cycle().take(len).collect()
    }

    /// The number of a picture made by [`numbered`]; none if it is of two pictures.
    fn number(picture: &[u8]) -> Option<u64> {
        let all = picture.as_chunks::<8>().0;
        let first = all.first()?;
        all.iter()
            .all(|c| c == first)
            .then(|| u64::from_le_bytes(*first))
    }

    /// A writer and a reader on the same memory, each on its own thread and as fast as it
    /// can: every picture read is a whole one and never older than the one before; the
    /// last one written is the one read after. A reader there first sees none.
    #[test]
    fn a_reader_never_sees_a_torn_or_an_older_picture() {
        const WHOLE: usize = 200;
        let (w, h) = (320, 180);
        let len = nv12_len(w, h);
        let memory = Memory::new(w, h);
        let (looked, enough) = (AtomicBool::new(false), AtomicBool::new(false));
        let end = Instant::now() + Duration::from_secs(30);
        let (last, whole) = std::thread::scope(|s| {
            let writer = s.spawn(|| {
                while !looked.load(Ordering::Acquire) && Instant::now() < end {
                    std::thread::yield_now();
                }
                let mut n = 0u64;
                while !enough.load(Ordering::Acquire) && Instant::now() < end {
                    n += 1;
                    memory.write(&numbered(n, len), 1000);
                }
                n
            });
            let reader = s.spawn(|| {
                let mut out = vec![0u8; len];
                let first = memory.read(&mut out, 1000);
                looked.store(true, Ordering::Release);
                let (mut newest, mut whole, mut wrong) = (0, 0, None);
                while whole < WHOLE && wrong.is_none() && Instant::now() < end {
                    if memory.read(&mut out, 1000) != Some(true) {
                        continue;
                    }
                    match number(&out) {
                        Some(n) if n >= newest && n > 0 => (newest, whole) = (n, whole + 1),
                        other => wrong = Some((other, newest)),
                    }
                }
                // (Before any assertion: the writer ends whatever was found.)
                enough.store(true, Ordering::Release);
                assert_eq!(first, None, "nothing written yet");
                assert_eq!(
                    wrong, None,
                    "a torn or older picture, and the newest before"
                );
                whole
            });
            let whole = reader.join().expect("the reader");
            (writer.join().expect("the writer"), whole)
        });
        assert_eq!(whole, WHOLE, "whole pictures read in the time");
        let mut out = vec![0u8; len];
        assert_eq!(memory.read(&mut out, 1000), Some(true));
        assert_eq!(number(&out), Some(last), "the newest wins");
    }

    #[test]
    fn a_silent_writer_is_none() {
        let memory = Memory::new(4, 2);
        let mut out = vec![0u8; nv12_len(4, 2)];
        assert_eq!(memory.read(&mut out, 5000), None, "no writer yet");
        memory.write(&[9; 12], 5000);
        assert_eq!(memory.read(&mut out, 5000 + STALE_MS), Some(true));
        assert_eq!(out, [9; 12]);
        assert_eq!(memory.read(&mut out, 5001 + STALE_MS), None);
        // Back again; the reader's clock looked at before the writer's isn't stale.
        memory.write(&[8; 12], 9000);
        assert_eq!(memory.read(&mut out, 8999), Some(true));
        assert_eq!(out, [8; 12]);
    }

    /// A writer that ended in the middle of a picture: no picture is taken from it, and the
    /// next writer's are.
    #[test]
    fn a_writer_killed_in_a_picture_leaves_nothing_wrong() {
        let memory = Memory::new(4, 2);
        let mut out = vec![0u8; nv12_len(4, 2)];
        memory.write(&[1; 12], 1000);
        let half = memory.seq().load(Ordering::Relaxed) | 1;
        memory.seq().store(half, Ordering::Relaxed);
        assert_eq!(memory.read(&mut out, 1000), Some(false));
        memory.write(&[2; 12], 1000);
        assert_eq!(memory.seq().load(Ordering::Relaxed), half + 1);
        assert_eq!(memory.read(&mut out, 1000), Some(true));
        assert_eq!(out, [2; 12]);
    }

    /// A picture larger or smaller than the memory's: what fits, nothing past the end.
    #[test]
    fn no_more_than_fits_is_copied() {
        let memory = Memory::new(4, 2);
        memory.write(&[3; 40], 1000);
        let mut out = vec![0u8; 20];
        assert_eq!(memory.read(&mut out, 1000), Some(true));
        assert_eq!(out[..12], [3; 12]);
        assert_eq!(out[12..], [0; 8]);
        memory.write(&[4; 6], 1000);
        assert_eq!(memory.read(&mut out, 1000), Some(true));
        assert_eq!(out[..12], [4, 4, 4, 4, 4, 4, 3, 3, 3, 3, 3, 3]);
    }

    fn plane(w: usize, h: usize, f: impl Fn(usize, usize) -> u8) -> Plane {
        Plane {
            width: w,
            height: h,
            data: (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .map(|(x, y)| f(x, y))
                .collect(),
        }
    }

    fn packed(planes: &[Plane], w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        pack_nv12(planes, w, h, &mut out);
        out
    }

    #[test]
    fn a_buffer_used_again_holds_nothing_of_the_last_picture() {
        let picture = |w: usize, h: usize| {
            let c = plane(w / 2, h, |x, y| (x * 3 + y) as u8);
            [plane(w, h, |x, y| (x + y * 5) as u8), c.clone(), c]
        };
        let mut out = Vec::new();
        // Filling the camera, then letterboxed, smaller, none.
        pack_nv12(&picture(16, 16), 16, 16, &mut out);
        for (p, w, h) in [
            (&picture(16, 4)[..], 16, 16),
            (&picture(4, 16)[..], 16, 16),
            (&picture(8, 4)[..], 8, 8),
            (&[][..], 16, 16),
        ] {
            pack_nv12(p, w, h, &mut out);
            assert_eq!(out, packed(p, w, h));
        }
    }

    #[test]
    fn each_class_id_has_its_own_memory() {
        let ours = crate::settings::DEFAULT_CLSID;
        assert_eq!(name_for(ours, 3), "Global\\IDNCamera-v2-S3");
        // Another's: its whole id in it, zeros in front kept.
        assert_eq!(
            name_for(0x00000001_0002_0003_0004_00000000000a, 3),
            "Global\\IDNCamera-v2-0000000100020003000400000000000A-S3"
        );
        assert_ne!(name_for(1, 3), name_for(2, 3));
        assert_ne!(name_for(1, 3), name_for(1, 4));
    }

    #[test]
    fn the_header_and_black() {
        let h = header(1920, 1080, 30);
        assert_eq!(&h[0..4], b"IDNV");
        assert_eq!(
            u32::from_le_bytes(h[OFF_WIDTH..OFF_WIDTH + 4].try_into().unwrap()),
            1920
        );
        assert_eq!(size(4, 2), 64 + 12);
        assert_eq!(
            black(4, 2),
            vec![16, 16, 16, 16, 16, 16, 16, 16, 128, 128, 128, 128]
        );
    }

    #[test]
    fn a_422_picture_as_nv12() {
        let y = plane(4, 2, |x, y| (50 + x + 10 * y) as u8);
        let cb = plane(2, 2, |x, y| (100 + x + 2 * y) as u8);
        let cr = plane(2, 2, |x, y| (200 + x + 2 * y) as u8);
        let out = packed(&[y, cb, cr], 4, 2);
        // Y as it is; one CbCr row (4:2:0) from the first chroma row, interleaved.
        assert_eq!(
            out,
            vec![50, 51, 52, 53, 60, 61, 62, 63, 100, 200, 101, 201]
        );
    }

    #[test]
    fn letterboxed_into_the_camera() {
        // 2:1 into 4:4: two rows of picture; NV12 starts it on an even row (here 0).
        let y = plane(4, 2, |_, _| 99);
        let c = plane(2, 1, |_, _| 77);
        let out = packed(&[y, c.clone(), c], 4, 4);
        assert_eq!(&out[..8], &[99; 8]);
        assert_eq!(&out[8..16], &[16; 8]);
        assert_eq!(&out[16..20], &[77, 77, 77, 77]);
        assert_eq!(&out[20..24], &[128; 4]);
        // Wider than the camera (8×4 into 4×8 → 4×2): bars above and below, on even rows.
        let y = plane(8, 4, |_, _| 99);
        let c = plane(4, 4, |_, _| 77);
        let out = packed(&[y, c.clone(), c], 4, 8);
        assert_eq!(&out[..8], &[16; 8]);
        assert_eq!(&out[8..12], &[99; 4]);
    }
}
