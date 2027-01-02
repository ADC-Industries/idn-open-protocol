//! Decoded pictures made planar for sending: 8 or 10 bits, colour range, 4:2:0 or 4:2:2,
//! stills, rotation.

use super::*;
use idn_open_protocol::api::SendError;
use idn_open_protocol::picture::sizes_only;
use idn_open_protocol::shq::Plane16;

/// [`to_planar`] from a mapped GPU surface (`uncached`, [`Frame::mapped`]) or memory.
pub(super) fn to_planar_from(
    f: FrameRef,
    scaler: &mut Option<Scaler>,
    scaled: &mut Option<Frame>,
    coded: Option<CodedPicture>,
    uncached: bool,
) -> io::Result<PlanarFrame> {
    let (w, h) = f.size();
    // A picture with alpha (a stinger, a lower third) keeps it: SHQ7, 4:2:2 and alpha
    // (a ProRes 4444 stinger covered the whole picture).
    let alpha = f.has_alpha();
    // A screen's BGR0 (or RGB): the library's converter, on all cores with AVX2 (swscale
    // took 22 ms a 2160p picture on one).
    if let Some((data, stride, bgr)) = f.packed_rgb() {
        use idn_open_protocol::color::{AlphaMode, ColorConfig, bgra_to_planes, rgba_to_planes};
        let convert = if bgr { bgra_to_planes } else { rgba_to_planes };
        let (layout, mode) = if alpha {
            (Fourcc::Shq7, AlphaMode::Straight)
        } else {
            (Fourcc::Shq2, AlphaMode::Opaque)
        };
        let planes = convert(data, w, h, stride, layout, mode, &ColorConfig::default());
        return Ok(PlanarFrame {
            layout,
            width: w,
            height: h,
            planes: Arc::new(planes),
            timestamp: None,
            timecode: None,
            own_clock: false,
            audio: None,
            coded,
            color: None,
        });
    }
    let layout = if alpha {
        Fourcc::Shq7
    } else if sends_420(&f) {
        Fourcc::Shq0
    } else {
        Fourcc::Shq2
    };
    let direct = if layout == Fourcc::Shq0 {
        f.planes_420(uncached)
    } else {
        None
    };
    let mut planes = match direct {
        Some(p) => Vec::from(p),
        None => {
            let (fmt, ch) = match layout {
                Fourcc::Shq0 => (ff::AVPixelFormat::AV_PIX_FMT_YUV420P, h.div_ceil(2)),
                Fourcc::Shq7 => (ff::AVPixelFormat::AV_PIX_FMT_YUVA422P, h),
                _ => (ff::AVPixelFormat::AV_PIX_FMT_YUV422P, h),
            };
            let dst = scaled_frame(scaled, (w, h), fmt)?;
            Scaler::run(scaler, f, dst)?;
            let cw = w.div_ceil(2);
            let mut p = vec![
                dst.to_plane(0, w, h),
                dst.to_plane(1, cw, ch),
                dst.to_plane(2, cw, ch),
            ];
            if layout == Fourcc::Shq7 {
                p.push(dst.to_plane(3, w, h));
            }
            p
        }
    };
    // Full range (JPEG, many phones) made limited: receivers, NDI's among them, take
    // pictures as limited range, and full range shown so clipped its whites and blacks.
    if f.full_range() {
        to_limited(&mut planes);
    }
    Ok(PlanarFrame {
        layout,
        width: w,
        height: h,
        planes: Arc::new(planes),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded,
        color: None,
    })
}

/// A decoded or captured picture as planes to send, BT.709 limited range, with its
/// compressed form when passing through. Above 1080p a 4:2:0 picture (nearly every
/// file's and decoder's) goes out 4:2:0 (SHQ0), as NDI 6.3's senders send such sizes
/// (spec §3.1): no chroma rows made up (8.4 ms a 2160p picture in swscale), and a quarter
/// fewer blocks to code. Everything else as 4:2:2, as NDI's.
pub(crate) fn to_planar(
    f: FrameRef,
    scaler: &mut Option<Scaler>,
    scaled: &mut Option<Frame>,
    coded: Option<CodedPicture>,
) -> io::Result<PlanarFrame> {
    to_planar_from(f, scaler, scaled, coded, false)
}

/// As [`to_planar`] for a captured screen: its packed RGB is opaque whatever its pixel
/// format says (SHQ2, the fourth byte not read). A desktop is one composed picture; on
/// Windows the capture's format is BGRA, which sent it as SHQ7 with a meaningless alpha
/// plane and kept it off the GPU (a screen capture goes out opaque).
pub(crate) fn screen_to_planar(
    f: FrameRef,
    scaler: &mut Option<Scaler>,
    scaled: &mut Option<Frame>,
) -> io::Result<PlanarFrame> {
    let Some((data, stride, bgr)) = f.packed_rgb() else {
        return to_planar(f, scaler, scaled, None);
    };
    use idn_open_protocol::color::{AlphaMode, ColorConfig, bgra_to_planes, rgba_to_planes};
    let (w, h) = f.size();
    let convert = if bgr { bgra_to_planes } else { rgba_to_planes };
    let cfg = ColorConfig::default();
    let planes = convert(data, w, h, stride, Fourcc::Shq2, AlphaMode::Opaque, &cfg);
    Ok(PlanarFrame {
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        planes: Arc::new(planes),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    })
}

/// Whether [`to_planar`] sends this picture as 4:2:0: above 1080p, from 4:2:0.
pub(super) fn sends_420(f: &FrameRef) -> bool {
    let (w, h) = f.size();
    w * h > 1920 * 1080 && f.is_420()
}

/// Full-range Y'CbCr planes (Y, Cb, Cr) to limited range, in place (the player's and
/// media conversion's).
pub(crate) fn to_limited(planes: &mut [idn_open_protocol::shq::Plane]) {
    let lut = |f: &dyn Fn(f32) -> f32| -> [u8; 256] {
        std::array::from_fn(|v| f(v as f32).round().clamp(0.0, 255.0) as u8)
    };
    let y = lut(&|v| 16.0 + v * 219.0 / 255.0);
    let c = lut(&|v| 128.0 + (v - 128.0) * 224.0 / 255.0);
    // Alpha (a fourth plane) stays as it is.
    for (k, p) in planes.iter_mut().take(3).enumerate() {
        let t = if k == 0 { &y } else { &c };
        for v in p.data.iter_mut() {
            *v = t[*v as usize];
        }
    }
}

/// A decoded still as 4:2:2 planes (and alpha), BT.709: swscale's default matrix is
/// BT.601 whatever the size (red came out as BT.601's). A Y'CbCr picture (JPEG: BT.601,
/// full range) is resampled and put in limited range by swscale in one pass, then given
/// BT.709's matrix on its samples ([`rematrix_422`]: swscale changes no matrix between
/// two Y'CbCr formats); it went through RGB, two whole-picture conversions.
///
/// [`rematrix_422`]: idn_open_protocol::color::rematrix_422
pub(super) fn still_planar(f: FrameRef) -> io::Result<PlanarFrame> {
    use ff::AVPixelFormat::*;
    let (w, h) = f.size();
    let alpha = f.has_alpha();
    let dst = Frame::alloc(
        w,
        h,
        if alpha {
            AV_PIX_FMT_YUVA422P
        } else {
            AV_PIX_FMT_YUV422P
        },
    )?;
    // An RGB picture: BT.709 from it (full range in). A Y'CbCr one: its own matrix kept
    // here, its range made limited.
    let ycbcr = !f.is_rgb();
    let (src_709, src_full) = if ycbcr { f.ycbcr() } else { (false, true) };
    crate::ffi::convert_with(f, &dst, (src_709, src_full), (!ycbcr || src_709, false))?;
    let cw = w.div_ceil(2);
    let mut planes = vec![
        dst.to_plane(0, w, h),
        dst.to_plane(1, cw, h),
        dst.to_plane(2, cw, h),
    ];
    if ycbcr && !src_709 {
        use idn_open_protocol::color::{Matrix, rematrix_422};
        let [y, cb, cr, ..] = &mut planes[..] else {
            unreachable!("three planes made above")
        };
        rematrix_422(
            &mut y.data,
            &mut cb.data,
            &mut cr.data,
            w,
            Matrix::Bt601,
            Matrix::Bt709,
        );
    }
    if alpha {
        planes.push(dst.to_plane(3, w, h));
    }
    Ok(PlanarFrame {
        layout: if alpha { Fourcc::Shq7 } else { Fourcc::Shq2 },
        width: w,
        height: h,
        planes: Arc::new(planes),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    })
}

/// A decoded still as straight RGBA, sRGB-encoded and full range (a Y'CbCr picture by
/// its own matrix): (width, height, `width * height * 4` bytes).
pub(super) fn still_rgba_of(f: FrameRef) -> io::Result<(usize, usize, Vec<u8>)> {
    let (w, h) = f.size();
    let dst = Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_RGBA)?;
    let src = if f.is_rgb() { (false, true) } else { f.ycbcr() };
    crate::ffi::convert_with(f, &dst, src, (true, true))?;
    Ok((w, h, dst.to_plane(0, w * 4, h).data))
}

/// Refuses the decoded picture `f` of the file `shown` past `limits`: where the file's header
/// gives no size, or another one, the decoder's own limit alone let it through, and that has
/// some room.
pub(super) fn within(limits: Option<PictureLimits>, shown: &str, f: FrameRef) -> io::Result<()> {
    let (w, h) = f.size();
    limits.map_or(Ok(()), |l| l.picture(shown, w, h))
}

/// The first picture of a file (anything FFmpeg reads) through `make`; with `limits` only one
/// within them, and of a file on this machine nothing it names elsewhere. `held`: where that
/// file's bytes are already, read before; they are taken from there, if FFmpeg knows them
/// without the file's name.
pub(super) fn first_picture<T>(
    path: impl AsRef<Path>,
    held: Option<&str>,
    limits: Option<PictureLimits>,
    make: impl Fn(FrameRef) -> io::Result<T>,
) -> io::Result<T> {
    let path = path.as_ref().to_string_lossy().into_owned();
    let mut demux = match limits.filter(|_| !path.contains("://")) {
        Some(l) => match held.map(|h| Demuxer::open_local(h, Default::default())) {
            Some(Ok(d)) => d,
            _ => {
                l.file(&path)?;
                Demuxer::open_local(&path, Default::default())?
            }
        },
        None => {
            let mut d = Demuxer::open(&path)?;
            if let Some(l) = limits {
                d.set_read_most(l.bytes);
            }
            d
        }
    };
    // (An address may hold a login or a key: hidden, as in the opening's errors.)
    let shown = crate::mux::redact(&path);
    let v = demux
        .streams
        .iter()
        .position(|s| s.video)
        .ok_or_else(|| io::Error::other(format!("{shown}: no picture")))?;
    let stream = &demux.streams[v];
    let mut dec = match limits {
        Some(l) => {
            // (Without a size here, the decoder keeps to the limit.)
            if stream.width > 0 && stream.height > 0 {
                l.picture(&shown, stream.width, stream.height)?;
            }
            // (The decoder counts a row filled up to its own alignment, so it gets some
            // room over the limit: a picture of exactly the limit was refused by it, as
            // "no picture decoded".)
            let room = (l.pixels / 8).max(1 << 16);
            let most = l.pixels.saturating_add(room).min(i64::MAX as u64) as i64;
            FileDecoder::open_bounded(stream, 4, most)?
        }
        None => FileDecoder::open(stream, None)?,
    };
    // (A packet names FFmpeg's stream number, not the place in `streams`: a timecode
    // track first in a camera's file makes them differ.)
    let v_idx = demux.streams[v].index;
    let first = |dec: &mut FileDecoder| -> io::Result<Option<T>> {
        match dec.receive()? {
            Some((f, _)) => {
                within(limits, &shown, f)?;
                make(f).map(Some)
            }
            None => Ok(None),
        }
    };
    // (An address has so long for all of it, however little it sends at a time.)
    let wait = path.contains("://").then(address_wait);
    let begun = std::time::Instant::now();
    let late = |w: Duration| {
        let why = format!("{shown}: no picture came within {} s", w.as_secs());
        io::Error::new(io::ErrorKind::TimedOut, why)
    };
    loop {
        if let Some(w) = wait {
            let left = w.saturating_sub(begun.elapsed());
            if left.is_zero() {
                return Err(late(w));
            }
            demux.set_read_timeout(Some(left));
        }
        let p = match (demux.read(), wait) {
            (Err(e), Some(w)) if e.kind() == io::ErrorKind::TimedOut => return Err(late(w)),
            (Err(e), Some(_)) => return Err(io::Error::new(e.kind(), format!("{shown}: {e}"))),
            (r, _) => r?,
        };
        let Some(p) = p else {
            break;
        };
        if p.stream != v_idx {
            continue;
        }
        dec.send_or_skip(&p)?;
        if let Some(f) = first(&mut dec)? {
            return Ok(f);
        }
    }
    dec.drain();
    first(&mut dec)?.ok_or_else(|| io::Error::other(format!("{shown}: no picture decoded")))
}

/// A picture file (PNG, JPEG, …: anything FFmpeg reads, its first frame) as 4:2:2 planes,
/// decoded once: for showing a still as it is, rather than playing it as a looped
/// one-frame file (the switcher's stills went through a 4K H.264 encode and decode at
/// 4–10 pictures a second). BT.709, limited range; with its alpha (SHQ7)
/// when the picture has one.
pub fn still(path: impl AsRef<Path>) -> io::Result<PlanarFrame> {
    first_picture(path, None, None, still_planar)
}

/// A picture file as [`still`] reads it, as straight RGBA instead (sRGB-encoded, full
/// range; opaque where the file has no alpha): (width, height, `width * height * 4`
/// bytes). For drawing it with other graphics (a title's logo), with no trip through
/// Y'CbCr.
pub fn still_rgba(path: impl AsRef<Path>) -> io::Result<(usize, usize, Vec<u8>)> {
    first_picture(path, None, None, still_rgba_of)
}

/// A picture to send: its planes in 8 bits a sample, or, when it goes out above that
/// ([`Output::send_planes_precise`]), in `precise` alone, the frame's having their sizes and
/// no samples (the output makes 8 bits for whoever takes no more).
#[derive(Clone)]
pub(crate) struct Sent {
    pub(crate) frame: PlanarFrame,
    pub(crate) precise: Option<Arc<Vec<Plane16>>>,
}

impl Sent {
    /// The memory its planes take, bytes.
    pub(super) fn bytes(&self) -> usize {
        let eight: usize = self.frame.planes.iter().map(|p| p.data.len()).sum();
        let sixteen: usize = self
            .precise
            .iter()
            .flat_map(|v| v.iter())
            .map(|p| 2 * p.data.len())
            .sum();
        eight + sixteen
    }

    /// Handed to `out`, in the bits it has.
    pub(crate) fn go(self, out: &Output) -> Result<(), SendError> {
        match self.precise {
            Some(p) => out.send_planes_precise(self.frame, p),
            None => out.send_planes(self.frame),
        }
    }
}

impl From<PlanarFrame> for Sent {
    fn from(frame: PlanarFrame) -> Self {
        Sent {
            frame,
            precise: None,
        }
    }
}

/// The bits a sample pictures of `format` go out with: 10 from one of 10 bits or more when
/// `ten_bit` says so, else 8. RGB is made 8-bit Y'CbCr here, and a picture with alpha goes
/// out as SHQ7, which receivers take in 8 bits: 8 for both.
pub(crate) fn sent_bits(format: ff::AVPixelFormat, ten_bit: bool) -> u8 {
    let (depth, alpha) = crate::media::depth_of(format);
    if ten_bit && depth >= 10 && !alpha && !crate::ffi::is_rgb(format) {
        10
    } else {
        8
    }
}

/// Whether the pictures of `out` may go out in 10 bits: wanted, not switched off for the
/// whole program, and not against the application's own description of them (`own_colour`:
/// there is none, the output is described as its pictures are).
pub(crate) fn may_send_ten(out: &Output, wanted: bool, own_colour: bool) -> bool {
    wanted
        && idn_common::switches::on("IDN_PLAYER_10BIT")
        && (own_colour || out.color_info().bits > 8)
}

/// How decoded pictures (a player's, a stream's, a camera's) are made ready to send: turned by
/// `rotation` degrees ([`rotated`]), in 10 bits where they have them and `ten_bit`
/// ([`sent_bits`]).
#[derive(Clone, Copy)]
pub(crate) struct Make {
    pub(crate) rotation: u16,
    pub(crate) ten_bit: bool,
}

impl Make {
    /// A decoded picture from memory or a mapped GPU surface (`uncached`), ready to send.
    /// The layout is [`to_planar`]'s at either depth.
    pub(crate) fn sent(
        self,
        f: FrameRef,
        scaler: &mut Option<Scaler>,
        scaled: &mut Option<Frame>,
        coded: Option<CodedPicture>,
        uncached: bool,
    ) -> io::Result<Sent> {
        if sent_bits(f.format(), self.ten_bit) == 8 {
            return to_planar_from(f, scaler, scaled, coded, uncached)
                .map(|pf| rotated(pf, self.rotation).into());
        }
        let (w, h) = f.size();
        let layout = if sends_420(&f) {
            Fourcc::Shq0
        } else {
            Fourcc::Shq2
        };
        let short = || io::Error::other("a picture's planes are smaller than its size");
        // Copied straight from the picture where its chroma goes out as it is; else (4:2:0
        // up to 1080p, 4:4:4, other formats) resampled in 10 bits first.
        let planes = if f.direct_16() == Some(layout) {
            f.planes_16(uncached)
        } else {
            let fmt = match layout {
                Fourcc::Shq0 => ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
                _ => ff::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
            };
            let dst = scaled_frame(scaled, (w, h), fmt)?;
            Scaler::run(scaler, f, dst)?;
            dst.as_ref().planes_16(false)
        };
        let mut planes = planes.ok_or_else(short)?;
        if f.full_range() {
            to_limited16(&mut planes);
        }
        let q = (self.rotation / 90) % 4;
        let (w, h) = turned_size((w, h), q);
        if q != 0 {
            let views = planes.each_ref().map(|p| (p.width, p.height, &p.data[..]));
            planes = turned_ycbcr(views, layout, (w, h), q).map(|(width, height, data)| Plane16 {
                width,
                height,
                data,
            });
        }
        Ok(Sent {
            frame: PlanarFrame {
                layout,
                width: w,
                height: h,
                planes: Arc::new(sizes_only(&layout.plane_sizes(w, h))),
                timestamp: None,
                timecode: None,
                own_clock: false,
                audio: None,
                coded,
                color: None,
            },
            precise: Some(Arc::new(planes.into())),
        })
    }
}

/// `scaled` as a frame of this size and format, made again when it is another.
fn scaled_frame(
    scaled: &mut Option<Frame>,
    (w, h): (usize, usize),
    fmt: ff::AVPixelFormat,
) -> io::Result<&Frame> {
    if scaled
        .as_ref()
        .is_none_or(|d| d.size() != (w, h) || d.format() != fmt)
    {
        *scaled = Some(Frame::alloc(w, h, fmt)?);
    }
    Ok(scaled.as_ref().expect("made above"))
}

/// As [`to_limited`] for 10-bit samples in the high bits (0–1023 as 0–65472).
fn to_limited16(planes: &mut [Plane16; 3]) {
    // The slopes 876/1023 (Y) and 896/1023 (Cb, Cr), × 65536.
    const Y: u32 = 56_119;
    const C: i32 = 57_400;
    let [y, chroma @ ..] = planes;
    for v in &mut y.data {
        *v = (4096 + ((u32::from(*v) * Y + (1 << 15)) >> 16)) as u16;
    }
    for v in chroma.iter_mut().flat_map(|p| &mut p.data) {
        *v = (32_768 + (((i32::from(*v) - 32_768) * C + (1 << 15)) >> 16)) as u16;
    }
}

/// A sample of a plane, 8 or 16 bits: planes of either turn the same way.
trait Sample: Copy + Default + Send + Sync {
    /// The mean of two, rounded up.
    fn mean(a: Self, b: Self) -> Self;
}

impl Sample for u8 {
    fn mean(a: u8, b: u8) -> u8 {
        (a as u16 + b as u16).div_ceil(2) as u8
    }
}

impl Sample for u16 {
    fn mean(a: u16, b: u16) -> u16 {
        (a as u32 + b as u32).div_ceil(2) as u16
    }
}

/// The size of a `w` × `h` picture after `q` quarter turns.
fn turned_size((w, h): (usize, usize), q: u16) -> (usize, usize) {
    if q.is_multiple_of(2) { (w, h) } else { (h, w) }
}

/// A picture turned counter-clockwise by `ccw` degrees (90, 180, 270): what the file's
/// display matrix asks for (a phone's portrait video went out lying on its side). 4:2:0
/// and 4:4:4 turn as they are. 4:2:2's chroma after a quarter turn is full width and half
/// height: averaged across and repeated down, back to 4:2:2.
pub(super) fn rotated(pf: PlanarFrame, ccw: u16) -> PlanarFrame {
    let q = (ccw / 90) % 4;
    if q == 0 || pf.planes.len() < 3 {
        return pf;
    }
    let (w, h) = turned_size((pf.width, pf.height), q);
    let view = |i: usize| {
        let p = &pf.planes[i];
        (p.width, p.height, &p.data[..])
    };
    let turned = turned_ycbcr([view(0), view(1), view(2)], pf.layout, (w, h), q);
    let mut planes: Vec<_> = turned
        .into_iter()
        .map(|(width, height, data)| idn_open_protocol::shq::Plane {
            width,
            height,
            data,
        })
        .collect();
    // Alpha (SHQ7) turns as luma does (it was left out, the layout
    // still SHQ7's four planes, and every picture was refused).
    planes.extend(pf.planes.get(3).map(|a| turn(a, q)));
    PlanarFrame {
        width: w,
        height: h,
        planes: Arc::new(planes),
        ..pf
    }
}

/// The Y, Cb and Cr planes (width, height, samples) of a `layout` picture after `q`
/// quarter turns, which make it `w` × `h` ([`rotated`]).
fn turned_ycbcr<T: Sample>(
    planes: [(usize, usize, &[T]); 3],
    layout: Fourcc,
    (w, h): (usize, usize),
    q: u16,
) -> [(usize, usize, Vec<T>); 3] {
    let chroma = |(pw, ph, d): (usize, usize, &[T])| {
        let (rw, rh) = turned_size((pw, ph), q);
        let t = turned(d, (pw, ph), q);
        // (Only 4:2:2's: 4:4:4's chroma was halved as if it were.)
        if q == 2 || !matches!(layout, Fourcc::Shq2 | Fourcc::Shq7) {
            return (rw, rh, t);
        }
        let cw = w.div_ceil(2);
        let mut data = Vec::with_capacity(cw * h);
        for row in 0..h {
            let src = &t[(row / 2).min(rh - 1) * rw..][..rw];
            data.extend(
                (0..cw).map(|x| T::mean(src[(2 * x).min(rw - 1)], src[(2 * x + 1).min(rw - 1)])),
            );
        }
        (cw, h, data)
    };
    // The planes on the shared worker pool (luma is two thirds of the work): no threads
    // started for each picture.
    let mut out = [None, None, None];
    idn_open_protocol::pool::for_each(out.iter_mut().collect(), |i, slot| {
        *slot = Some(if i == 0 {
            let (pw, ph, d) = planes[0];
            (w, h, turned(d, (pw, ph), q))
        } else {
            chroma(planes[i])
        });
    });
    out.map(|p| p.expect("turned"))
}

/// A plane turned counter-clockwise by `quarters` quarter turns (1–3).
pub(crate) fn turn(
    p: &idn_open_protocol::shq::Plane,
    quarters: u16,
) -> idn_open_protocol::shq::Plane {
    let (width, height) = turned_size((p.width, p.height), quarters);
    idn_open_protocol::shq::Plane {
        width,
        height,
        data: turned(&p.data, (p.width, p.height), quarters),
    }
}

/// The samples of a `w` × `h` plane after `quarters` quarter turns (1–3), in 64 × 64 tiles
/// read a source row at a time (a plain transpose read the source a column at a time, a
/// cache miss a sample).
fn turned<T: Sample>(d: &[T], (w, h): (usize, usize), quarters: u16) -> Vec<T> {
    if quarters == 2 {
        return d.iter().rev().copied().collect();
    }
    // Quarter turns: the result is h wide and w high. Source (x, y) goes to
    // counter-clockwise (y, w-1-x), clockwise (h-1-y, x).
    let mut out = vec![T::default(); w * h];
    const TILE: usize = 64;
    for ty in (0..h).step_by(TILE) {
        for tx in (0..w).step_by(TILE) {
            let xs = tx..(tx + TILE).min(w);
            for y in ty..(ty + TILE).min(h) {
                let src = &d[y * w..(y + 1) * w][xs.clone()];
                if quarters == 1 {
                    for (x, &v) in xs.clone().zip(src) {
                        out[(w - 1 - x) * h + y] = v;
                    }
                } else {
                    let col = h - 1 - y;
                    for (x, &v) in xs.clone().zip(src) {
                        out[x * h + col] = v;
                    }
                }
            }
        }
    }
    out
}
