//! Frames and packets: owned AVFrames and AVPackets, and frames that look at pictures or hand them on.

use super::*;
use idn_open_protocol::shq::{Plane, Plane16};

/// Frames an encoder keeps beside the one it writes ([`Frame::write_anew`]), at most.
/// Where more are held at a time, each picture gets a new one.
const SPARE_FRAMES: usize = 4;

/// An owned AVFrame.
pub struct Frame(pub *mut ff::AVFrame);

// SAFETY: an AVFrame owned by this value; FFmpeg's frames have no thread affinity.
unsafe impl Send for Frame {}

impl Frame {
    pub fn new() -> io::Result<Self> {
        // SAFETY: a plain allocation, checked for null.
        let f = unsafe { ff::av_frame_alloc() };
        if f.is_null() {
            return Err(io::Error::other("out of memory"));
        }
        Ok(Frame(f))
    }

    /// A frame of `format` and size with its own buffers.
    pub fn alloc(w: usize, h: usize, format: ff::AVPixelFormat) -> io::Result<Self> {
        Frame::with_buffers((w as c_int, h as c_int), format as c_int)
    }

    fn with_buffers((w, h): (c_int, c_int), format: c_int) -> io::Result<Self> {
        let f = Frame::new()?;
        // SAFETY: a new frame of ours, its buffers allocated by FFmpeg for the size and format set.
        unsafe {
            (*f.0).format = format;
            (*f.0).width = w;
            (*f.0).height = h;
            check(ff::av_frame_get_buffer(f.0, 0), "frame buffer")?;
        }
        Ok(f)
    }

    /// A new frame of this one's format and size, its samples not set.
    fn another(&self) -> io::Result<Self> {
        // SAFETY: plain fields of a frame of ours.
        let (size, format) = unsafe {
            let f = &*self.0;
            ((f.width, f.height), f.format)
        };
        Frame::with_buffers(size, format)
    }

    /// Whether nobody else holds this frame's buffers: they may be written.
    fn is_writable(&self) -> bool {
        // SAFETY: a frame of ours.
        unsafe { ff::av_frame_is_writable(self.0) > 0 }
    }

    /// Makes this a frame that may be written anew, whole: itself, or, while an encoder or an
    /// upload still holds its buffers, one of `spare`, or a new one. Nothing is copied, as
    /// [`make_writable`](Self::make_writable) does: what was in it is lost.
    pub fn write_anew(&mut self, spare: &mut Vec<Frame>) -> io::Result<()> {
        if self.is_writable() {
            return Ok(());
        }
        if let Some(free) = spare.iter_mut().find(|f| f.is_writable()) {
            std::mem::swap(self, free);
            return Ok(());
        }
        let held = std::mem::replace(self, self.another()?);
        // (One let go here lives on with whoever holds it.)
        if spare.len() >= SPARE_FRAMES {
            spare.remove(0);
        }
        spare.push(held);
        Ok(())
    }

    /// An I420 frame (planar 4:2:0) in system memory.
    pub fn i420(w: usize, h: usize) -> io::Result<Self> {
        Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_YUV420P)
    }

    /// An NV12 frame (chroma interleaved 4:2:0) in system memory.
    pub fn nv12(w: usize, h: usize) -> io::Result<Self> {
        Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_NV12)
    }

    /// A P010 frame (10 bits in the top of 16, chroma interleaved 4:2:0): an HDR picture
    /// for an encoder (R.24).
    pub fn p010(w: usize, h: usize) -> io::Result<Self> {
        Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_P010LE)
    }

    /// Makes the buffers this frame's own (an encoder may still hold the last ones).
    pub fn make_writable(&mut self) -> io::Result<()> {
        // SAFETY: a frame of ours.
        check(unsafe { ff::av_frame_make_writable(self.0) }, "frame").map(|_| ())
    }

    /// Plane `i`'s rows: (pointer, stride).
    pub fn plane(&self, i: usize) -> (*mut u8, usize) {
        // SAFETY: a frame of ours; `data` and `linesize` are fixed arrays (`i` bounds-checked).
        unsafe { ((*self.0).data[i], (*self.0).linesize[i] as usize) }
    }

    /// An AVFrame looking at our planes (no copy): valid while `planes` lives.
    pub fn view(planes: &[Plane], format: ff::AVPixelFormat) -> io::Result<Self> {
        Frame::view_of(planes, format)
    }

    /// A view of 16-bit planes (Y, Cb, Cr; `format` a 16-bit planar one), as [`view`](Self::view).
    pub fn view16(planes: &[Plane16], format: ff::AVPixelFormat) -> io::Result<Self> {
        Frame::view_of(planes, format)
    }

    fn view_of<P: Samples>(planes: &[P], format: ff::AVPixelFormat) -> io::Result<Self> {
        if planes.len() < 3 {
            return Err(io::Error::other("a picture needs three planes"));
        }
        planes_fit(
            format,
            &planes
                .iter()
                .map(|p| (p.size().0, p.size().1, p.samples().len()))
                .collect::<Vec<_>>(),
        )?;
        let f = Frame::new()?;
        // SAFETY: fields of a frame of ours; the plane pointers are only stored (the caller
        // keeps `planes` alive while the view is used, as documented).
        unsafe {
            let fr = &mut *f.0;
            fr.format = format as c_int;
            fr.width = planes[0].size().0 as c_int;
            fr.height = planes[0].size().1 as c_int;
            for (i, p) in planes.iter().take(3).enumerate() {
                fr.data[i] = p.samples().as_ptr() as *mut u8;
                fr.linesize[i] = (p.size().0 * std::mem::size_of::<P::S>()) as c_int;
            }
        }
        Ok(f)
    }

    /// Plane `i` of a planar 8-bit frame as one of ours (`w` × `h` samples).
    pub fn to_plane(&self, i: usize, w: usize, h: usize) -> Plane {
        self.plane_of(i, w, h)
    }

    /// Plane `i` of a planar 16-bit frame as one of ours (`w` × `h` samples).
    pub fn to_plane16(&self, i: usize, w: usize, h: usize) -> Plane16 {
        self.plane_of(i, w, h)
    }

    fn plane_of<P: Samples>(&self, i: usize, w: usize, h: usize) -> P {
        let (p, stride) = self.plane(i);
        let mut data = Vec::with_capacity(w * h);
        for r in 0..h {
            // SAFETY: row r of the plane, w samples (the size the caller allocated the frame
            // with; 16-bit ones aligned: FFmpeg's buffers).
            data.extend_from_slice(unsafe {
                std::slice::from_raw_parts(p.add(r * stride) as *const P::S, w)
            });
        }
        P::make(w, h, data)
    }
}

/// A plane of ours, 8 or 16 bits a sample: for views of planes and copies out of frames.
trait Samples {
    type S: Copy;
    fn size(&self) -> (usize, usize);
    fn samples(&self) -> &[Self::S];
    fn make(width: usize, height: usize, data: Vec<Self::S>) -> Self;
}

impl Samples for Plane {
    type S = u8;
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn samples(&self) -> &[u8] {
        &self.data
    }
    fn make(width: usize, height: usize, data: Vec<u8>) -> Self {
        Plane {
            width,
            height,
            data,
        }
    }
}

impl Samples for Plane16 {
    type S = u16;
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn samples(&self) -> &[u16] {
        &self.data
    }
    fn make(width: usize, height: usize, data: Vec<u16>) -> Self {
        Plane16 {
            width,
            height,
            data,
        }
    }
}

/// The FFmpeg pixel format of planes laid out as `layout`.
pub fn planar_format(layout: idn_open_protocol::shq::Fourcc) -> ff::AVPixelFormat {
    use idn_open_protocol::shq::Fourcc;
    match layout {
        Fourcc::Shq0 => ff::AVPixelFormat::AV_PIX_FMT_YUV420P,
        Fourcc::Shq4 | Fourcc::Shq9 => ff::AVPixelFormat::AV_PIX_FMT_YUV444P,
        Fourcc::Shq2 | Fourcc::Shq7 => ff::AVPixelFormat::AV_PIX_FMT_YUV422P,
    }
}

/// Whether planes of these (width, height, samples) hold a picture of `format` as big as the
/// first: swscale reads what the format says is there, so a short plane (a picture from the
/// network) would have it read past the end.
fn planes_fit(format: ff::AVPixelFormat, planes: &[(usize, usize, usize)]) -> io::Result<()> {
    // SAFETY: a descriptor lookup (static; null for an unknown format, checked).
    let d = unsafe { ff::av_pix_fmt_desc_get(format) };
    if d.is_null() {
        return Err(io::Error::other("an unknown pixel format"));
    }
    // SAFETY: checked non-null; FFmpeg's static table.
    let (cw, ch) = unsafe { ((*d).log2_chroma_w, (*d).log2_chroma_h) };
    let (w, h) = (planes[0].0, planes[0].1);
    let ok = planes
        .iter()
        .take(3)
        .enumerate()
        .all(|(i, &(pw, ph, len))| {
            let (need_w, need_h) = if i == 0 {
                (w, h)
            } else {
                (w.div_ceil(1 << cw), h.div_ceil(1 << ch))
            };
            pw >= need_w && ph >= need_h && pw.checked_mul(ph).is_some_and(|n| len >= n)
        });
    if ok && w > 0 && h > 0 {
        Ok(())
    } else {
        Err(io::Error::other(
            "the planes are smaller than the picture's format needs",
        ))
    }
}

/// A picture's Y'CbCr as IDN says it, (full range, matrix: `bt_709`, `bt_601` or
/// `bt_2020`), from FFmpeg's range and colour space as integers (range 1 limited, 2 full;
/// space 1 BT.709, 5–7 BT.601, 9 and 10 BT.2020) and its pixel format: JPEG's `yuvj`
/// formats are full range whatever the frame says. `None`: not said. The one mapping for
/// the decoders and the file player.
pub fn ycbcr_colour(
    range: c_int,
    space: c_int,
    format: ff::AVPixelFormat,
) -> (Option<bool>, Option<&'static str>) {
    use ff::AVPixelFormat::*;
    let jpeg = matches!(
        format,
        AV_PIX_FMT_YUVJ420P
            | AV_PIX_FMT_YUVJ422P
            | AV_PIX_FMT_YUVJ444P
            | AV_PIX_FMT_YUVJ440P
            | AV_PIX_FMT_YUVJ411P
    );
    (
        match range {
            _ if jpeg => Some(true),
            1 => Some(false),
            2 => Some(true),
            _ => None,
        },
        match space {
            1 => Some("bt_709"),
            5..=7 => Some("bt_601"),
            9 | 10 => Some("bt_2020"),
            _ => None,
        },
    )
}

/// A picture's transfer function and primaries as IDN says them, from FFmpeg's. `None`: not
/// said, or of a kind IDN has no name for (SD's primaries, a linear picture's light).
pub fn light_of(
    trc: ff::AVColorTransferCharacteristic,
    primaries: ff::AVColorPrimaries,
) -> (
    Option<idn_open_protocol::color::Transfer>,
    Option<idn_open_protocol::color::Primaries>,
) {
    use ff::AVColorPrimaries as P;
    use ff::AVColorTransferCharacteristic as T;
    use idn_open_protocol::color::{Primaries, Transfer};
    (
        match trc {
            T::AVCOL_TRC_SMPTE2084 => Some(Transfer::Pq),
            T::AVCOL_TRC_ARIB_STD_B67 => Some(Transfer::Hlg),
            T::AVCOL_TRC_BT709
            | T::AVCOL_TRC_SMPTE170M
            | T::AVCOL_TRC_IEC61966_2_1
            | T::AVCOL_TRC_BT2020_10
            | T::AVCOL_TRC_BT2020_12 => Some(Transfer::Sdr),
            _ => None,
        },
        match primaries {
            P::AVCOL_PRI_BT709 => Some(Primaries::Bt709),
            P::AVCOL_PRI_BT2020 => Some(Primaries::Bt2020),
            _ => None,
        },
    )
}

/// How the samples of a format [`planes_of`] takes lie.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Samples420 {
    /// Cb and Cr interleaved in one plane.
    pairs: bool,
    /// Above 8 bits: where the value is.
    ten: Ten,
    /// A chroma sample for every column (4:4:4), to be halved.
    wide: bool,
    /// A chroma row for every row (4:2:2, 4:4:4), to be halved.
    tall: bool,
}

/// The formats [`planes_of`] takes: what GPU downloads give, and the planar Y'CbCr formats
/// of the software decoders (4:2:0, 4:2:2 and 4:4:4 of 8, 10 and 12 bits).
fn samples_of(format: ff::AVPixelFormat) -> Option<Samples420> {
    use ff::AVPixelFormat::*;
    let (pairs, ten, wide, tall) = match format {
        AV_PIX_FMT_NV12 => (true, Ten::No, false, false),
        AV_PIX_FMT_P010LE => (true, Ten::High, false, false),
        AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => (false, Ten::No, false, false),
        AV_PIX_FMT_YUV422P | AV_PIX_FMT_YUVJ422P => (false, Ten::No, false, true),
        AV_PIX_FMT_YUV444P | AV_PIX_FMT_YUVJ444P => (false, Ten::No, true, true),
        AV_PIX_FMT_YUV420P10LE => (false, Ten::Low(2), false, false),
        AV_PIX_FMT_YUV422P10LE => (false, Ten::Low(2), false, true),
        AV_PIX_FMT_YUV444P10LE => (false, Ten::Low(2), true, true),
        AV_PIX_FMT_YUV420P12LE => (false, Ten::Low(4), false, false),
        AV_PIX_FMT_YUV422P12LE => (false, Ten::Low(4), false, true),
        AV_PIX_FMT_YUV444P12LE => (false, Ten::Low(4), true, true),
        _ => return None,
    };
    Some(Samples420 {
        pairs,
        ten,
        wide,
        tall,
    })
}

/// The rows of the chroma planes of a picture of `format`, `h` rows high (half of them for
/// a format [`planes_of`] doesn't take; it takes all that [`planes16_of`] does).
pub(super) fn chroma_rows(format: ff::AVPixelFormat, h: usize) -> usize {
    if samples_of(format).is_some_and(|s| s.tall) {
        h
    } else {
        h.div_ceil(2)
    }
}

/// A decoded picture's planes as ours (Y, Cb, Cr, 4:2:0, 8 bits), made straight from it
/// (swscale into a frame of its own and a copy out of that took 8.4 ms (NV12 to 4:2:2)
/// and 11.7 ms (P010) of a 2160p picture): I420 and `yuvj420p` copied, NV12's Cb Cr pairs
/// split, 10 bits (P010, the value in the high bits; `yuv420p10le`, in the low ones)
/// rounded to the nearest 8-bit value (10-bit 64..940 to 16..235; the network decoders
/// took the high byte and the file player rounded, the same picture a step apart). 12 bits
/// are rounded the same way; 4:2:2 and 4:4:4 (a software decoder's) have their chroma
/// averaged to 4:2:0, as the encoders do. Rows are read with streaming loads when `uncached`
/// (a mapped GPU surface). The one converter for the network decoders and the file player.
pub fn planes_of(p: &Picture) -> io::Result<[Plane; 3]> {
    let (w, h) = (p.width, p.height);
    if w == 0 || h == 0 {
        return Err(io::Error::other("an empty picture"));
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let Some(Samples420 {
        pairs: nv,
        ten,
        wide,
        tall,
    }) = samples_of(p.format)
    else {
        return Err(io::Error::other(format!(
            "decoded format {:?} not handled",
            p.format
        )));
    };
    let bytes = if ten == Ten::No { 1 } else { 2 };
    let fetch = |dst: &mut [u8], src: &[u8]| {
        if p.uncached {
            copy_uncached(dst, src);
        } else {
            dst.copy_from_slice(src);
        }
    };
    // Rows that need work after reading (10-bit samples, NV12's pairs) are read into
    // `scratch` first, then worked on in cache. Each plane grows a row at a time (not
    // zeroed whole first: 12 MB of a 2160p picture written twice).
    let mut scratch = vec![0u8; 2 * w.max(2 * cw)];
    // One row of single samples, to 8 bits.
    let mut to_8 = |src: &[u8], out: &mut [u8]| {
        if ten == Ten::No {
            return fetch(out, src);
        }
        let row = &mut scratch[..src.len()];
        fetch(row, src);
        match ten {
            Ten::Low(over) => round_low_bits(row, out, over),
            _ => round_high_bytes(row, out),
        }
    };
    let mut y = Vec::with_capacity(w * h);
    for r in 0..h {
        to_8(picture_row(p, 0, r, bytes * w)?, grow(&mut y, w));
    }
    let (mut cb, mut cr) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    if nv {
        let n = bytes * 2 * cw;
        let (mut row, mut pairs) = (vec![0u8; n], vec![0u8; 2 * cw]);
        for r in 0..ch {
            let src = picture_row(p, 1, r, n)?;
            fetch(&mut row, src);
            let (b, c) = (grow(&mut cb, cw), grow(&mut cr, cw));
            if ten == Ten::High {
                round_high_bytes(&row, &mut pairs);
                crate::split_pairs(&pairs, b, c);
            } else {
                crate::split_pairs(&row, b, c);
            }
        }
    } else {
        let sw = if wide { w } else { cw };
        let mut rows = [(); 2].map(|_| vec![0u8; if tall { sw } else { 0 }]);
        for (i, c) in [(1, &mut cb), (2, &mut cr)] {
            for r in 0..ch {
                if !tall {
                    to_8(picture_row(p, i, r, bytes * cw)?, grow(c, cw));
                    continue;
                }
                // The two rows this one is made of (the last alone in an odd height).
                for (row, at) in rows.iter_mut().zip([2 * r, (2 * r + 1).min(h - 1)]) {
                    to_8(picture_row(p, i, at, bytes * sw)?, row);
                }
                average_rows(&rows[0], &rows[1], wide, grow(c, cw));
            }
        }
    }
    let plane = |pw: usize, ph: usize, data: Vec<u8>| Plane {
        width: pw,
        height: ph,
        data,
    };
    Ok([plane(w, h, y), plane(cw, ch, cb), plane(cw, ch, cr)])
}

/// Two chroma rows of 8-bit samples made one, rounded to the nearest; `wide`: every two
/// columns too (the last alone in an odd width).
fn average_rows(a: &[u8], b: &[u8], wide: bool, out: &mut [u8]) {
    if wide {
        let sum = |c: &[u8]| u16::from(c[0]) + u16::from(c[c.len() - 1]);
        for ((o, a), b) in out.iter_mut().zip(a.chunks(2)).zip(b.chunks(2)) {
            *o = ((sum(a) + sum(b) + 2) >> 2) as u8;
        }
    } else {
        for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
            *o = ((u16::from(*a) + u16::from(*b) + 1) >> 1) as u8;
        }
    }
}

/// Where the value of a picture above 8 bits is in its 16-bit samples.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ten {
    /// 8 bits.
    No,
    /// The high bits (P010).
    High,
    /// The low bits, this many above 8 (`yuv420p10le`: 2).
    Low(u32),
}

/// Row `r` of plane `i` of `p`, its first `n` bytes; a plane shorter or narrower than
/// that is an error, never a read past it.
fn picture_row<'a>(p: &Picture<'a>, i: usize, r: usize, n: usize) -> io::Result<&'a [u8]> {
    let (d, stride) = p.planes[i];
    let short = || io::Error::other("a picture's plane is smaller than its size");
    if stride < n {
        return Err(short());
    }
    d.get(r * stride..r * stride + n).ok_or_else(short)
}

/// `v` longer by `n` samples, the new ones to write.
fn grow(v: &mut Vec<u8>, n: usize) -> &mut [u8] {
    let at = v.len();
    v.resize(at + n, 0);
    &mut v[at..]
}

/// 16-bit little-endian samples with the value in the low 8 + `over` bits (`yuv420p10le`:
/// 2) to 8 bits, rounded.
fn round_low_bits(src: &[u8], out: &mut [u8], over: u32) {
    let half = (1u32 << over) >> 1;
    for (o, s) in out.iter_mut().zip(src.as_chunks::<2>().0) {
        *o = ((u16::from_le_bytes(*s) as u32 + half) >> over).min(255) as u8;
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: a frame of ours (or null, which the free takes), freed once.
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

pub struct Packet(pub *mut ff::AVPacket);

// SAFETY: an AVPacket owned by this value; FFmpeg's packets have no thread affinity.
unsafe impl Send for Packet {}

impl Packet {
    pub fn new() -> Self {
        // SAFETY: a plain allocation (null on failure: `checked` is the way in for use).
        Packet(unsafe { ff::av_packet_alloc() })
    }

    pub(crate) fn checked() -> io::Result<Self> {
        let p = Self::new();
        oom(p.0)?;
        Ok(p)
    }
}

/// A borrowed AVFrame (a decoder's, valid until its next receive or flush): read-only
/// access without owning it, so the owner can be borrowed mutably meanwhile.
#[derive(Clone, Copy)]
pub struct FrameRef(pub *mut ff::AVFrame);

impl Frame {
    /// Downloads a GPU (VA-API) frame into `sw`; a frame in system memory is used as
    /// it is. The view is valid while both frames live.
    pub fn downloaded(&self, sw: &Frame) -> io::Result<FrameRef> {
        // SAFETY: frames of ours; `sw` takes the download (unreferenced first).
        unsafe {
            if !on_gpu(self.0) {
                return Ok(FrameRef(self.0));
            }
            ff::av_frame_unref(sw.0);
            check(ff::av_hwframe_transfer_data(sw.0, self.0, 0), "download")?;
            // The pixels only: its time, range and colour description too (a full-range
            // picture downloaded as plain NV12 was taken as limited range).
            let _ = ff::av_frame_copy_props(sw.0, self.0);
            Ok(FrameRef(sw.0))
        }
    }
}

/// What a decoded picture says of itself: its samples' pixel format (a GPU picture's: what
/// a download of it gives) and its colour description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Description {
    pub format: ff::AVPixelFormat,
    pub space: ff::AVColorSpace,
    pub trc: ff::AVColorTransferCharacteristic,
    pub primaries: ff::AVColorPrimaries,
    pub height: usize,
}

impl Frame {
    /// This picture's [`Description`].
    pub fn description(&self) -> Description {
        FrameRef(self.0).description()
    }
}

impl FrameRef {
    /// This picture's [`Description`].
    pub fn description(&self) -> Description {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes
        // it); its frames context is checked for null and read while the frame holds it.
        unsafe {
            let f = &*self.0;
            let frames = f.hw_frames_ctx;
            let format = if frames.is_null() {
                super::pix_fmt(f.format)
            } else {
                (*((*frames).data as *const ff::AVHWFramesContext)).sw_format
            };
            Description {
                format,
                space: f.colorspace,
                trc: f.color_trc,
                primaries: f.color_primaries,
                height: f.height.max(0) as usize,
            }
        }
    }

    /// Two woven fields, as the picture says of itself: whether the top one is the first.
    /// `None`: a whole picture.
    pub fn fields(&self) -> Option<bool> {
        /// `AV_FRAME_FLAG_INTERLACED` and `AV_FRAME_FLAG_TOP_FIELD_FIRST`.
        const INTERLACED: c_int = 1 << 3;
        const TOP_FIELD_FIRST: c_int = 1 << 4;
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes
        // it).
        let flags = unsafe { (*self.0).flags };
        (flags & INTERLACED != 0).then_some(flags & TOP_FIELD_FIRST != 0)
    }
}

impl Frame {
    /// A GPU (VA-API) frame mapped for reading, in place, with its time, range and colour
    /// description: its planes are in memory the CPU doesn't cache, to be read with
    /// [`copy_uncached`] ([`FrameRef::planes_420`] with `uncached`). `None` for a frame
    /// in system memory or where the driver offers no mapping.
    pub fn mapped(&self) -> Option<Frame> {
        // SAFETY: a frame of ours, mapped into a new frame that holds the mapping.
        unsafe {
            if !on_gpu(self.0) {
                return None;
            }
            let m = Frame::new().ok()?;
            if ff::av_hwframe_map(m.0, self.0, ff::AV_HWFRAME_MAP_READ as c_int) < 0 {
                return None;
            }
            let _ = ff::av_frame_copy_props(m.0, self.0);
            Some(m)
        }
    }
}

/// Whether a pixel format is RGB (not Y'CbCr).
pub fn is_rgb(f: ff::AVPixelFormat) -> bool {
    FrameRef::flags_of(f) & ff::AV_PIX_FMT_FLAG_RGB as u64 != 0
}

impl FrameRef {
    /// (width, height) of a video frame.
    pub fn size(&self) -> (usize, usize) {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        unsafe { ((*self.0).width as usize, (*self.0).height as usize) }
    }

    fn format_flags(&self) -> u64 {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        Self::flags_of(unsafe { super::pix_fmt((*self.0).format) })
    }

    pub(super) fn flags_of(f: ff::AVPixelFormat) -> u64 {
        // SAFETY: a descriptor lookup (null for an unknown format, checked).
        unsafe {
            let d = ff::av_pix_fmt_desc_get(f);
            if d.is_null() { 0 } else { (*d).flags }
        }
    }

    pub(super) fn format_is_rgb(f: ff::AVPixelFormat) -> bool {
        is_rgb(f)
    }

    /// An audio frame's samples (per channel).
    pub fn samples(&self) -> usize {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        unsafe { (*self.0).nb_samples.max(0) as usize }
    }

    /// An audio frame's channels.
    pub fn channels(&self) -> usize {
        // SAFETY: as in `samples`.
        unsafe { (*self.0).ch_layout.nb_channels.max(0) as usize }
    }

    /// Which speaker each channel of an audio frame is for, as FFmpeg's channel mask has it (a
    /// bit for each, the channels in the bits' order); `None` when the source doesn't tell, or
    /// orders them otherwise.
    pub fn channel_mask(&self) -> Option<u64> {
        // SAFETY: as in `samples`; the mask is what the union holds in the native order.
        unsafe {
            let l = &(*self.0).ch_layout;
            (l.order == ff::AVChannelOrder::AV_CHANNEL_ORDER_NATIVE).then_some(l.u.mask)
        }
    }

    /// A packed 8-bit RGB picture (RGB0/RGBA, BGR0/BGRA): its bytes, the stride and
    /// whether it is BGR. Valid while the frame is.
    pub fn packed_rgb(&self) -> Option<(&[u8], usize, bool)> {
        use ff::AVPixelFormat::*;
        // SAFETY: a live frame (as above); `data[0]` holds `linesize[0]` × height bytes (FFmpeg's
        // frame), checked for null and a non-negative stride before the slice is made.
        unsafe {
            let f = &*self.0;
            let bgr = match super::pix_fmt(f.format) {
                AV_PIX_FMT_BGR0 | AV_PIX_FMT_BGRA => true,
                AV_PIX_FMT_RGB0 | AV_PIX_FMT_RGBA => false,
                _ => return None,
            };
            let (w, h, stride) = (f.width as usize, f.height as usize, f.linesize[0]);
            if f.data[0].is_null() || stride < 4 * f.width || h == 0 {
                return None;
            }
            let stride = stride as usize;
            Some((
                std::slice::from_raw_parts(f.data[0], stride * (h - 1) + 4 * w),
                stride,
                bgr,
            ))
        }
    }

    /// How far the picture itself says it is to be turned counter-clockwise to show it
    /// upright, 0, 90, 180 or 270 (a photo's orientation); `None`: it doesn't say.
    pub fn rotation(&self) -> Option<u16> {
        // SAFETY: a live frame (as above) and its side data; a display matrix is read only
        // when FFmpeg gives one of at least its 9 × 4 bytes.
        unsafe {
            let sd = ff::av_frame_get_side_data(
                self.0,
                ff::AVFrameSideDataType::AV_FRAME_DATA_DISPLAYMATRIX,
            );
            if sd.is_null() || (*sd).size < 36 || (*sd).data.is_null() {
                return None;
            }
            Some(super::demux::quarter_turns((*sd).data))
        }
    }

    /// Its pixel format carries alpha.
    pub fn has_alpha(&self) -> bool {
        self.format_flags() & ff::AV_PIX_FMT_FLAG_ALPHA as u64 != 0
    }

    /// Gives a picture that doesn't say its range (a hardware JPEG decoder's) its stream's.
    pub fn default_range(&self, r: ff::AVColorRange) {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        unsafe {
            if (*self.0).color_range == ff::AVColorRange::AVCOL_RANGE_UNSPECIFIED {
                (*self.0).color_range = r;
            }
        }
    }

    /// (full range, matrix) as [`ycbcr_colour`] says them for this picture.
    fn colour(&self) -> (Option<bool>, Option<&'static str>) {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        let f = unsafe { &*self.0 };
        ycbcr_colour(
            f.color_range as c_int,
            f.colorspace as c_int,
            super::pix_fmt(f.format),
        )
    }

    /// Whether the picture's Y'CbCr is full range: flagged so, or one of the JPEG formats.
    pub fn full_range(&self) -> bool {
        self.colour().0 == Some(true)
    }

    /// Its pixel format is RGB (not YCbCr).
    pub fn is_rgb(&self) -> bool {
        self.format_flags() & ff::AV_PIX_FMT_FLAG_RGB as u64 != 0
    }

    /// YCbCr: (BT.709 matrix, else BT.601; full range). JPEG's `yuvj` formats are full
    /// range whatever the frame says.
    pub fn ycbcr(&self) -> (bool, bool) {
        let (full, matrix) = self.colour();
        (matrix == Some("bt_709"), full == Some(true))
    }

    /// Y'CbCr with its chroma halved both ways (4:2:0: NV12, I420, P010, …), as nearly
    /// every video file and decoder gives pictures.
    pub fn is_420(&self) -> bool {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        let f = unsafe { super::pix_fmt((*self.0).format) };
        // SAFETY: a descriptor lookup, checked for null.
        unsafe {
            let d = ff::av_pix_fmt_desc_get(f);
            !d.is_null()
                && (*d).flags & ff::AV_PIX_FMT_FLAG_RGB as u64 == 0
                && (*d).nb_components >= 3
                && (*d).log2_chroma_w == 1
                && (*d).log2_chroma_h == 1
        }
    }

    /// Whether [`FrameRef::planes_420`] takes this picture's format.
    pub fn direct_420(&self) -> bool {
        use ff::AVPixelFormat::*;
        matches!(
            // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
            unsafe { super::pix_fmt((*self.0).format) },
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P | AV_PIX_FMT_NV12 | AV_PIX_FMT_P010LE
        )
    }

    /// An NV12, I420 or P010 picture's planes as ours (Y, Cb, Cr at 4:2:0, 8-bit), by
    /// [`planes_of`]. `uncached`: the planes are a mapped GPU surface ([`Frame::mapped`]),
    /// read with streaming loads. `None` for other formats.
    pub fn planes_420(&self, uncached: bool) -> Option<[Plane; 3]> {
        if !self.direct_420() {
            return None;
        }
        planes_of(&self.picture(self.size().1.div_ceil(2), uncached)).ok()
    }

    /// The frame as a [`Picture`], its chroma planes `ch` rows high.
    fn picture(&self, ch: usize, uncached: bool) -> Picture<'_> {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        let f = unsafe { &*self.0 };
        let (w, h) = self.size();
        // Plane i's `n` rows (a null or bottom-up plane: none, refused by `picture_row`).
        let rows = |i: usize, n: usize| -> (&[u8], usize) {
            let (d, stride) = (f.data[i], f.linesize[i]);
            if d.is_null() || stride <= 0 {
                (&[][..], 0)
            } else {
                // SAFETY: plane i of the live frame: FFmpeg's buffers hold `n` rows of
                // `stride` bytes for the formats the callers take.
                (
                    unsafe { std::slice::from_raw_parts(d, stride as usize * n) },
                    stride as usize,
                )
            }
        };
        Picture {
            format: super::pix_fmt(f.format),
            width: w,
            height: h,
            planes: [rows(0, h), rows(1, ch), rows(2, ch)],
            color_range: f.color_range as c_int,
            colorspace: f.colorspace as c_int,
            uncached,
        }
    }

    /// The pixel format (a GPU picture's: the GPU's own).
    pub fn format(&self) -> ff::AVPixelFormat {
        // SAFETY: a FrameRef points at a live frame (its contract: until its owner changes it).
        super::pix_fmt(unsafe { (*self.0).format })
    }

    /// The layout (4:2:0 or 4:2:2) [`FrameRef::planes_16`] gives this picture's planes in;
    /// `None` for a format it doesn't take.
    pub fn direct_16(&self) -> Option<idn_open_protocol::shq::Fourcc> {
        deep_format(self.format())
            .filter(|(_, _, wide)| !wide)
            .map(|(layout, ..)| layout)
    }

    /// A 10-bit or 12-bit picture's planes as ours (Y, Cb, Cr, 16 bits a sample: a 10-bit
    /// value v as v × 64, a 12-bit one rounded to 10 bits first), copied straight from it
    /// with its chroma as it is. `uncached` as for [`planes_420`](Self::planes_420).
    /// `None` for other formats ([`direct_16`](Self::direct_16)) and a picture whose
    /// planes are short.
    pub fn planes_16(&self, uncached: bool) -> Option<[Plane16; 3]> {
        self.direct_16()?;
        let rows = chroma_rows(self.format(), self.size().1);
        let made = planes16_of(&self.picture(rows, uncached));
        made.ok().flatten().map(|(_, planes)| planes)
    }
}

/// Where the value is in the 16-bit samples of a picture above 8 bits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Deep {
    /// The high bits (P010, its chroma interleaved).
    High,
    /// The low 10 bits (planar).
    Low10,
    /// The low 12 bits (planar).
    Low12,
}

impl Deep {
    /// A row of little-endian samples onto `out`, their value in the high bits.
    fn append(self, src: &[u8], out: &mut Vec<u16>) {
        let src = src
            .as_chunks::<2>()
            .0
            .iter()
            .map(|s| u16::from_le_bytes(*s));
        match self {
            Deep::High => out.extend(src),
            Deep::Low10 => out.extend(src.map(|v| v.min(1023) << 6)),
            Deep::Low12 => out.extend(src.map(|v| ((v.min(4095) + 2) >> 2).min(1023) << 6)),
        }
    }
}

/// The formats above 8 bits [`planes16_of`] takes: the layout their planes come out in, where
/// the value is, and whether the chroma has a sample for every column (4:4:4), halved then.
/// The others' planes are copied as they are.
fn deep_format(f: ff::AVPixelFormat) -> Option<(idn_open_protocol::shq::Fourcc, Deep, bool)> {
    use ff::AVPixelFormat::*;
    use idn_open_protocol::shq::Fourcc::{Shq0, Shq2};
    match f {
        AV_PIX_FMT_P010LE => Some((Shq0, Deep::High, false)),
        AV_PIX_FMT_YUV420P10LE => Some((Shq0, Deep::Low10, false)),
        AV_PIX_FMT_YUV420P12LE => Some((Shq0, Deep::Low12, false)),
        AV_PIX_FMT_YUV422P10LE => Some((Shq2, Deep::Low10, false)),
        AV_PIX_FMT_YUV422P12LE => Some((Shq2, Deep::Low12, false)),
        AV_PIX_FMT_YUV444P10LE => Some((Shq2, Deep::Low10, true)),
        AV_PIX_FMT_YUV444P12LE => Some((Shq2, Deep::Low12, true)),
        _ => None,
    }
}

/// The planes of a picture above 8 bits as ours (Y, Cb, Cr, 16 bits a sample: a 10-bit value
/// v as v × 64, a 12-bit one rounded to 10 bits first) and their layout: the picture's own,
/// 4:2:0 or 4:2:2; 4:4:4 has its chroma averaged to 4:2:2. `None` for other formats, 8-bit
/// ones among them ([`planes_of`]). The one converter for the network decoders and the file
/// player.
pub fn planes16_of(
    p: &Picture,
) -> io::Result<Option<(idn_open_protocol::shq::Fourcc, [Plane16; 3])>> {
    let Some((layout, value, wide)) = deep_format(p.format) else {
        return Ok(None);
    };
    let (w, h) = (p.width, p.height);
    if w == 0 || h == 0 {
        return Err(io::Error::other("an empty picture"));
    }
    let [_, (cw, ch), _] = layout.plane_sizes(w, h)[..] else {
        return Ok(None);
    };
    // A row of a mapped surface is read here first, then worked on in cache.
    let mut scratch = vec![0u8; if p.uncached { 2 * w.max(2 * cw) } else { 0 }];
    let mut plane = |i: usize, pw: usize, ph: usize| -> io::Result<Plane16> {
        let mut data = Vec::with_capacity(pw * ph);
        for r in 0..ph {
            value.append(row_of(p, i, r, 2 * pw, &mut scratch)?, &mut data);
        }
        Ok(Plane16::make(pw, ph, data))
    };
    let y = plane(0, w, h)?;
    if value != Deep::High {
        let planes = if wide {
            [
                y,
                halve_columns(&plane(1, w, ch)?),
                halve_columns(&plane(2, w, ch)?),
            ]
        } else {
            [y, plane(1, cw, ch)?, plane(2, cw, ch)?]
        };
        return Ok(Some((layout, planes)));
    }
    // P010: Cb and Cr interleaved.
    let (mut cb, mut cr) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    for r in 0..ch {
        let pairs = row_of(p, 1, r, 4 * cw, &mut scratch)?;
        let pairs = pairs.as_chunks::<4>().0;
        cb.extend(pairs.iter().map(|p| u16::from_le_bytes([p[0], p[1]])));
        cr.extend(pairs.iter().map(|p| u16::from_le_bytes([p[2], p[3]])));
    }
    let planes = [y, Plane16::make(cw, ch, cb), Plane16::make(cw, ch, cr)];
    Ok(Some((layout, planes)))
}

/// `p` with every two columns made one, rounded to the nearest (the last alone in an odd
/// width).
fn halve_columns(p: &Plane16) -> Plane16 {
    let cw = p.width.div_ceil(2);
    let mut data = Vec::with_capacity(cw * p.height);
    for row in p.data.chunks(p.width.max(1)) {
        data.extend(
            row.chunks(2)
                .map(|c| ((u32::from(c[0]) + u32::from(c[c.len() - 1]) + 1) >> 1) as u16),
        );
    }
    Plane16::make(cw, p.height, data)
}

/// [`picture_row`], read into `scratch` with streaming loads when `p` is a mapped surface.
fn row_of<'s>(
    p: &'s Picture<'_>,
    i: usize,
    r: usize,
    n: usize,
    scratch: &'s mut [u8],
) -> io::Result<&'s [u8]> {
    let src = picture_row(p, i, r, n)?;
    if !p.uncached {
        return Ok(src);
    }
    let row = &mut scratch[..n];
    copy_uncached(row, src);
    Ok(row)
}

/// 16-bit little-endian samples with the value in the high bits (P010) to 8 bits, rounded:
/// 10-bit 64..940 to 16..235.
pub(super) fn round_high_bytes(src: &[u8], out: &mut [u8]) {
    let n = out.len().min(src.len() / 2);
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 is part of x86-64; every load and store is in bounds (i + 16 ≤ n).
    unsafe {
        use std::arch::x86_64::*;
        let half = _mm_set1_epi16(0x80);
        while i + 16 <= n {
            let s = src.as_ptr().add(2 * i) as *const __m128i;
            let x = _mm_srli_epi16(_mm_adds_epu16(_mm_loadu_si128(s), half), 8);
            let y = _mm_srli_epi16(_mm_adds_epu16(_mm_loadu_si128(s.add(1)), half), 8);
            _mm_storeu_si128(
                out.as_mut_ptr().add(i) as *mut __m128i,
                _mm_packus_epi16(x, y),
            );
            i += 16;
        }
    }
    for k in i..n {
        out[k] = (u16::from_le_bytes([src[2 * k], src[2 * k + 1]]).saturating_add(0x80) >> 8) as u8;
    }
}

impl Default for Packet {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: a packet of ours (or null, which the free takes), freed once.
        unsafe { ff::av_packet_free(&mut self.0) };
    }
}
