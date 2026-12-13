//! Pictures as the compositor works on them: 8-bit Y'CbCr 4:2:2 planes, limited range
//! (Y 16–235, Cb/Cr 16–240), with an optional alpha plane (0–255), at the program size
//! (spec/extensions/idn-switcher.md §S.2). A picture in 4:2:0 (§S.2a) is a [`Frame`] whose
//! [`sampling`](Frame::sampling) says so: its chroma planes have half the rows. A program
//! composed in 4:2:0 is one; so are inputs' pictures and scenes drawn on the CPU while
//! pictures are kept 4:2:0 ([`Frame::from_owned_as`] with `keep_420`).

#[cfg(feature = "gpu")]
use idn_common::sync::LockOk as _;
use idn_open_protocol::shq::{CoefPicture, Fourcc, Picture, Plane};
use std::sync::Arc;

/// An HDR source's picture at full precision (R.24 stage 2, idn-switcher.md §S.34): its
/// 16-bit Y, Cb, Cr (4:2:2, P216's scale), in its transfer, beside the 8-bit [`Frame`] the
/// rest of the switcher uses. An HDR program's compositor takes these instead of lifting
/// the 8-bit picture, so the source keeps its highlights. Empty planes: none at 16 bits,
/// but the 8-bit samples are already in that transfer (copied up, not lifted).
#[derive(Debug, PartialEq)]
pub struct Hdr16 {
    pub transfer: idn_open_protocol::color::Transfer,
    pub y: Vec<u16>,
    pub cb: Vec<u16>,
    pub cr: Vec<u16>,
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

/// A picture: Y ([`y`](Frame::y)) `width` × `height`; Cb and Cr ([`cb`](Frame::cb),
/// [`cr`](Frame::cr)) `(width + 1) / 2` samples wide, full height (4:2:2), or half the rows
/// when [`sampling`](Frame::sampling) is 4:2:0.
///
/// Its Y, Cb and Cr are one shared set in the library's own shape (`PlanarFrame::planes`),
/// so a picture passed through unchanged (an input's newest straight to the program, a mix
/// or the preview) is sent with no copy ([`planes_shared`](Frame::planes_shared); code review
/// 2026-12: each such picture was copied whole for each output). A copy
/// ([`Clone`]) shares them; they are copied, once, when a picture whose set is shared is
/// written to ([`y_mut`](Frame::y_mut), [`planes_mut`](Frame::planes_mut), ...), so a copy
/// costs what it did only when it is changed. The alpha is the frame's own.
#[derive(Debug)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    /// Y, Cb, Cr (always three), each with its size as sent (kept so by every writer here;
    /// checked where they are sent).
    planes: Arc<Vec<Plane>>,
    /// Its chroma's rows (§S.2a): 4:2:2, or 4:2:0 for a program composed so and, while
    /// pictures are kept 4:2:0, for inputs' pictures that came so and scenes drawn on the
    /// CPU. Code that needs one layout asks for it ([`Frame::pixels_as`], [`Frame::into_422`]).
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
    /// An HDR source's picture at full precision, or the mark that its 8-bit samples are
    /// already in the HDR program's transfer ([`Hdr16`]), for an HDR program's compositor.
    /// Only the picture as it came has it: a copy ([`Clone`]) or a picture made from it,
    /// scaled or filtered, has none and is lifted. (It was kept in a process-wide table
    /// beside the picture, searched under one lock for every picture.)
    pub hdr16: Option<Arc<Hdr16>>,
}

/// A picture on the compositor's GPU: its planes (4:2:0 or 4:2:2) in a buffer there.
pub struct OnGpu {
    #[cfg(feature = "gpu")]
    pub picture: idn_open_protocol::gpu::GpuPicture,
    #[cfg(feature = "gpu")]
    pub hand: idn_open_protocol::gpu::GpuHandIn,
}

impl OnGpu {
    /// Its buffer's size on the GPU, bytes.
    fn bytes(&self) -> usize {
        #[cfg(feature = "gpu")]
        {
            self.picture.buffer.size() as usize
        }
        #[cfg(not(feature = "gpu"))]
        {
            0
        }
    }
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

/// `v` copied into memory dropped frames handed back (else each compose step starts from
/// fresh pages, a 2160p frame's 16 MB faulted in each time); empty stays empty.
fn pooled(v: &[u8]) -> Vec<u8> {
    if v.is_empty() {
        return Vec::new();
    }
    let mut d = Plane::buffer(v.len());
    d.copy_from_slice(v);
    d
}

/// A plane's memory handed back to the decoder for its next picture (none: nothing).
fn recycle(data: Vec<u8>) {
    if data.capacity() > 0 {
        Plane {
            width: 0,
            height: 0,
            data,
        }
        .recycle();
    }
}

/// Y, Cb, Cr as one set, each plane with its size for a `width` × `height` picture with
/// chroma `s`.
fn trio(width: usize, height: usize, s: Sampling, [y, cb, cr]: [Vec<u8>; 3]) -> Arc<Vec<Plane>> {
    let (cw, ch) = (Frame::chroma_width(width), s.chroma_height(height));
    Arc::new(vec![
        Plane {
            width,
            height,
            data: y,
        },
        Plane {
            width: cw,
            height: ch,
            data: cb,
        },
        Plane {
            width: cw,
            height: ch,
            data: cr,
        },
    ])
}

/// The set's planes to write to: its own already, or copied now (in pooled memory) when it
/// is shared (with a copy of the picture, or with an output that was sent it).
fn own(planes: &mut Arc<Vec<Plane>>) -> &mut Vec<Plane> {
    if Arc::get_mut(planes).is_none() {
        let copy: Vec<Plane> = planes
            .iter()
            .map(|p| Plane {
                width: p.width,
                height: p.height,
                data: pooled(&p.data),
            })
            .collect();
        *planes = Arc::new(copy);
    }
    Arc::get_mut(planes).expect("a set made just now is this frame's alone")
}

/// The three planes' samples of a set, to write to.
fn three(planes: &mut [Plane]) -> [&mut [u8]; 3] {
    match planes {
        [y, cb, cr, ..] => [&mut y.data[..], &mut cb.data[..], &mut cr.data[..]],
        _ => unreachable!("a frame's set always has three planes"),
    }
}

impl Clone for Frame {
    /// A copy sharing this picture's Y, Cb and Cr (copied only when one of the two is
    /// written to), its alpha copied (in pooled memory). Without the picture's
    /// [`hdr16`](Frame::hdr16): a copy is mostly made to be changed.
    fn clone(&self) -> Frame {
        Frame {
            width: self.width,
            height: self.height,
            planes: self.planes.clone(),
            a: self.a.as_deref().map(pooled),
            sampling: self.sampling,
            coefs: self.coefs.clone(),
            gpu: self.gpu.clone(),
            hdr16: None,
        }
    }
}

impl PartialEq for Frame {
    /// The same picture: sizes, samples (not where they are kept), layout, alpha, and the
    /// same coefficients, GPU picture and HDR picture.
    fn eq(&self, o: &Frame) -> bool {
        (self.width, self.height, self.sampling) == (o.width, o.height, o.sampling)
            && self.y() == o.y()
            && self.cb() == o.cb()
            && self.cr() == o.cr()
            && self.a == o.a
            && self.coefs == o.coefs
            && self.gpu == o.gpu
            && self.hdr16 == o.hdr16
    }
}

impl Drop for Frame {
    /// Its planes go back to the decoder for its next picture (an input's planes are the
    /// decoder's, [`Frame::from_owned`]) when nothing else holds them (a copy, an output
    /// sending them: the last to let go frees them); elsewhere they are simply freed.
    fn drop(&mut self) {
        if let Some(planes) = Arc::get_mut(&mut self.planes) {
            for p in planes.iter_mut() {
                recycle(std::mem::take(&mut p.data));
            }
        }
        if let Some(a) = self.a.take() {
            recycle(a);
        }
    }
}

impl Frame {
    /// A picture of these planes (Y, Cb, Cr laid out as `s`), opaque, its samples here.
    pub fn from_planes(
        width: usize,
        height: usize,
        s: Sampling,
        y: Vec<u8>,
        cb: Vec<u8>,
        cr: Vec<u8>,
    ) -> Frame {
        Frame {
            width,
            height,
            planes: trio(width, height, s, [y, cb, cr]),
            sampling: s,
            a: None,
            coefs: None,
            gpu: None,
            hdr16: None,
        }
    }

    /// A frame of no size and no planes, to be filled ([`planes_sized`](Self::planes_sized),
    /// [`set_planes`](Self::set_planes)).
    pub fn empty() -> Frame {
        Frame::from_planes(0, 0, Sampling::S422, Vec::new(), Vec::new(), Vec::new())
    }

    /// Its luma's samples (empty: none here).
    pub fn y(&self) -> &[u8] {
        &self.planes[0].data
    }

    /// Its Cb samples.
    pub fn cb(&self) -> &[u8] {
        &self.planes[1].data
    }

    /// Its Cr samples.
    pub fn cr(&self) -> &[u8] {
        &self.planes[2].data
    }

    /// Its luma to write to (copied first if the planes are shared: take it once, not per
    /// sample).
    pub fn y_mut(&mut self) -> &mut [u8] {
        &mut own(&mut self.planes)[0].data
    }

    /// Its Cb to write to (as [`y_mut`](Self::y_mut)).
    pub fn cb_mut(&mut self) -> &mut [u8] {
        &mut own(&mut self.planes)[1].data
    }

    /// Its Cr to write to (as [`y_mut`](Self::y_mut)).
    pub fn cr_mut(&mut self) -> &mut [u8] {
        &mut own(&mut self.planes)[2].data
    }

    /// Y, Cb and Cr to write to at once (as [`y_mut`](Self::y_mut)).
    pub fn planes_mut(&mut self) -> [&mut [u8]; 3] {
        three(own(&mut self.planes))
    }

    /// Y, Cb and Cr to write to, and the alpha (`None`: opaque).
    pub fn planes_alpha_mut(&mut self) -> ([&mut [u8]; 3], Option<&mut [u8]>) {
        let a = self.a.as_deref_mut();
        (three(own(&mut self.planes)), a)
    }

    /// Its planes replaced by these (laid out as its [`sampling`](Self::sampling) at its
    /// size); the old ones go back to the decoder when they were this frame's alone.
    pub fn set_planes(&mut self, y: Vec<u8>, cb: Vec<u8>, cr: Vec<u8>) {
        let new = trio(self.width, self.height, self.sampling, [y, cb, cr]);
        let old = std::mem::replace(&mut self.planes, new);
        if let Ok(old) = Arc::try_unwrap(old) {
            old.into_iter().for_each(|p| recycle(p.data));
        }
    }

    /// Made `width` × `height` with chroma `s` and planes of that size, to be written whole
    /// by the caller: its own planes' memory resized (not cleared: at the same size nothing
    /// is written before the caller's copy), or, when they are shared (an output still
    /// sending them), memory dropped frames handed back, not a copy of what is there.
    pub fn planes_sized(&mut self, width: usize, height: usize, s: Sampling) -> [&mut [u8]; 3] {
        (self.width, self.height, self.sampling) = (width, height, s);
        let (cw, ch) = (Frame::chroma_width(width), s.chroma_height(height));
        let sizes = [(width, height), (cw, ch), (cw, ch)];
        if Arc::get_mut(&mut self.planes).is_none() {
            let fresh = sizes.map(|(pw, ph)| Plane::buffer(pw * ph));
            self.planes = trio(width, height, s, fresh);
        }
        let planes = own(&mut self.planes);
        for (p, (pw, ph)) in planes.iter_mut().zip(sizes) {
            (p.width, p.height) = (pw, ph);
            p.data.resize(pw * ph, 0);
        }
        three(planes)
    }

    /// Made `width` × `height` with chroma `s` and its planes' sizes only, no samples (a
    /// picture left on the GPU, or read later); its own planes' memory kept for later.
    pub fn clear_planes(&mut self, width: usize, height: usize, s: Sampling) {
        (self.width, self.height, self.sampling) = (width, height, s);
        if Arc::get_mut(&mut self.planes).is_none() {
            self.planes = trio(width, height, s, Default::default());
            return;
        }
        let (cw, ch) = (Frame::chroma_width(width), s.chroma_height(height));
        let sizes = [(width, height), (cw, ch), (cw, ch)];
        for (p, (pw, ph)) in own(&mut self.planes).iter_mut().zip(sizes) {
            (p.width, p.height) = (pw, ph);
            p.data.clear();
        }
    }

    /// The memory it takes, bytes: its samples here, its buffer on the GPU, its
    /// coefficients, its full-precision planes, each as allocated (its room, not only what
    /// is used of it). (Only the samples here were counted: an input's held pictures on
    /// the GPU showed as 0 MB while they took gigabytes there. Then only what was used: a
    /// plane in memory a bigger picture handed back, a 1080p chroma plane in a 2160p
    /// plane's, took several times what was counted; a lab check.)
    pub(crate) fn bytes(&self) -> usize {
        self.planes.iter().map(|p| p.data.capacity()).sum::<usize>()
            + self.a.as_ref().map_or(0, Vec::capacity)
            + self.gpu.as_ref().map_or(0, |g| g.bytes())
            + self.coefs.as_ref().map_or(0, |c| {
                c.planes
                    .iter()
                    .map(|p| p.blocks.capacity() * 4 + p.values.capacity() * 2)
                    .sum()
            })
            + self.hdr16.as_ref().map_or(0, |h| {
                (h.y.capacity() + h.cb.capacity() + h.cr.capacity()) * 2
            })
    }

    /// Its memory made what it uses where it has much more room than that (a quarter or
    /// more): for a picture kept a while (an input's pictures held back for its delay).
    /// Planes come from memory other pictures handed back, the smallest that is big
    /// enough, so a small picture's plane can sit in a large one's (a 1080p chroma plane's
    /// 1 MB in a 2160p luma plane's 8 MB, while a 1080p and a 2160p input share that
    /// memory): harmless for a picture shown and let go within a frame, but held for 2 s,
    /// 120 such pictures took several times what was counted (a lab check). Shrunk, the
    /// rest goes back (glibc and Windows' heap shrink in place: no copy). Only what is its
    /// own alone is touched; shared planes are left as they are.
    pub(crate) fn fit_memory(&mut self) {
        fn fit<T>(v: &mut Vec<T>) {
            if v.capacity() - v.len() > v.len() / 4 {
                v.shrink_to_fit();
            }
        }
        if let Some(planes) = Arc::get_mut(&mut self.planes) {
            for p in planes.iter_mut() {
                fit(&mut p.data);
            }
        }
        if let Some(a) = self.a.as_mut() {
            fit(a);
        }
        if let Some(c) = self.coefs.as_mut().and_then(Arc::get_mut) {
            for p in c.planes.iter_mut() {
                fit(&mut p.blocks);
                fit(&mut p.values);
            }
        }
        if let Some(h) = self.hdr16.as_mut().and_then(Arc::get_mut) {
            for v in [&mut h.y, &mut h.cb, &mut h.cr] {
                fit(v);
            }
        }
    }

    /// Each plane's size as an output sends it: Y, then Cb and Cr.
    fn sizes(&self) -> [(usize, usize); 3] {
        let (cw, ch) = (Frame::chroma_width(self.width), self.chroma_height());
        [(self.width, self.height), (cw, ch), (cw, ch)]
    }

    /// Its planes as an output sends them (Y, Cb, Cr in its own chroma; the alpha is
    /// dropped: the program is opaque), shared with this picture: no copy. `None`
    /// when they aren't laid out as `want` (`None`: as they are), when its samples aren't
    /// here (coefficients, a picture kept on the GPU, sizes only), or when a plane isn't
    /// exactly its size: the caller makes those as before
    /// ([`planes_copied`](Self::planes_copied), [`into_planes`](Self::into_planes)), which
    /// give these same planes when they fit.
    pub fn planes_shared(&self, want: Option<Sampling>) -> Option<Arc<Vec<Plane>>> {
        if want.is_some_and(|s| s != self.sampling)
            || self.deferred()
            || self.width == 0
            || self.height == 0
            || self.planes.len() != 3
        {
            return None;
        }
        let fits = self
            .planes
            .iter()
            .zip(self.sizes())
            .all(|(p, (pw, ph))| (p.width, p.height) == (pw, ph) && p.data.len() == pw * ph);
        fits.then(|| self.planes.clone())
    }

    /// The planes as an output sends them, as one set ([`into_planes`](Self::into_planes)):
    /// this frame's own set handed over as it is (shared, when something else holds it
    /// too), each plane with its size as sent.
    pub fn into_shared_planes(mut self) -> Arc<Vec<Plane>> {
        if self.deferred() {
            return self.pixels().into_shared_planes();
        }
        let sizes = self.sizes();
        let sized = self.planes.len() == 3
            && self
                .planes
                .iter()
                .zip(sizes)
                .all(|(p, s)| (p.width, p.height) == s);
        if !sized {
            if Arc::get_mut(&mut self.planes).is_none() {
                // (Shared and not sized as sent: never so here; a copy, as a frame that
                // owned its planes had.)
                let copy = [self.y(), self.cb(), self.cr()].map(pooled);
                return trio(self.width, self.height, self.sampling, copy);
            }
            for (p, (pw, ph)) in own(&mut self.planes).iter_mut().zip(sizes) {
                (p.width, p.height) = (pw, ph);
            }
        }
        std::mem::replace(&mut self.planes, Arc::new(Vec::new()))
    }

    /// The chroma planes replaced by `cb` and `cr` for chroma `s` (Y kept: moved when the
    /// planes are this frame's alone, copied once when shared).
    fn set_chroma(&mut self, s: Sampling, cb: Vec<u8>, cr: Vec<u8>) {
        self.sampling = s;
        let y = if Arc::get_mut(&mut self.planes).is_none() {
            pooled(self.y())
        } else {
            std::mem::take(&mut own(&mut self.planes)[0].data)
        };
        self.set_planes(y, cb, cr);
    }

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
                y: self.y(),
                cb: self.cb(),
                cr: self.cr(),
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
        let mut f = self;
        if cw == 0 || h == 0 || f.cb().len() < cw * h || f.cr().len() < cw * h {
            // (Nothing to halve: sizes only, or no picture.)
            f.sampling = Sampling::S420;
            return f;
        }
        let (cb, cr) = (halve_rows(f.cb(), cw, h), halve_rows(f.cr(), cw, h));
        f.set_chroma(Sampling::S420, cb, cr);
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
        if cw == 0 || h == 0 || f.cb().len() < cw * ch || f.cr().len() < cw * ch {
            f.sampling = Sampling::S422;
            return f;
        }
        let (cb, cr) = (double_rows(f.cb(), cw, h), double_rows(f.cr(), cw, h));
        f.set_chroma(Sampling::S422, cb, cr);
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
        !self.deferred() && self.width > 0 && self.y().len() == self.width * self.height
    }

    /// A picture of one colour, opaque.
    pub fn solid(width: usize, height: usize, c: Ycc) -> Frame {
        Frame::solid_as(width, height, c, Sampling::S422)
    }

    /// A picture of one colour, opaque, its chroma laid out as `s`.
    pub fn solid_as(width: usize, height: usize, c: Ycc, s: Sampling) -> Frame {
        let (cw, ch) = (Frame::chroma_width(width), s.chroma_height(height));
        Frame::from_planes(
            width,
            height,
            s,
            vec![c.0; width * height],
            vec![c.1; cw * ch],
            vec![c.2; cw * ch],
        )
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
                // (The picture's own set: each plane exactly its size, checked above.)
                return Frame {
                    width: w,
                    height: h,
                    planes: Arc::new(p.planes),
                    a: None,
                    sampling: Sampling::S420,
                    coefs: None,
                    gpu: None,
                    hdr16: None,
                };
            }
        }
        if let Some(c) = p.coefficients {
            let mut f =
                Frame::from_planes(w, h, Sampling::S422, Vec::new(), Vec::new(), Vec::new());
            f.a = c.fourcc.has_alpha().then(Vec::new);
            f.coefs = Some(c);
            return f;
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
        // The picture's own set (each plane exactly its size, checked above), its alpha
        // (a fourth plane) apart.
        let mut planes = p.planes;
        let a = (planes.len() > 3).then(|| planes.remove(3).data);
        planes.truncate(3);
        Frame {
            width: w,
            height: h,
            planes: Arc::new(planes),
            a,
            sampling: Sampling::S422,
            coefs: None,
            gpu: None,
            hdr16: None,
        }
    }

    /// A decoded picture in any layout, copied, as 4:2:2 (with its alpha when it has one).
    /// One with no samples (planes with their sizes only: a picture kept on a GPU) comes
    /// out black, not as a frame of that size with empty planes.
    pub fn from_picture(p: &Picture) -> Frame {
        let (w, h) = (p.width, p.height);
        if p.planes.len() < 3 || p.planes.iter().take(3).any(|pl| pl.data.is_empty()) {
            return Frame::black(w, h);
        }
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
        let (cb, cr) = (chroma(&p.planes[1]), chroma(&p.planes[2]));
        let mut f = Frame::from_planes(w, h, Sampling::S422, y, cb, cr);
        f.a = p.fourcc.has_alpha().then(|| crop(&p.planes[3], w, h));
        f
    }

    /// The picture with its samples: itself, or reconstructed on the CPU from its
    /// coefficients (4:2:2).
    pub fn pixels(&self) -> Frame {
        self.pixels_as(Sampling::S422)
    }

    /// As [`pixels`](Self::pixels); for `s` 4:2:0 (§S.2a), a picture that is 4:2:0 at its
    /// source (SpeedHQ 4:2:0 coefficients, a decoder's 4:2:0 picture kept on the GPU) comes
    /// out 4:2:0 with its own chroma rows, not written up to 4:2:2 to be averaged down
    /// again. Others come out as [`pixels`](Self::pixels) gives them (the caller converts).
    pub fn pixels_as(&self, s: Sampling) -> Frame {
        let keep_420 = s == Sampling::S420;
        #[cfg(feature = "gpu")]
        if let Some(g) = &self.gpu {
            return match g.read() {
                Ok(p) => Frame::from_owned_as(p, keep_420),
                Err(_) => Frame::black(self.width, self.height),
            };
        }
        match &self.coefs {
            Some(c) => Frame::from_owned_as(idn_open_protocol::shq::reconstruct(c), keep_420),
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
        let mut f = Frame::from_planes(w, h, Sampling::S422, Vec::new(), Vec::new(), Vec::new());
        f.gpu = Some(Arc::new(OnGpu { picture, hand }));
        f
    }

    /// The planes as an output sends them (Y, Cb, Cr as its [`sampling`](Self::sampling)
    /// lays them out; the alpha is dropped: the program is opaque): this frame's own,
    /// moved; copied when something else shares them (to send, take
    /// [`into_shared_planes`](Self::into_shared_planes), which never copies them).
    pub fn into_planes(self) -> Vec<Plane> {
        Arc::try_unwrap(self.into_shared_planes()).unwrap_or_else(|p| {
            p.iter()
                .map(|p| Plane {
                    width: p.width,
                    height: p.height,
                    data: pooled(&p.data),
                })
                .collect()
        })
    }

    /// The planes an output sends of a picture that stays shared (an input's newest), in
    /// chroma `want` (`None`: its own), where they can't be shared as they are
    /// ([`planes_shared`](Self::planes_shared) first): the same planes as `self.clone()`
    /// taken to `want` ([`into_sampling`](Self::into_sampling)) then
    /// [`into_planes`](Self::into_planes), made with one copy: the luma copied once, the
    /// chroma copied or converted straight into its plane, the alpha (dropped) not copied
    /// at all (code review).
    ///
    /// `None` when there is nothing here to copy that way (coefficients, a picture kept on
    /// the GPU, sizes only, too few chroma samples): the caller makes those as before.
    pub fn planes_copied(&self, want: Option<Sampling>) -> Option<Vec<Plane>> {
        let (w, h) = (self.width, self.height);
        let cw = Frame::chroma_width(w);
        let have = self.chroma_height();
        if !self.has_samples()
            || cw == 0
            || h == 0
            || self.cb().len() < cw * have
            || self.cr().len() < cw * have
        {
            return None;
        }
        let want = want.unwrap_or(self.sampling);
        let copy = |v: &[u8]| {
            let mut d = Plane::buffer(v.len());
            d.copy_from_slice(v);
            d
        };
        let chroma = |c: &[u8]| match (self.sampling, want) {
            (Sampling::S422, Sampling::S422) | (Sampling::S420, Sampling::S420) => copy(c),
            (Sampling::S422, Sampling::S420) => halve_rows(c, cw, h),
            (Sampling::S420, Sampling::S422) => double_rows(c, cw, h),
        };
        let ch = want.chroma_height(h);
        Some(vec![
            Plane {
                width: w,
                height: h,
                data: copy(self.y()),
            },
            Plane {
                width: cw,
                height: ch,
                data: chroma(self.cb()),
            },
            Plane {
                width: cw,
                height: ch,
                data: chroma(self.cr()),
            },
        ])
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
        let (ox, oy, sw, sh) = fit_rect(self.width, self.height, width, height);
        let scaled = self.scaled((0.0, 0.0, 1.0, 1.0), sw, sh);
        let mut out = Frame::black(width, height);
        if self.a.is_some() {
            out.a = Some(vec![0; width * height]);
        }
        out.paste(&scaled, ox, oy);
        out
    }

    /// As [`fitted`](Self::fitted), its chroma laid out as `s` (§S.2a). Scaled, the
    /// picture is fitted at 4:2:2 and each pair of chroma rows averaged, as the GPU's
    /// 4:2:0 compositor makes a scaled layer; at its own size it is only converted (a
    /// 4:2:0 picture for a 4:2:0 compositor: copied as it is).
    pub fn fitted_as(&self, width: usize, height: usize, s: Sampling) -> Frame {
        if (self.width, self.height) == (width, height) {
            // (A 4:2:0 picture as coefficients or on the GPU: its own rows, §S.2a.)
            return self.pixels_as(s).into_sampling(s);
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
            (self.y(), w, h, width, height),
            (self.cb(), scw, ch, cw, height),
            (self.cr(), scw, ch, cw, height),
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
        let mut f = Frame::from_planes(width, height, Sampling::S422, y, cb, cr);
        f.a = out.next();
        f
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
        let (cw, scw) = (
            Frame::chroma_width(self.width),
            Frame::chroma_width(src.width),
        );
        let (w, h, mine, theirs) = (self.width, self.height, self.sampling, src.sampling);
        let ([dy, dcb, dcr], mut da) = self.planes_alpha_mut();
        for row in 0..rows {
            let (d, s) = ((y + row) * w + x, row * src.width);
            dy[d..d + n].copy_from_slice(&src.y()[s..s + n]);
            if let (Some(da), Some(sa)) = (da.as_deref_mut(), src.a.as_ref()) {
                da[d..d + n].copy_from_slice(&sa[s..s + n]);
            }
        }
        let cn = scw.min(cw.saturating_sub(x / 2));
        // `src`'s chroma row (its start) for picture row `k` of this one, where it covers it.
        let from = |k: usize| (k >= y && k < y + rows).then(|| theirs.chroma_row(k - y) * scw);
        for j in mine.chroma_row(y)..=mine.chroma_row(y + rows - 1) {
            let (k0, k1) = mine.rows_of(j, h);
            let d = j * cw + x / 2;
            for (dst, s) in [(&mut *dcb, src.cb()), (&mut *dcr, src.cr())] {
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

/// A 4:2:2 chroma plane `cw` wide and `h` rows high (`h` > 0) as 4:2:0: each pair of rows
/// averaged into one, rounded up ([`mean_up`]); the last row of an odd height alone.
fn halve_rows(c: &[u8], cw: usize, h: usize) -> Vec<u8> {
    let ch = Sampling::S420.chroma_height(h);
    let mut out = Plane::buffer(cw * ch);
    for (j, row) in out.chunks_exact_mut(cw.max(1)).enumerate().take(ch) {
        let (r0, r1) = (2 * j, (2 * j + 1).min(h - 1));
        let (a, b) = (&c[r0 * cw..][..cw], &c[r1 * cw..][..cw]);
        for ((o, &p), &q) in row.iter_mut().zip(a).zip(b) {
            *o = mean_up(p, q);
        }
    }
    out
}

/// A 4:2:0 chroma plane `cw` wide as 4:2:2 for a picture `h` rows high: each row written
/// twice.
fn double_rows(c: &[u8], cw: usize, h: usize) -> Vec<u8> {
    let mut out = Plane::buffer(cw * h);
    rows_twice(c, cw, &mut out);
    out
}

/// `out` filled row by row (`width` samples a row) with `src`'s rows each written twice:
/// 4:2:0 chroma rows as 4:2:2's (8-bit planes, 16-bit ones, P016's interleaved rows).
/// The one copy of that rule.
pub(crate) fn rows_twice<T: Copy>(src: &[T], width: usize, out: &mut [T]) {
    if width == 0 {
        return;
    }
    for (r, row) in out.chunks_exact_mut(width).enumerate() {
        row.copy_from_slice(&src[(r / 2) * width..][..width]);
    }
}

/// Where a `pw` × `ph` picture goes fitted into `w` × `h` (its shape kept, centred): x
/// (even, so chroma columns line up), y, width, height, each side at least 1. The one
/// rule both compositors and the mixes fit by (written four times, they could drift a
/// pixel apart).
pub fn fit_rect(pw: usize, ph: usize, w: usize, h: usize) -> (usize, usize, usize, usize) {
    let s = (w as f64 / pw.max(1) as f64).min(h as f64 / ph.max(1) as f64);
    let (sw, sh) = (
        ((pw as f64 * s).round() as usize).clamp(1, w),
        ((ph as f64 * s).round() as usize).clamp(1, h),
    );
    (((w - sw) / 2) & !1, (h - sh) / 2, sw, sh)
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
    let [y, cb, cr] = f.planes_mut();
    for r in 0..h {
        for x in 0..w {
            y[r * w + x] = (16 + (x * 7 + r * 13 + seed * 31) % 220) as u8;
        }
        let rr = if flat { 0 } else { r / 2 };
        for c in 0..cw {
            cb[r * cw + c] = (16 + (c * 11 + rr * 5 + seed * 17) % 225) as u8;
            cr[r * cw + c] = (16 + (c * 3 + rr * 19 + seed * 7) % 225) as u8;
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
        assert_eq!(f.cb().len(), cw * h);
        assert_eq!(&f.cb()[..cw], &f.cb()[cw..2 * cw]);
        assert_eq!(&f.cb()[..cw], &p.planes[1].data[..cw]);
    }

    /// A picture whose planes have their sizes and no samples (one kept on a GPU that is
    /// gone, taken as a memory picture) comes out black with every sample, not as a frame
    /// with empty planes that the CPU compositor would slice (code review 2026-12).
    #[test]
    fn a_picture_without_samples_comes_out_black() {
        let (w, h) = (64usize, 36usize);
        for (fourcc, ch) in [(Fourcc::Shq2, h), (Fourcc::Shq0, h / 2)] {
            let sized = |pw: usize, ph: usize| Plane {
                width: pw,
                height: ph,
                data: Vec::new(),
            };
            let p = Picture {
                fourcc,
                width: w,
                height: h,
                format: idn_open_protocol::shq::Format::New,
                quality: 100,
                short_dc: false,
                high_precision: false,
                planes: vec![sized(w, h), sized(w / 2, ch), sized(w / 2, ch)],
                precise: None,
                coefficients: None,
            };
            for keep_420 in [false, true] {
                let f = Frame::from_owned_as(p.clone(), keep_420);
                assert!(f.has_samples(), "{fourcc:?} {keep_420}");
                assert_eq!(f, Frame::black(w, h), "{fourcc:?} {keep_420}");
            }
        }
    }

    /// A picture as a JPEG: well formed, smaller than its samples; odd sizes too.
    #[test]
    fn a_frame_makes_a_jpeg() {
        for (w, h) in [(320, 180), (321, 181)] {
            let mut f = Frame::solid(w, h, Ycc::from_rgb(200, 30, 30));
            let y = f.y_mut();
            for i in 0..y.len() / 2 {
                y[i] = 16 + (i % 200) as u8;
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
        assert_eq!(f.y()[540 * 1920 + 960], red.0);
        assert_eq!(f.y()[540 * 1920 + 100], 16);
        assert_eq!(f.cr()[540 * 960 + 480], red.2);
        assert_eq!(f.cr()[540 * 960 + 50], 128);
    }

    #[test]
    fn a_crop_scales_the_part() {
        // Left half white, right half black; the right half scaled up is all black.
        let mut f = Frame::black(64, 32);
        let y = f.y_mut();
        for row in 0..32 {
            for x in 0..32 {
                y[row * 64 + x] = 235;
            }
        }
        let right = f.scaled((0.5, 0.0, 1.0, 1.0), 64, 32);
        assert!(right.y()[8 * 64 + 4..8 * 64 + 60].iter().all(|&v| v == 16));
        let left = f.scaled((0.0, 0.0, 0.5, 1.0), 16, 8);
        assert!(left.y().iter().all(|&v| v == 235));
    }

    /// A picture decoded 4:2:0 (H.264, HEVC or codec/1 on the CPU: the library hands it
    /// over as SHQ0 with planes of exactly its size, §S.2a) is kept 4:2:0 with no copy for
    /// a 4:2:0 compositor, an odd height too; else written up to 4:2:2. Its chroma rows are
    /// the ones it came with.
    #[test]
    fn a_decoded_420_picture_stays_420() {
        for (w, h) in [(8usize, 6usize), (6, 5)] {
            let (cw, ch) = (Frame::chroma_width(w), h.div_ceil(2));
            let plane = |pw: usize, ph: usize, base: u8| Plane {
                width: pw,
                height: ph,
                data: (0..pw * ph).map(|i| base.wrapping_add(i as u8)).collect(),
            };
            let decoded = || Picture {
                fourcc: Fourcc::Shq0,
                width: w,
                height: h,
                format: idn_open_protocol::shq::Format::New,
                quality: 0,
                short_dc: false,
                high_precision: false,
                planes: vec![plane(w, h, 16), plane(cw, ch, 60), plane(cw, ch, 160)],
                precise: None,
                coefficients: None,
            };
            let p = decoded();
            let at = p.planes[1].data.as_ptr();
            let kept = Frame::from_owned_as(p, true);
            assert_eq!(kept.sampling, Sampling::S420, "{w}x{h}");
            assert_eq!(kept.cb().as_ptr(), at, "{w}x{h}: no copy");
            assert_eq!(kept.cb().len(), cw * ch);
            let up = Frame::from_owned_as(decoded(), false);
            assert_eq!(up.sampling, Sampling::S422);
            assert_eq!(
                up.into_420().cb(),
                kept.cb(),
                "{w}x{h}: the same rows either way"
            );
            // Fitted for a 4:2:0 compositor at its own size: as it is.
            let fitted = kept.fitted_as(w, h, Sampling::S420);
            assert_eq!((fitted.sampling, fitted.cr()), (Sampling::S420, kept.cr()));
        }
    }

    /// A 6 × 5 picture whose chroma rows differ: row r holds 10 r + x (Cb), 200 − r (Cr).
    fn rows_420_test(w: usize, h: usize) -> Frame {
        let mut f = Frame::black(w, h);
        let cw = Frame::chroma_width(w);
        let [_, cb, cr] = f.planes_mut();
        for r in 0..h {
            for x in 0..cw {
                cb[r * cw + x] = (10 * r + x) as u8;
                cr[r * cw + x] = (200 - r) as u8;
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
        let y = f.y().to_vec();
        let g = f.into_420();
        assert_eq!(g.sampling, Sampling::S420);
        assert_eq!(g.chroma_height(), 3);
        assert_eq!((g.cb().len(), g.cr().len()), (3 * 3, 3 * 3));
        assert_eq!(g.y(), &y[..]);
        // Rows 0 and 1: (x + 10 + x) / 2 rounded up = x + 5; rows 2 and 3: x + 25.
        assert_eq!(&g.cb()[..3], &[5, 6, 7]);
        assert_eq!(&g.cb()[3..6], &[25, 26, 27]);
        // Row 4 alone.
        assert_eq!(&g.cb()[6..], &[40, 41, 42]);
        // 200 and 199: 199.5 up to 200.
        assert_eq!(g.cr()[0], 200);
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
                &big.cb()[r * cw..][..cw],
                &small.cb()[(r / 2) * cw..][..cw],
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

    /// A shared picture's planes made with one copy are the planes its copy gave
    /// before (`clone`, to the chroma wanted, `into_planes`): 4:2:2 and 4:2:0 pictures,
    /// odd and even heights, with alpha, to each chroma and to their own; the picture is
    /// left as it was. Pictures without their samples here are left to the caller.
    #[test]
    fn planes_copied_are_the_planes_of_a_copy() {
        for (w, h) in [(6, 5), (8, 4), (2, 1)] {
            let mut keyed = rows_420_test(w, h);
            keyed.a = Some((0..w * h).map(|i| i as u8).collect());
            let pictures = [
                rows_420_test(w, h),
                rows_420_test(w, h).into_420(),
                keyed.clone(),
                keyed.into_420(),
            ];
            for f in &pictures {
                let before = f.clone();
                for want in [None, Some(Sampling::S422), Some(Sampling::S420)] {
                    let old = match want {
                        None => f.clone().into_planes(),
                        Some(s) => f.clone().into_sampling(s).into_planes(),
                    };
                    let new = f.planes_copied(want).expect("has samples");
                    assert_eq!(new, old, "{w}x{h} {:?} to {want:?}", f.sampling);
                }
                assert_eq!(f.y(), before.y());
                assert_eq!(
                    (f.cb(), f.cr(), &f.a),
                    (before.cb(), before.cr(), &before.a)
                );
            }
        }
        // Sizes only (no samples here): none.
        let mut sizes = Frame::black(4, 2);
        sizes.clear_planes(4, 2, Sampling::S422);
        assert_eq!(sizes.planes_copied(None), None);
        assert_eq!(sizes.planes_shared(None), None);
        // Too few chroma samples for its layout: none (the copy's way decides).
        let mut short = Frame::black(4, 4);
        let (y, cr) = (short.y().to_vec(), short.cr().to_vec());
        short.set_planes(y, vec![128; 3], cr);
        assert_eq!(short.planes_copied(Some(Sampling::S420)), None);
        assert_eq!(short.planes_shared(None), None);
    }

    /// The planes an output was sent before the code review, made as the old code made them (kept
    /// here to hold the new ways to it): the frame's planes copied (`clone`), taken to
    /// `want` (`into_420` averaging row pairs up, `into_422` writing each row twice; left
    /// as they are with too few chroma samples), then `into_planes` (sizes from the
    /// frame's, the alpha dropped).
    fn old_planes(f: &Frame, want: Option<Sampling>) -> Vec<Plane> {
        let (w, h) = (f.width, f.height);
        let cw = Frame::chroma_width(w);
        let want = want.unwrap_or(f.sampling);
        let (mut cb, mut cr) = (f.cb().to_vec(), f.cr().to_vec());
        let half = h.div_ceil(2);
        match (f.sampling, want) {
            (Sampling::S422, Sampling::S420) if cw > 0 && h > 0 => {
                if cb.len() >= cw * h && cr.len() >= cw * h {
                    let down = |c: &[u8]| -> Vec<u8> {
                        let mut out = Vec::new();
                        for j in 0..half {
                            let (r0, r1) = (2 * j, (2 * j + 1).min(h - 1));
                            for x in 0..cw {
                                out.push(mean_up(c[r0 * cw + x], c[r1 * cw + x]));
                            }
                        }
                        out
                    };
                    (cb, cr) = (down(&cb), down(&cr));
                }
            }
            (Sampling::S420, Sampling::S422) if cw > 0 && h > 0 => {
                if cb.len() >= cw * half && cr.len() >= cw * half {
                    let up = |c: &[u8]| -> Vec<u8> {
                        (0..h)
                            .flat_map(|r| c[(r / 2) * cw..][..cw].iter().copied())
                            .collect()
                    };
                    (cb, cr) = (up(&cb), up(&cr));
                }
            }
            _ => {}
        }
        let ch = want.chroma_height(h);
        vec![
            Plane {
                width: w,
                height: h,
                data: f.y().to_vec(),
            },
            Plane {
                width: cw,
                height: ch,
                data: cb,
            },
            Plane {
                width: cw,
                height: ch,
                data: cr,
            },
        ]
    }

    /// The planes each output sends now are the old copy's, byte for byte: shared as
    /// they are where the picture is laid out as wanted (program, mixes, preview passed
    /// through), else converted once ([`Frame::planes_copied`]), and a composed frame's
    /// moved ([`Frame::into_planes`]); 4:2:2 and 4:2:0, odd and even sizes, with alpha.
    #[test]
    fn sent_planes_are_the_old_copys() {
        for (w, h) in [(6, 5), (8, 4), (2, 1), (64, 35), (66, 36)] {
            let mut keyed = varied(w, h, 3, false);
            keyed.a = Some((0..w * h).map(|i| (i * 7) as u8).collect());
            let pictures = [
                varied(w, h, 1, false),
                varied(w, h, 2, true).into_420(),
                rows_420_test(w, h),
                keyed.clone(),
                keyed.into_420(),
            ];
            for f in &pictures {
                for want in [None, Some(Sampling::S422), Some(Sampling::S420)] {
                    let old = old_planes(f, want);
                    let at = format!("{w}x{h} {:?} to {want:?}", f.sampling);
                    let shared = f.planes_shared(want);
                    let as_is = want.is_none_or(|s| s == f.sampling);
                    assert_eq!(shared.is_some(), as_is, "{at}: shared only as it is");
                    let new = shared
                        .map(|p| (*p).clone())
                        .or_else(|| f.planes_copied(want))
                        .expect("has samples");
                    assert_eq!(new, old, "{at}");
                    let s = want.unwrap_or(f.sampling);
                    assert_eq!(f.clone().into_sampling(s).into_planes(), old, "{at}: moved");
                    assert_eq!(
                        *f.clone().into_sampling(s).into_shared_planes(),
                        old,
                        "{at}"
                    );
                }
            }
        }
    }

    /// A picture passed through unchanged is sent with its own planes, the very
    /// memory it was decoded into (no copy); a copy of it shares them until it is written
    /// to, then has its own and the planes sent and the picture are left as they were.
    #[test]
    fn a_picture_passed_through_is_sent_with_its_own_planes() {
        for (fourcc, keep_420) in [(Fourcc::Shq2, false), (Fourcc::Shq0, true)] {
            let (w, h) = (64, 36);
            let ch = if keep_420 { h / 2 } else { h };
            let plane = |pw: usize, ph: usize, base: u8| Plane {
                width: pw,
                height: ph,
                data: (0..pw * ph).map(|i| base.wrapping_add(i as u8)).collect(),
            };
            let p = Picture {
                fourcc,
                width: w,
                height: h,
                format: idn_open_protocol::shq::Format::New,
                quality: 100,
                short_dc: false,
                high_precision: false,
                planes: vec![plane(w, h, 16), plane(w / 2, ch, 60), plane(w / 2, ch, 160)],
                precise: None,
                coefficients: None,
            };
            let at = [0, 1, 2].map(|k| p.planes[k].data.as_ptr());
            let f = Arc::new(Frame::from_owned_as(p, keep_420));
            let sent = f.planes_shared(None).expect("its samples are here");
            assert!(Arc::ptr_eq(&sent, &f.planes), "{fourcc:?}: its own set");
            for (k, at) in at.into_iter().enumerate() {
                assert_eq!(sent[k].data.as_ptr(), at, "{fourcc:?} plane {k}: no copy");
            }
            let again = f.planes_shared(Some(f.sampling)).expect("laid out so");
            assert!(Arc::ptr_eq(&again, &sent));
            let other = match f.sampling {
                Sampling::S422 => Sampling::S420,
                Sampling::S420 => Sampling::S422,
            };
            assert_eq!(
                f.planes_shared(Some(other)),
                None,
                "converted by the caller"
            );
            // A copy: shared, then its own once written to.
            let mut c = (*f).clone();
            assert!(Arc::ptr_eq(&c.planes, &sent));
            c.y_mut()[0] = 1;
            assert!(!Arc::ptr_eq(&c.planes, &sent));
            assert_eq!((sent[0].data[0], f.y()[0], c.y()[0]), (16, 16, 1));
            assert_eq!(c.y()[1..], f.y()[1..]);
            assert_eq!((c.cb(), c.cr()), (f.cb(), f.cr()));
            // A composed frame's planes handed over: moved, not copied.
            let mut composed = Frame::black(w, h);
            composed.y_mut()[0] = 30;
            let y_at = composed.y().as_ptr();
            let moved = composed.into_shared_planes();
            assert_eq!((moved[0].data.as_ptr(), moved[0].data[0]), (y_at, 30));
        }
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
        let cb = f.cb_mut();
        for r in 0..h {
            for x in 0..cw {
                cb[r * cw + x] = (16 + x * 3 + (r / 2) * 5) as u8;
            }
        }
        let small = f.clone().into_420();
        let same = small.fitted(w, h);
        assert_eq!(same.sampling, Sampling::S422);
        assert_eq!(same, f);
        let near = |a: &Frame, b: &Frame| {
            assert_eq!(a.sampling, Sampling::S422);
            assert_eq!(
                (a.width, a.height, a.cb().len()),
                (b.width, b.height, b.cb().len())
            );
            assert_eq!(a.y(), b.y());
            let d = a.cb().iter().zip(b.cb()).map(|(p, q)| p.abs_diff(*q)).max();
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
            src.cb_mut()[r * scw..(r + 1) * scw]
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

    /// SpeedHQ 4:2:0 coefficients reconstructed on the CPU (§S.2a): asked for 4:2:0, the
    /// picture keeps its own chroma rows, as a whole decode gives them; asked for 4:2:2,
    /// each of those rows twice (code review 2026-12: only pictures in memory were
    /// tested).
    #[test]
    fn coefficients_in_420_come_out_with_their_own_rows() {
        use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
        use idn_open_protocol::shq::{Limits, VideoParams, decode, decode_coefficients};
        let (w, h) = (64, 32);
        let (cw, ch) = (Frame::chroma_width(w), h / 2);
        let plane = |width: usize, height: usize, step: usize| Plane {
            width,
            height,
            data: (0..width * height)
                .map(|i| (16 + (i * step) % 200) as u8)
                .collect(),
        };
        let planes = vec![plane(w, h, 7), plane(cw, ch, 3), plane(cw, ch, 5)];
        let payload = encode(
            &EncodeInput {
                fourcc: Fourcc::Shq0,
                width: w,
                height: h,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 92,
                ..Default::default()
            },
        );
        let vp = VideoParams {
            fourcc: *b"SHQ0",
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        let whole = Frame::from_owned_as(decode(&vp, &payload, &Limits::default()).unwrap(), true);
        assert_eq!(whole.sampling, Sampling::S420);
        let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        let f = Frame::from_owned(Picture::from_coefficients(c));
        assert!(f.deferred());
        let near = |a: &[u8], b: &[u8]| {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1)
        };
        let as_420 = f.pixels_as(Sampling::S420);
        assert_eq!(as_420.sampling, Sampling::S420);
        assert_eq!((as_420.cb().len(), as_420.cr().len()), (cw * ch, cw * ch));
        assert!(near(as_420.y(), whole.y()));
        assert!(near(as_420.cb(), whole.cb()));
        assert!(near(as_420.cr(), whole.cr()));
        let as_422 = f.pixels_as(Sampling::S422);
        assert_eq!(as_422.sampling, Sampling::S422);
        assert_eq!(as_422.y(), as_420.y());
        for (p422, p420) in [(as_422.cb(), as_420.cb()), (as_422.cr(), as_420.cr())] {
            assert_eq!(p422.len(), cw * h);
            for r in 0..h {
                assert_eq!(p422[r * cw..][..cw], p420[(r / 2) * cw..][..cw], "row {r}");
            }
        }
    }

    /// A picture's memory is counted as allocated, not as used (a small picture's planes
    /// in a larger one's memory took several times what was counted, a lab check); made to
    /// fit, it takes what it uses, its samples the same. A plane shared with a copy is left
    /// as it is.
    #[test]
    fn memory_counted_as_allocated_and_made_to_fit() {
        let roomy = |n: usize, v: u8| {
            let mut d = Vec::with_capacity(4 * n);
            d.resize(n, v);
            d
        };
        let (w, h) = (64usize, 16usize);
        let n = w * h;
        let c = Frame::chroma_width(w) * h;
        let mut f = Frame::from_planes(
            w,
            h,
            Sampling::S422,
            roomy(n, 16),
            roomy(c, 128),
            roomy(c, 128),
        );
        let used = n + 2 * c;
        assert!(f.bytes() >= 4 * used, "{}", f.bytes());
        let copy = f.clone();
        f.fit_memory();
        assert!(f.bytes() >= 4 * used, "shared: left as it is");
        drop(copy);
        f.fit_memory();
        assert!(f.bytes() <= used * 5 / 4, "{} for {used}", f.bytes());
        assert_eq!((f.y().len(), f.cb().len(), f.cr().len()), (n, c, c));
        assert!(f.y().iter().all(|&v| v == 16) && f.cb().iter().all(|&v| v == 128));
        // One with no more room than a quarter over is left as it is.
        let mut g = Frame::solid(w, h, Ycc::BLACK);
        let before = g.bytes();
        g.fit_memory();
        assert_eq!(g.bytes(), before);
    }
}
