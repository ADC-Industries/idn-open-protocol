//! Pictures as the compositor works on them: 8-bit Y'CbCr 4:2:2 planes, limited range
//! (Y 16–235, Cb/Cr 16–240), with an optional alpha plane (0–255), at the program size
//! (spec/extensions/idn-switcher.md §S.2). A program composed in 4:2:0 (§S.2a) is a
//! [`Frame`] whose [`sampling`](Frame::sampling) says so: its chroma planes have half the
//! rows.

use idn_common::sync::LockOk as _;
use idn_open_protocol::shq::{CoefPicture, Fourcc, Picture, Plane};
use std::sync::Arc;

/// An HDR source's picture at full precision (R.24 stage 2, idn-switcher.md §S.34): its
/// 16-bit Y, Cb, Cr (4:2:2, P216's scale), in its transfer, beside the 8-bit [`Frame`] the
/// rest of the switcher uses. An HDR program's compositor takes these instead of lifting
/// the 8-bit picture, so the source keeps its highlights. Empty planes: none at 16 bits,
/// but the 8-bit samples are already in that transfer (copied up, not lifted).
pub struct Hdr16 {
    pub transfer: idn_open_protocol::color::Transfer,
    pub y: Vec<u16>,
    pub cb: Vec<u16>,
    pub cr: Vec<u16>,
}

/// Frames that have their [`Hdr16`] (kept beside them, not in them: the picture's own
/// `Arc` carries it to the compositor; a picture made from it, scaled or filtered, has
/// none and is lifted).
static HDR16: std::sync::Mutex<Vec<(std::sync::Weak<Frame>, Arc<Hdr16>)>> =
    std::sync::Mutex::new(Vec::new());

/// Gives `f` its full-precision planes.
pub fn attach_hdr16(f: &Arc<Frame>, h: Arc<Hdr16>) {
    let mut v = HDR16.lock_ok();
    v.retain(|(w, _)| w.strong_count() > 0);
    v.push((Arc::downgrade(f), h));
}

/// `f`'s full-precision planes, if it has them.
pub fn hdr16_of(f: &Arc<Frame>) -> Option<Arc<Hdr16>> {
    let v = HDR16.lock_ok();
    v.iter()
        .find(|(w, _)| std::ptr::eq(w.as_ptr(), Arc::as_ptr(f)))
        .map(|(_, h)| h.clone())
}

/// How a picture's chroma is laid out (§S.2a): every row (4:2:2) or every other row
/// (4:2:0). Both are half width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sampling {
    /// 4:2:2: `cb` and `cr` are `(width + 1) / 2` × `height`.
    #[default]
    S422,
    /// 4:2:0: `cb` and `cr` are `(width + 1) / 2` × `(height + 1) / 2`, as H.264 and HEVC
    /// pictures are.
    S420,
}

impl Sampling {
    /// The chroma planes' rows for a picture `height` rows high.
    pub fn chroma_height(self, height: usize) -> usize {
        match self {
            Sampling::S422 => height,
            Sampling::S420 => height.div_ceil(2),
        }
    }

    /// The plane layout an output is sent with (no alpha).
    pub fn fourcc(self) -> Fourcc {
        match self {
            Sampling::S422 => Fourcc::Shq2,
            Sampling::S420 => Fourcc::Shq0,
        }
    }

    /// As the state says it: `4:2:2` or `4:2:0`.
    pub fn name(self) -> &'static str {
        match self {
            Sampling::S422 => "4:2:2",
            Sampling::S420 => "4:2:0",
        }
    }

    /// The chroma row that serves picture row `row`: the same row (4:2:2), or half of it
    /// (4:2:0).
    pub fn chroma_row(self, row: usize) -> usize {
        match self {
            Sampling::S422 => row,
            Sampling::S420 => row / 2,
        }
    }

    /// The picture rows chroma row `j` serves in a picture `height` rows high: itself
    /// twice (4:2:2), or the pair `2j` and `2j + 1` (4:2:0; an odd height's last row
    /// alone, given twice).
    pub fn rows_of(self, j: usize, height: usize) -> (usize, usize) {
        match self {
            Sampling::S422 => (j, j),
            Sampling::S420 => (2 * j, (2 * j + 1).min(height.saturating_sub(1))),
        }
    }
}

/// The mean of two samples, rounded up: how a pair of 4:2:2 chroma rows makes one 4:2:0 row
/// (as [`Frame::into_420`] and the GPU's 4:2:0 compositor do).
#[inline]
pub fn mean_up(a: u8, b: u8) -> u8 {
    (a as u16 + b as u16).div_ceil(2) as u8
}

/// A picture: `cb` and `cr` are `(width + 1) / 2` samples wide, full height (4:2:2), or
/// half the rows when [`sampling`](Frame::sampling) is 4:2:0 (a program composed so).
#[derive(Debug, PartialEq)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
    /// Its chroma's rows: 4:2:2 (every picture but a program composed in 4:2:0, §S.2a).
    pub sampling: Sampling,
    /// Coverage, 0 (transparent) to 255 (opaque); `None`: opaque.
    pub a: Option<Vec<u8>>,
    /// A picture that came as coefficients, for the GPU to reconstruct (perf queue 2b),
    /// its planes empty (`a` is `Some(empty)` when it has alpha). On the CPU it is
    /// reconstructed where samples are needed ([`Frame::pixels`], [`Frame::scaled`]).
    pub coefs: Option<Arc<CoefPicture>>,
    /// A picture kept on the GPU (§E.27: a source on this machine's, or one decoded there),
    /// its planes empty: copied into the compositor's buffers on the GPU, read back where
    /// samples are needed ([`Frame::pixels`]).
    pub gpu: Option<Arc<OnGpu>>,
}

/// A picture on the compositor's GPU: its planes (4:2:0 or 4:2:2) in a buffer there.
pub struct OnGpu {
    #[cfg(feature = "gpu")]
    pub picture: idn_open_protocol::gpu::GpuPicture,
    #[cfg(feature = "gpu")]
    pub hand: idn_open_protocol::gpu::GpuHandIn,
}

impl std::fmt::Debug for OnGpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnGpu")
    }
}

impl PartialEq for OnGpu {
    /// The same picture only.
    fn eq(&self, other: &OnGpu) -> bool {
        std::ptr::eq(self, other)
    }
}

impl OnGpu {
    /// Its samples, read back (4:2:2, or 4:2:0 as decoded).
    #[cfg(feature = "gpu")]
    fn read(&self) -> Result<Picture, String> {
        self.read_of(&self.picture)
    }

    /// Shrunk to `w` × `h` on the GPU, then read back: a tile's worth, not the whole
    /// picture (the multiview's tiles of 2160p pictures kept there read each whole, 50-140
    /// ms of a frame, lab 381).
    #[cfg(feature = "gpu")]
    fn read_shrunk(&self, w: usize, h: usize) -> Result<Picture, String> {
        static SHRINK: std::sync::Mutex<
            Option<(Option<u64>, Arc<idn_open_protocol::gpu::PlaneShrink>)>,
        > = std::sync::Mutex::new(None);
        let at = &self.picture.planes;
        let (pw, ph) = (at[0].width as usize, at[0].height as usize);
        let sizes: Vec<(u32, u32)> = at
            .iter()
            .take(3)
            .map(|p| {
                (
                    (p.width as usize * w).div_ceil(pw.max(1)) as u32,
                    (p.height as usize * h).div_ceil(ph.max(1)) as u32,
                )
            })
            .collect();
        let shrink = {
            let mut s = SHRINK.lock_ok();
            let key = idn_open_protocol::gpu::device_key(&self.hand.device);
            if s.as_ref().is_none_or(|(k, _)| key.is_none() || *k != key) {
                *s = Some((
                    key,
                    Arc::new(idn_open_protocol::gpu::PlaneShrink::new(&self.hand.device)),
                ));
            }
            s.as_ref().expect("made above").1.clone()
        };
        let small = shrink
            .run(&self.hand, &self.picture, &sizes)
            .ok_or("not shrunk on the GPU")?;
        self.read_of(&small)
    }

    #[cfg(feature = "gpu")]
    fn read_of(&self, picture: &idn_open_protocol::gpu::GpuPicture) -> Result<Picture, String> {
        let planes = picture.read_planes(&self.hand).map_err(|e| e.to_string())?;
        let at = &picture.planes;
        let (w, h) = (at[0].width as usize, at[0].height as usize);
        let full = at.get(1).is_some_and(|c| c.height as usize == h);
        Ok(Picture {
            fourcc: if full { Fourcc::Shq2 } else { Fourcc::Shq0 },
            width: w,
            height: h,
            format: idn_open_protocol::shq::Format::New,
            quality: 100,
            short_dc: false,
            high_precision: false,
            planes: planes
                .into_iter()
                .zip(at)
                .map(|(data, a)| Plane {
                    width: a.width as usize,
                    height: a.height as usize,
                    data,
                })
                .collect(),
            precise: None,
            coefficients: None,
        })
    }
}

/// A colour as Y'CbCr, limited range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ycc(pub u8, pub u8, pub u8);

impl Ycc {
    pub const BLACK: Ycc = Ycc(16, 128, 128);
    pub const WHITE: Ycc = Ycc(235, 128, 128);

    /// From full-range RGB (BT.709).
    pub fn from_rgb(r: u8, g: u8, b: u8) -> Ycc {
        let rgb = [r, g, b].map(|v| v as f32 / 255.0);
        let q = |v: f32| v.round().clamp(0.0, 255.0) as u8;
        let [y, cb, cr] = BT709.rgb_to_ycbcr(rgb).map(q);
        Ycc(y, cb, cr)
    }
}

impl Ycc {
    /// To full-range RGB (BT.709), as `#rrggbb`.
    pub fn to_hex(self) -> String {
        let q = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
        let [r, g, b] = ycc_to_rgb(self.0 as f32, self.1 as f32, self.2 as f32).map(q);
        format!("#{r:02x}{g:02x}{b:02x}")
    }
}

/// The switcher's Y'CbCr: BT.709, limited range (the library's colour terms).
static BT709: std::sync::LazyLock<idn_open_protocol::color::ColorConfig> =
    std::sync::LazyLock::new(idn_open_protocol::color::ColorConfig::default);

/// A sample of the switcher's Y'CbCr (BT.709, limited; fractions allowed) as R'G'B', 0 to
/// 1, not clamped.
pub(crate) fn ycc_to_rgb(y: f32, cb: f32, cr: f32) -> [f32; 3] {
    BT709.ycbcr_to_rgb(y, cb, cr)
}

impl Clone for Frame {
    /// A copy whose planes come from the memory dropped frames hand back (else each
    /// compose step starts from fresh pages, a 2160p frame's 16 MB faulted in each time).
    fn clone(&self) -> Frame {
        let copy = |v: &Vec<u8>| {
            if v.is_empty() {
                return Vec::new();
            }
            let mut d = Plane::buffer(v.len());
            d.copy_from_slice(v);
            d
        };
        Frame {
            width: self.width,
            height: self.height,
            y: copy(&self.y),
            cb: copy(&self.cb),
            cr: copy(&self.cr),
            a: self.a.as_ref().map(copy),
            sampling: self.sampling,
            coefs: self.coefs.clone(),
            gpu: self.gpu.clone(),
        }
    }
}

impl Drop for Frame {
    /// Its planes go back to the decoder for its next picture (an input's planes are the
    /// decoder's, [`Frame::from_owned`]); elsewhere they are simply freed.
    fn drop(&mut self) {
        let t = std::mem::take;
        for data in [t(&mut self.y), t(&mut self.cb), t(&mut self.cr)]
            .into_iter()
            .chain(self.a.take())
        {
            if data.capacity() > 0 {
                Plane {
                    width: 0,
                    height: 0,
                    data,
                }
                .recycle();
            }
        }
    }
}

impl Frame {
    /// The chroma planes' width for a picture `width` wide.
    pub fn chroma_width(width: usize) -> usize {
        width.div_ceil(2)
    }

    /// The chroma planes' rows: the height, or half of it for a 4:2:0 picture.
    pub fn chroma_height(&self) -> usize {
        self.sampling.chroma_height(self.height)
    }

    /// This picture (its planes in memory, limited range) as a JPEG at `quality` (1–100),
    /// by `idn_common::jpeg`; empty for a picture whose planes aren't here.
    pub fn jpeg(&self, quality: u8) -> Vec<u8> {
        idn_common::jpeg::encode(
            &idn_common::jpeg::Planes {
                width: self.width,
                height: self.height,
                y: &self.y,
                cb: &self.cb,
                cr: &self.cr,
                limited: true,
                sampling: match self.sampling {
                    Sampling::S422 => idn_common::jpeg::Sampling::S422,
                    Sampling::S420 => idn_common::jpeg::Sampling::S420,
                },
            },
            quality,
        )
    }

    /// This picture with 4:2:0 chroma (§S.2a): each pair of chroma rows averaged into one,
    /// rounded up, as an encoder takes 4:2:2 down to 4:2:0 (`idn-ffmpeg`'s `to_nv12`), so
    /// the program is the same whichever does it. The last row of an odd height stands
    /// alone. Alpha and the luma are kept as they are; a 4:2:0 picture comes back as it is.
    pub fn into_420(self) -> Frame {
        if self.sampling == Sampling::S420 {
            return self;
        }
        if self.deferred() {
            return self.pixels().into_420();
        }
        let (cw, h) = (Frame::chroma_width(self.width), self.height);
        let ch = Sampling::S420.chroma_height(h);
        let halve = |c: &[u8]| -> Vec<u8> {
            let mut out = Plane::buffer(cw * ch);
            for (j, row) in out.chunks_exact_mut(cw.max(1)).enumerate().take(ch) {
                let (r0, r1) = (2 * j, (2 * j + 1).min(h - 1));
                let (a, b) = (&c[r0 * cw..][..cw], &c[r1 * cw..][..cw]);
                for ((o, &p), &q) in row.iter_mut().zip(a).zip(b) {
                    *o = mean_up(p, q);
                }
            }
            out
        };
        let mut f = self;
        if cw == 0 || h == 0 || f.cb.len() < cw * h || f.cr.len() < cw * h {
            // (Nothing to halve: sizes only, or no picture.)
            f.sampling = Sampling::S420;
            return f;
        }
        let (cb, cr) = (halve(&f.cb), halve(&f.cr));
        let old = (
            std::mem::replace(&mut f.cb, cb),
            std::mem::replace(&mut f.cr, cr),
        );
        for data in [old.0, old.1] {
            Plane {
                width: 0,
                height: 0,
                data,
            }
            .recycle();
        }
        f.sampling = Sampling::S420;
        f
    }

    /// This picture with 4:2:2 chroma: a 4:2:0 picture's chroma rows each written twice
    /// (the one up-conversion an output that needs 4:2:2 gets, §S.2a); a 4:2:2 picture
    /// comes back as it is.
    pub fn into_422(self) -> Frame {
        if self.sampling == Sampling::S422 {
            return self;
        }
        let (cw, h) = (Frame::chroma_width(self.width), self.height);
        let ch = Sampling::S420.chroma_height(h);
        let mut f = self;
        if cw == 0 || h == 0 || f.cb.len() < cw * ch || f.cr.len() < cw * ch {
            f.sampling = Sampling::S422;
            return f;
        }
        let double = |c: &[u8]| -> Vec<u8> {
            let mut out = Plane::buffer(cw * h);
            for (r, row) in out.chunks_exact_mut(cw).enumerate().take(h) {
                row.copy_from_slice(&c[(r / 2) * cw..][..cw]);
            }
            out
        };
        let (cb, cr) = (double(&f.cb), double(&f.cr));
        let old = (
            std::mem::replace(&mut f.cb, cb),
            std::mem::replace(&mut f.cr, cr),
        );
        for data in [old.0, old.1] {
            Plane {
                width: 0,
                height: 0,
                data,
            }
            .recycle();
        }
        f.sampling = Sampling::S422;
        f
    }

    /// This picture with its chroma laid out as `s` ([`into_420`](Self::into_420) or
    /// [`into_422`](Self::into_422)); as it is when it already is.
    pub fn into_sampling(self, s: Sampling) -> Frame {
        match s {
            Sampling::S420 => self.into_420(),
            Sampling::S422 => self.into_422(),
        }
    }

    /// Whether its planes hold samples here (not sizes only, not coefficients, not a
    /// picture kept on the GPU).
    pub fn has_samples(&self) -> bool {
        !self.deferred() && self.width > 0 && self.y.len() == self.width * self.height
    }

    /// A picture of one colour, opaque.
    pub fn solid(width: usize, height: usize, c: Ycc) -> Frame {
        Frame::solid_as(width, height, c, Sampling::S422)
    }

    /// A picture of one colour, opaque, its chroma laid out as `s`.
    pub fn solid_as(width: usize, height: usize, c: Ycc, s: Sampling) -> Frame {
        let (cw, ch) = (Frame::chroma_width(width), s.chroma_height(height));
        Frame {
            width,
            height,
            y: vec![c.0; width * height],
            cb: vec![c.1; cw * ch],
            cr: vec![c.2; cw * ch],
            a: None,
            sampling: s,
            coefs: None,
            gpu: None,
        }
    }

    /// Black.
    pub fn black(width: usize, height: usize) -> Frame {
        Frame::solid(width, height, Ycc::BLACK)
    }

    /// A decoded picture in any layout, as 4:2:2 (with its alpha when it has one).
    /// As [`Frame::from_picture`], taking the picture: 4:2:2 planes of exactly the
    /// picture's size (SpeedHQ's usual layout, every width since the decoder writes the
    /// visible samples only) become the frame's as they are, with no copy (each input's
    /// pictures were copied, 7% of a switcher with four 1080p30 inputs); others are
    /// converted and the picture's memory goes back to the decoder.
    pub fn from_owned(p: Picture) -> Frame {
        Frame::from_owned_as(p, false)
    }

    /// As [`from_owned`](Self::from_owned); with `keep_420`, a 4:2:0 picture whose planes
    /// are exactly its size stays 4:2:0, its planes the frame's with no copy (§S.2a: the
    /// CPU compositor working in 4:2:0 takes it so, its chroma rows never doubled).
    pub fn from_owned_as(p: Picture, keep_420: bool) -> Frame {
        let (w, h) = (p.width, p.height);
        if keep_420 && p.coefficients.is_none() && p.fourcc == Fourcc::Shq0 {
            let (cw, ch) = (Frame::chroma_width(w), Sampling::S420.chroma_height(h));
            let fits = |pl: &Plane, pw: usize, ph: usize| {
                pl.width == pw && pl.height == ph && pl.data.len() == pw * ph
            };
            if p.planes.len() == 3
                && fits(&p.planes[0], w, h)
                && fits(&p.planes[1], cw, ch)
                && fits(&p.planes[2], cw, ch)
            {
                let mut planes = p.planes.into_iter().map(|pl| pl.data);
                let (y, cb, cr) = (
                    planes.next().unwrap_or_default(),
                    planes.next().unwrap_or_default(),
                    planes.next().unwrap_or_default(),
                );
                return Frame {
                    width: w,
                    height: h,
                    y,
                    cb,
                    cr,
                    a: None,
                    sampling: Sampling::S420,
                    coefs: None,
                    gpu: None,
                };
            }
        }
        if let Some(c) = p.coefficients {
            return Frame {
                width: w,
                height: h,
                y: Vec::new(),
                cb: Vec::new(),
                cr: Vec::new(),
                a: c.fourcc.has_alpha().then(Vec::new),
                sampling: Sampling::S422,
                coefs: Some(c),
                gpu: None,
            };
        }
        let cw = Frame::chroma_width(w);
        let fits =
            |pl: &Plane, pw: usize| pl.width == pw && pl.height == h && pl.data.len() == pw * h;
        let as_is = matches!(p.fourcc, Fourcc::Shq2 | Fourcc::Shq7)
            && p.planes.len() >= 3
            && fits(&p.planes[0], w)
            && fits(&p.planes[1], cw)
            && fits(&p.planes[2], cw)
            && (!p.fourcc.has_alpha() || p.planes.get(3).is_some_and(|a| fits(a, w)));
        if !as_is {
            let f = Frame::from_picture(&p);
            p.recycle();
            return f;
        }
        let mut planes = p.planes.into_iter().map(|pl| pl.data);
        let (y, cb, cr) = (
            planes.next().unwrap_or_default(),
            planes.next().unwrap_or_default(),
            planes.next().unwrap_or_default(),
        );
        let a = planes.next();
        Frame {
            width: w,
            height: h,
            y,
            cb,
            cr,
            a,
            sampling: Sampling::S422,
            coefs: None,
            gpu: None,
        }
    }

    pub fn from_picture(p: &Picture) -> Frame {
        let (w, h) = (p.width, p.height);
        let cw = Frame::chroma_width(w);
        let y = crop(&p.planes[0], w, h);
        let chroma = |pl: &Plane| -> Vec<u8> {
            match p.fourcc {
                Fourcc::Shq2 | Fourcc::Shq7 => crop(pl, cw, h),
                // 4:2:0: each chroma row serves two picture rows.
                Fourcc::Shq0 => {
                    let mut out = Vec::with_capacity(cw * h);
                    // Whole rows copied (each twice), not sample by sample.
                    if pl.width >= cw && pl.height > 0 && pl.data.len() >= pl.width * pl.height {
                        for row in 0..h {
                            let r = (row / 2).min(pl.height - 1);
                            out.extend_from_slice(&pl.data[r * pl.width..][..cw]);
                        }
                        return out;
                    }
                    for row in 0..h {
                        let r = (row / 2).min(pl.height.saturating_sub(1));
                        out.extend((0..cw).map(|x| sample(pl, x, r)));
                    }
                    out
                }
                // 4:4:4: two chroma samples become one.
                Fourcc::Shq4 | Fourcc::Shq9 => {
                    let mut out = Vec::with_capacity(cw * h);
                    for row in 0..h {
                        out.extend((0..cw).map(|x| {
                            let a = sample(pl, 2 * x, row) as u16;
                            let b = sample(pl, (2 * x + 1).min(w - 1), row) as u16;
                            (a + b).div_ceil(2) as u8
                        }));
                    }
                    out
                }
            }
        };
        Frame {
            width: w,
            height: h,
            y,
            cb: chroma(&p.planes[1]),
            cr: chroma(&p.planes[2]),
            a: p.fourcc.has_alpha().then(|| crop(&p.planes[3], w, h)),
            sampling: Sampling::S422,
            coefs: None,
            gpu: None,
        }
    }

    /// The picture with its samples: itself, or reconstructed on the CPU from its
    /// coefficients.
    pub fn pixels(&self) -> Frame {
        #[cfg(feature = "gpu")]
        if let Some(g) = &self.gpu {
            return match g.read() {
                Ok(p) => Frame::from_owned(p),
                Err(_) => Frame::black(self.width, self.height),
            };
        }
        match &self.coefs {
            Some(c) => Frame::from_owned(idn_open_protocol::shq::reconstruct(c)),
            None => self.clone(),
        }
    }

    /// Whether its samples aren't here (coefficients, or kept on the GPU): those who need
    /// them take [`pixels`](Self::pixels).
    pub fn deferred(&self) -> bool {
        self.coefs.is_some() || self.gpu.is_some()
    }

    /// A picture kept on the GPU (§E.27), as decoded or received there: its sizes, no
    /// samples here.
    #[cfg(feature = "gpu")]
    pub fn on_gpu(
        picture: idn_open_protocol::gpu::GpuPicture,
        hand: idn_open_protocol::gpu::GpuHandIn,
    ) -> Frame {
        let (w, h) = (
            picture.planes[0].width as usize,
            picture.planes[0].height as usize,
        );
        Frame {
            width: w,
            height: h,
            y: Vec::new(),
            cb: Vec::new(),
            cr: Vec::new(),
            a: None,
            sampling: Sampling::S422,
            coefs: None,
            gpu: Some(Arc::new(OnGpu { picture, hand })),
        }
    }

    /// The planes as an output sends them (Y, Cb, Cr as its [`sampling`](Self::sampling)
    /// lays them out; the alpha is dropped: the program is opaque).
    pub fn into_planes(mut self) -> Vec<Plane> {
        if self.deferred() {
            return self.pixels().into_planes();
        }
        let (cw, ch) = (Frame::chroma_width(self.width), self.chroma_height());
        let t = std::mem::take;
        vec![
            Plane {
                width: self.width,
                height: self.height,
                data: t(&mut self.y),
            },
            Plane {
                width: cw,
                height: ch,
                data: t(&mut self.cb),
            },
            Plane {
                width: cw,
                height: ch,
                data: t(&mut self.cr),
            },
        ]
    }

    /// The alpha at a pixel (255 without an alpha plane).
    pub fn alpha(&self, x: usize, y: usize) -> u8 {
        self.a
            .as_ref()
            .and_then(|a| a.get(y * self.width + x).copied())
            .unwrap_or(255)
    }

    /// This picture fitted into `width` × `height`: scaled keeping its aspect, centred,
    /// the rest black (transparent when it has alpha), always 4:2:2. The same picture when
    /// it fits exactly.
    pub fn fitted(&self, width: usize, height: usize) -> Frame {
        if (self.width, self.height) == (width, height) {
            return self.pixels().into_422();
        }
        let s = (width as f64 / self.width.max(1) as f64)
            .min(height as f64 / self.height.max(1) as f64);
        let (sw, sh) = (
            ((self.width as f64 * s).round() as usize).clamp(1, width),
            ((self.height as f64 * s).round() as usize).clamp(1, height),
        );
        let scaled = self.scaled((0.0, 0.0, 1.0, 1.0), sw, sh);
        let mut out = Frame::black(width, height);
        if self.a.is_some() {
            out.a = Some(vec![0; width * height]);
        }
        // Even x offset, so chroma columns line up.
        let (ox, oy) = (((width - sw) / 2) & !1, (height - sh) / 2);
        out.paste(&scaled, ox, oy);
        out
    }

    /// As [`fitted`](Self::fitted), its chroma laid out as `s` (§S.2a). Scaled, the
    /// picture is fitted at 4:2:2 and each pair of chroma rows averaged, as the GPU's
    /// 4:2:0 compositor makes a scaled layer; at its own size it is only converted (a
    /// 4:2:0 picture for a 4:2:0 compositor: copied as it is).
    pub fn fitted_as(&self, width: usize, height: usize, s: Sampling) -> Frame {
        if (self.width, self.height) == (width, height) {
            return self.pixels().into_sampling(s);
        }
        self.fitted(width, height).into_sampling(s)
    }

    /// The part `crop` (x0, y0, x1, y1 as fractions of the picture) scaled to exactly
    /// `width` × `height`, bilinear (8-bit weights, rows in parallel), as 4:2:2.
    pub fn scaled(&self, crop: (f64, f64, f64, f64), width: usize, height: usize) -> Frame {
        #[cfg(feature = "gpu")]
        if let Some(g) = &self.gpu
            && crop == (0.0, 0.0, 1.0, 1.0)
            && width <= self.width
            && height <= self.height
            && let Ok(p) = g.read_shrunk(width, height)
        {
            // Shrunk there: the size asked for exactly.
            return Frame::from_owned(p);
        }
        if self.gpu.is_some() {
            return self.pixels().scaled(crop, width, height);
        }
        // From coefficients: reconstructed first, at half size when that is still at
        // least what is shown (the multiview's tiles), a quarter of the work.
        if let Some(c) = &self.coefs {
            let shown = |a: f64, b: f64, n: usize| ((b - a) * n as f64 / 2.0) as usize;
            let half = width <= shown(crop.0, crop.2, self.width)
                && height <= shown(crop.1, crop.3, self.height);
            let src = if half {
                Frame::from_owned(idn_open_protocol::shq::reconstruct_half(c))
            } else {
                self.pixels()
            };
            return src.scaled(crop, width, height);
        }
        let cw = Frame::chroma_width(width);
        let scw = Frame::chroma_width(self.width);
        // Each plane on the library's worker pool, in bands (threads started for each
        // plane and band cost more than the scaling). A 4:2:0 picture's chroma is scaled
        // from its own rows: the result is 4:2:2 either way.
        let (w, h, ch) = (self.width, self.height, self.chroma_height());
        let mut planes = vec![
            (&self.y[..], w, h, width, height),
            (&self.cb[..], scw, ch, cw, height),
            (&self.cr[..], scw, ch, cw, height),
        ];
        if let Some(a) = &self.a {
            planes.push((&a[..], w, h, width, height));
        }
        let mut out = idn_open_protocol::scale::bilinear_planes(&planes, crop).into_iter();
        let (y, cb, cr) = (
            out.next().unwrap_or_default(),
            out.next().unwrap_or_default(),
            out.next().unwrap_or_default(),
        );
        let a = out.next();
        Frame {
            width,
            height,
            y,
            cb,
            cr,
            a,
            sampling: Sampling::S422,
            coefs: None,
            gpu: None,
        }
    }

    /// Copies `src` into this picture with its top left at (`x`, `y`) (`x` even), clipped;
    /// alpha too, where both have it. Either may be 4:2:0 (§S.2a): each chroma row of this
    /// picture takes `src`'s for the picture rows it serves, and a 4:2:0 row only half
    /// covered (an odd `y`, or `src`'s rows differing) the mean of its two rows, rounded
    /// up, as [`into_420`](Self::into_420) of the 4:2:2 paste.
    pub fn paste(&mut self, src: &Frame, x: usize, y: usize) {
        if src.deferred() {
            return self.paste(&src.pixels(), x, y);
        }
        let rows = src.height.min(self.height.saturating_sub(y));
        let n = src.width.min(self.width.saturating_sub(x));
        if rows == 0 || n == 0 {
            return;
        }
        for row in 0..rows {
            let (d, s) = ((y + row) * self.width + x, row * src.width);
            self.y[d..d + n].copy_from_slice(&src.y[s..s + n]);
            if let (Some(da), Some(sa)) = (self.a.as_mut(), src.a.as_ref()) {
                da[d..d + n].copy_from_slice(&sa[s..s + n]);
            }
        }
        let (cw, scw) = (
            Frame::chroma_width(self.width),
            Frame::chroma_width(src.width),
        );
        let cn = scw.min(cw.saturating_sub(x / 2));
        let (h, mine, theirs) = (self.height, self.sampling, src.sampling);
        // `src`'s chroma row (its start) for picture row `k` of this one, where it covers it.
        let from = |k: usize| (k >= y && k < y + rows).then(|| theirs.chroma_row(k - y) * scw);
        for j in mine.chroma_row(y)..=mine.chroma_row(y + rows - 1) {
            let (k0, k1) = mine.rows_of(j, h);
            let d = j * cw + x / 2;
            for (dst, s) in [(&mut self.cb, &src.cb), (&mut self.cr, &src.cr)] {
                match (from(k0), from(k1)) {
                    (Some(a), Some(b)) if a == b => {
                        dst[d..d + cn].copy_from_slice(&s[a..a + cn]);
                    }
                    (a, b) => {
                        for i in 0..cn {
                            let keep = dst[d + i];
                            let p = a.map_or(keep, |a| s[a + i]);
                            let q = b.map_or(keep, |b| s[b + i]);
                            dst[d + i] = mean_up(p, q);
                        }
                    }
                }
            }
        }
    }
}

fn sample(p: &Plane, x: usize, y: usize) -> u8 {
    let x = x.min(p.width.saturating_sub(1));
    let y = y.min(p.height.saturating_sub(1));
    p.data.get(y * p.width + x).copied().unwrap_or(128)
}

/// A plane's top-left `w` × `h` (padded by repeating the edge if the plane is smaller).
fn crop(p: &Plane, w: usize, h: usize) -> Vec<u8> {
    if p.width == w && p.height == h {
        return p.data.clone();
    }
    let mut out = Vec::with_capacity(w * h);
    // A plane wide enough: whole rows (the last repeated below it), not sample by sample.
    if p.width >= w && p.height > 0 && p.data.len() >= p.width * p.height {
        for y in 0..h {
            out.extend_from_slice(&p.data[y.min(p.height - 1) * p.width..][..w]);
        }
        return out;
    }
    for y in 0..h {
        out.extend((0..w).map(|x| sample(p, x, y)));
    }
    out
}

/// A 4:2:2 test picture with something different in each sample (seeded by `seed`): luma by
/// pixel; chroma by column and by pair of rows, each pair alike as a 4:2:0 picture written
/// up is, or by column only (`flat`: alike all the way down, so scaling it from its own
/// rows or from their 4:2:0 half is the same).
#[cfg(test)]
pub(crate) fn varied(w: usize, h: usize, seed: usize, flat: bool) -> Frame {
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    for r in 0..h {
        for x in 0..w {
            f.y[r * w + x] = (16 + (x * 7 + r * 13 + seed * 31) % 220) as u8;
        }
        let rr = if flat { 0 } else { r / 2 };
        for c in 0..cw {
            f.cb[r * cw + c] = (16 + (c * 11 + rr * 5 + seed * 17) % 225) as u8;
            f.cr[r * cw + c] = (16 + (c * 3 + rr * 19 + seed * 7) % 225) as u8;
        }
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1080p 4:2:0 picture into the compositor's 4:2:2 (the CPU path's cost per input
    /// picture). `cargo test -p idn-switcher --release from_picture_420_speed -- --nocapture`
    #[test]
    fn from_picture_420_speed() {
        let (w, h) = (1920usize, 1080usize);
        let (cw, ch) = (w / 2, h / 2);
        let plane = |pw: usize, ph: usize| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph).map(|i| (i % 251) as u8).collect(),
        };
        let p = Picture {
            fourcc: Fourcc::Shq0,
            width: w,
            height: h,
            format: idn_open_protocol::shq::Format::New,
            quality: 100,
            short_dc: false,
            high_precision: false,
            planes: vec![plane(w, h), plane(cw, ch), plane(cw, ch)],
            precise: None,
            coefficients: None,
        };
        let n = 30;
        let t = std::time::Instant::now();
        let mut f = Frame::from_picture(&p);
        for _ in 1..n {
            f = Frame::from_picture(&p);
        }
        let ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
        eprintln!("4:2:0 → 4:2:2, 1080p: {ms:.2} ms a picture");
        // Each chroma row twice.
        assert_eq!(f.cb.len(), cw * h);
        assert_eq!(&f.cb[..cw], &f.cb[cw..2 * cw]);
        assert_eq!(&f.cb[..cw], &p.planes[1].data[..cw]);
    }

    /// A picture as a JPEG: well formed, smaller than its samples; odd sizes too.
    #[test]
    fn a_frame_makes_a_jpeg() {
        for (w, h) in [(320, 180), (321, 181)] {
            let mut f = Frame::solid(w, h, Ycc::from_rgb(200, 30, 30));
            for i in 0..f.y.len() / 2 {
                f.y[i] = 16 + (i % 200) as u8;
            }
            let j = f.jpeg(80);
            assert_eq!(&j[..2], &[0xff, 0xd8]);
            assert_eq!(&j[j.len() - 2..], &[0xff, 0xd9]);
            assert!(j.len() < w * h, "{} bytes", j.len());
        }
    }

    #[test]
    fn colours_go_both_ways() {
        for hex in ["#203060", "#ff0000", "#000000", "#ffffff", "#808080"] {
            let r = u8::from_str_radix(&hex[1..3], 16).unwrap();
            let g = u8::from_str_radix(&hex[3..5], 16).unwrap();
            let b = u8::from_str_radix(&hex[5..7], 16).unwrap();
            let back = Ycc::from_rgb(r, g, b).to_hex();
            // 8-bit limited range loses a little: within 2 per channel.
            let d = |i: usize| {
                (u8::from_str_radix(&back[i..i + 2], 16).unwrap() as i32
                    - u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as i32)
                    .abs()
            };
            assert!(
                d(1) <= 2 && d(3) <= 2 && d(5) <= 2,
                "{hex} came back {back}"
            );
        }
    }

    #[test]
    fn fitting_letterboxes_and_keeps_colour() {
        let red = Ycc::from_rgb(255, 0, 0);
        let f = Frame::solid(640, 480, red).fitted(1920, 1080);
        assert_eq!((f.width, f.height), (1920, 1080));
        // 4:3 in 16:9: 1440 wide, centred; black bars left and right.
        assert_eq!(f.y[540 * 1920 + 960], red.0);
        assert_eq!(f.y[540 * 1920 + 100], 16);
        assert_eq!(f.cr[540 * 960 + 480], red.2);
        assert_eq!(f.cr[540 * 960 + 50], 128);
    }

    #[test]
    fn a_crop_scales_the_part() {
        // Left half white, right half black; the right half scaled up is all black.
        let mut f = Frame::black(64, 32);
        for row in 0..32 {
            for x in 0..32 {
                f.y[row * 64 + x] = 235;
            }
        }
        let right = f.scaled((0.5, 0.0, 1.0, 1.0), 64, 32);
        assert!(right.y[8 * 64 + 4..8 * 64 + 60].iter().all(|&v| v == 16));
        let left = f.scaled((0.0, 0.0, 0.5, 1.0), 16, 8);
        assert!(left.y.iter().all(|&v| v == 235));
    }

    /// A 6 × 5 picture whose chroma rows differ: row r holds 10 r + x (Cb), 200 − r (Cr).
    fn rows_420_test(w: usize, h: usize) -> Frame {
        let mut f = Frame::black(w, h);
        let cw = Frame::chroma_width(w);
        for r in 0..h {
            for x in 0..cw {
                f.cb[r * cw + x] = (10 * r + x) as u8;
                f.cr[r * cw + x] = (200 - r) as u8;
            }
        }
        f
    }

    /// Down to 4:2:0 (§S.2a): each pair of chroma rows averaged, rounded up as the
    /// encoders' down step does; an odd height's last row alone; the luma kept.
    #[test]
    fn into_420_averages_row_pairs() {
        let (w, h) = (6, 5);
        let f = rows_420_test(w, h);
        let y = f.y.clone();
        let g = f.into_420();
        assert_eq!(g.sampling, Sampling::S420);
        assert_eq!(g.chroma_height(), 3);
        assert_eq!((g.cb.len(), g.cr.len()), (3 * 3, 3 * 3));
        assert_eq!(g.y, y);
        // Rows 0 and 1: (x + 10 + x) / 2 rounded up = x + 5; rows 2 and 3: x + 25.
        assert_eq!(&g.cb[..3], &[5, 6, 7]);
        assert_eq!(&g.cb[3..6], &[25, 26, 27]);
        // Row 4 alone.
        assert_eq!(&g.cb[6..], &[40, 41, 42]);
        // 200 and 199: 199.5 up to 200.
        assert_eq!(g.cr[0], 200);
        // Already 4:2:0: as it is.
        assert_eq!(g.clone().into_420(), g);
    }

    /// Up to 4:2:2: each 4:2:0 chroma row written twice; down again it is the same
    /// picture (a 4:2:0 picture loses nothing through the round trip).
    #[test]
    fn into_422_doubles_rows_and_round_trips() {
        let (w, h) = (6, 5);
        let small = rows_420_test(w, h).into_420();
        let big = small.clone().into_422();
        assert_eq!(big.sampling, Sampling::S422);
        assert_eq!(big.chroma_height(), h);
        let cw = 3;
        for r in 0..h {
            assert_eq!(
                &big.cb[r * cw..][..cw],
                &small.cb[(r / 2) * cw..][..cw],
                "row {r}"
            );
        }
        assert_eq!(big.clone().into_420(), small);
        // Already 4:2:2: as it is.
        assert_eq!(big.clone().into_422(), big);
        // The planes as sent: half the chroma rows.
        let planes = small.into_planes();
        assert_eq!((planes[1].width, planes[1].height), (cw, 3));
        assert_eq!(planes[2].data.len(), cw * 3);
    }

    /// A 4:2:0 picture fitted or scaled (the multiview's program tile) comes out 4:2:2: at
    /// its own size exactly its 4:2:2 version; scaled, the luma the same and the chroma
    /// (interpolated from its own rows) within a row pair's step of it.
    #[test]
    fn a_420_picture_fits_and_scales_as_422() {
        let (w, h) = (64, 36);
        let mut f = Frame::black(w, h);
        let cw = Frame::chroma_width(w);
        // A smooth slope, the same in each pair of rows (a 4:2:0 picture's 4:2:2 form).
        for r in 0..h {
            for x in 0..cw {
                f.cb[r * cw + x] = (16 + x * 3 + (r / 2) * 5) as u8;
            }
        }
        let small = f.clone().into_420();
        let same = small.fitted(w, h);
        assert_eq!(same.sampling, Sampling::S422);
        assert_eq!(same, f);
        let near = |a: &Frame, b: &Frame| {
            assert_eq!(a.sampling, Sampling::S422);
            assert_eq!(
                (a.width, a.height, a.cb.len()),
                (b.width, b.height, b.cb.len())
            );
            assert_eq!(a.y, b.y);
            let d = a.cb.iter().zip(&b.cb).map(|(p, q)| p.abs_diff(*q)).max();
            assert!(d.unwrap_or(0) <= 5, "chroma off by {d:?}");
        };
        near(&small.fitted(32, 18), &f.fitted(32, 18));
        near(
            &small.scaled((0.25, 0.25, 0.75, 0.75), 32, 18),
            &f.scaled((0.25, 0.25, 0.75, 0.75), 32, 18),
        );
    }

    /// §S.2a: pasted into a 4:2:0 picture (at an odd row too, and clipped), the same as the
    /// 4:2:2 paste averaged down; a 4:2:0 picture pasted into a 4:2:2 one, as its 4:2:2
    /// form is; into a 4:2:0 one at an even row, its own rows copied.
    #[test]
    fn a_paste_in_420_is_the_422_one_averaged_down() {
        let (w, h) = (64, 35);
        let dst = varied(w, h, 1, false);
        let mut src = varied(30, 15, 2, false);
        // Rows that differ in a pair (a 4:2:2 picture of its own).
        let scw = Frame::chroma_width(30);
        for r in (1..15).step_by(2) {
            src.cb[r * scw..(r + 1) * scw]
                .iter_mut()
                .for_each(|v| *v = v.wrapping_add(9));
        }
        for (x, y) in [(0, 0), (10, 7), (40, 30), (2, 1)] {
            let mut want = dst.clone();
            want.paste(&src, x, y);
            let mut got = dst.clone().into_420();
            got.paste(&src, x, y);
            assert_eq!(got, want.into_420(), "at ({x}, {y})");
        }
        let small = varied(30, 15, 3, false).into_420();
        for (x, y) in [(4, 6), (10, 7)] {
            let mut want = dst.clone();
            want.paste(&small.clone().into_422(), x, y);
            let mut got = dst.clone();
            got.paste(&small, x, y);
            assert_eq!(got, want, "4:2:0 into 4:2:2 at ({x}, {y})");
            let mut got = dst.clone().into_420();
            got.paste(&small, x, y);
            assert_eq!(got, want.into_420(), "4:2:0 into 4:2:0 at ({x}, {y})");
        }
    }

    /// Fitted in 4:2:0 (§S.2a): at its own size, a picture converted; scaled, fitted at
    /// 4:2:2 and averaged down (as the GPU makes a scaled layer).
    #[test]
    fn fitted_as_420() {
        let f = varied(64, 36, 4, false);
        let g = f.fitted_as(64, 36, Sampling::S420);
        assert_eq!(g, f.clone().into_420());
        assert_eq!(g.fitted_as(64, 36, Sampling::S420), g);
        assert_eq!(
            f.fitted_as(40, 30, Sampling::S420),
            f.fitted(40, 30).into_420()
        );
        assert_eq!(
            Frame::solid_as(8, 5, Ycc::BLACK, Sampling::S420),
            Frame::black(8, 5).into_420()
        );
    }
}
