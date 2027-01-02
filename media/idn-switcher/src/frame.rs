//! Pictures as the compositor works on them: 8-bit Y'CbCr 4:2:2 planes, limited range
//! (Y 16–235, Cb/Cr 16–240), with an optional alpha plane (0–255), at the program size
//! (spec/extensions/idn-switcher.md §S.2). A picture in 4:2:0 (§S.2a) is a [`Frame`] whose
//! [`sampling`](Frame::sampling) says so: its chroma planes have half the rows. A program
//! composed in 4:2:0 is one; so are inputs' pictures and scenes drawn on the CPU while
//! pictures are kept 4:2:0 ([`Frame::from_owned_as`] with `keep_420`).

#[cfg(feature = "gpu")]
use idn_common::sync::LockOk as _;
use idn_open_protocol::color::ColorConfig;
#[cfg(feature = "gpu")]
use idn_open_protocol::gpu::ReadBuffers;
use idn_open_protocol::scale::Letterbox;
use idn_open_protocol::shq::{CoefPicture, Fourcc, Picture, Plane};
use std::sync::Arc;
#[cfg(feature = "gpu")]
use std::{cell::Cell, time::Duration};

/// A picture as its source sent it, with more than 8 bits a sample or in colours of its own
/// (HDR), beside the 8-bit [`Frame`] the rest of the switcher uses: the program's compositor
/// takes this one, so the source keeps its shades and its highlights (idn-switcher.md §S.34).
/// It has no alpha: where a picture's alpha counts, its 8-bit samples are taken.
#[derive(Debug, PartialEq)]
pub struct Original {
    pub color: ColorConfig,
    pub samples: Samples,
}

/// Where an [`Original`]'s samples are.
#[derive(Debug, PartialEq)]
pub enum Samples {
    /// Here: 16-bit Y, Cb and Cr, 4:2:2 (P216's scale).
    Here([Vec<u16>; 3]),
    /// On the compositor's GPU, 8 or 16 bits a sample, 4:2:2 or 4:2:0.
    OnGpu(Arc<OnGpu>),
}

impl Original {
    /// The memory it takes, bytes.
    fn bytes(&self) -> usize {
        match &self.samples {
            Samples::Here(planes) => planes.iter().map(|p| p.capacity() * 2).sum(),
            Samples::OnGpu(g) => g.bytes(),
        }
    }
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
/// or the preview) is sent with no copy ([`planes_shared`](Frame::planes_shared);
/// each such picture was copied whole for each output). A copy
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
    /// its planes empty (`a` is `Some(empty)` when it has alpha there): copied into the
    /// compositor's buffers on the GPU, read back where samples are needed
    /// ([`Frame::pixels`]). Of 8 bits a sample, or of 16 (one filtered in 16 bits).
    pub gpu: Option<Arc<OnGpu>>,
    /// The colours of its samples: BT.709 limited, or an HDR source's own where the
    /// program is HDR in the same transfer (they are then taken up as they are). A copy and a
    /// scaled picture keep them.
    pub color: ColorConfig,
    /// The picture as its source sent it, where that is more than these samples. Only the
    /// picture as it came has it: a copy ([`Clone`]), one made from it (scaled, filtered) or
    /// written to has none. (It was kept in a process-wide table beside the picture, searched
    /// under one lock for every picture.)
    pub original: Option<Arc<Original>>,
    /// Read from the GPU for a long delay ([`Frame::brought_down`]).
    #[cfg(feature = "gpu")]
    brought: bool,
}

#[cfg(feature = "gpu")]
thread_local! {
    /// How long pictures that were read from the GPU took to go up there again on this thread
    /// since the last look ([`Frame::gone_up`]).
    static GONE_UP: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// A picture on the compositor's GPU: its planes (4:2:0 or 4:2:2, and its alpha if it has
/// one) in a buffer there.
pub struct OnGpu {
    #[cfg(feature = "gpu")]
    pub picture: idn_open_protocol::gpu::GpuPicture,
    #[cfg(feature = "gpu")]
    pub hand: idn_open_protocol::gpu::GpuHandIn,
    /// Its source's pictures read back so far.
    #[cfg(feature = "gpu")]
    pub reads: Arc<ReadBack>,
}

/// One source's pictures (an input's, a mix's) as read back from the GPU: the last one
/// read stands in for one that can't be (it came out black, and nothing said so), with the
/// error logged once and kept for the state.
#[cfg(feature = "gpu")]
#[derive(Default)]
pub struct ReadBack(
    std::sync::Mutex<Reads>,
    /// The buffers they are read through.
    idn_open_protocol::gpu::ReadBuffers,
);

#[cfg(feature = "gpu")]
#[derive(Default)]
struct Reads {
    /// The last picture read, and when.
    last: Option<(std::time::Instant, Frame)>,
    /// When reading last failed, and why.
    failed: Option<(std::time::Instant, String)>,
}

#[cfg(feature = "gpu")]
impl ReadBack {
    /// A larger picture read this recently stays the one kept, not a smaller one read
    /// since (a multiview tile's).
    const LARGER_FOR: std::time::Duration = std::time::Duration::from_secs(1);
    /// Reading is failing for this long after it last did; a failure later than that is
    /// logged again.
    const FAILING_FOR: std::time::Duration = std::time::Duration::from_secs(10);

    /// `f`, just read back: kept (its planes shared, not copied) and handed on.
    fn read(&self, f: Frame) -> Frame {
        let now = std::time::Instant::now();
        let mut s = self.0.lock_ok();
        if s.last
            .as_ref()
            .is_none_or(|(at, l)| f.width >= l.width || now.duration_since(*at) >= Self::LARGER_FOR)
        {
            s.last = Some((now, f.clone()));
        }
        f
    }

    /// The picture to show for one of `w` × `h` that couldn't be read (`error`): the last
    /// one read, at that size (4:2:0 only with `keep_420`), or black when there is none.
    fn failed(&self, error: String, (w, h): (usize, usize), keep_420: bool) -> Frame {
        let last = {
            let now = std::time::Instant::now();
            let mut s = self.0.lock_ok();
            if s.failed
                .as_ref()
                .is_none_or(|(at, _)| now.duration_since(*at) >= Self::FAILING_FOR)
            {
                idn_open_protocol::log::log(&format!(
                    "switcher: a picture can't be read back from the GPU ({error}); the last one stays"
                ));
            }
            s.failed = Some((now, error));
            s.last.as_ref().map(|(_, f)| f.clone())
        };
        let Some(f) = last else {
            return Frame::black(w, h);
        };
        let f = if (f.width, f.height) == (w, h) {
            f
        } else {
            f.scaled((0.0, 0.0, 1.0, 1.0), w, h)
        };
        if keep_420 { f } else { f.into_422() }
    }

    /// Lets go of the buffers it reads through once unused for a few seconds (a 2160p
    /// picture's is about 16 MB).
    pub fn let_go_unused(&self) {
        self.1.let_go_unused();
    }

    /// Why pictures can't be read back, while they can't.
    pub fn error(&self) -> Option<String> {
        self.0
            .lock_ok()
            .failed
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Self::FAILING_FOR)
            .map(|(_, e)| e.clone())
    }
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
    /// Its Y, Cb and Cr with all their bits, 4:2:2 (P216's scale); `through`: the reader's own
    /// buffers, not its source's.
    #[cfg(feature = "gpu")]
    fn read_deep(&self, through: Option<&ReadBuffers>) -> Result<[Vec<u16>; 3], String> {
        let planes = self
            .picture
            .read_planes16_kept(&self.hand, through.unwrap_or(&self.reads.1))
            .map_err(|e| e.to_string())?;
        let at = &self.picture.planes;
        let (Some(luma), Some(chroma)) = (at.first(), at.get(1)) else {
            return Err("a picture without its planes".into());
        };
        let (cw, h) = (chroma.width as usize, luma.height as usize);
        // (4:2:0: each row of chroma twice.)
        let rows = |c: Vec<u16>| {
            if c.len() == cw * h {
                return Some(c);
            }
            let half = c.len() == cw * h.div_ceil(2);
            half.then(|| {
                let mut twice = vec![0; cw * h];
                rows_twice(&c, cw, &mut twice);
                twice
            })
        };
        let mut planes = planes.into_iter();
        let (Some(y), Some(cb), Some(cr)) = (planes.next(), planes.next(), planes.next()) else {
            return Err("a picture without its planes".into());
        };
        match (rows(cb), rows(cr)) {
            (Some(cb), Some(cr)) => Ok([y, cb, cr]),
            _ => Err("a picture with planes of other sizes".into()),
        }
    }

    /// Its samples, read back (4:2:2, or 4:2:0 as decoded).
    #[cfg(feature = "gpu")]
    fn read(&self) -> Result<Picture, String> {
        self.read_of(&self.picture, None)
    }

    /// Shrunk to `w` × `h` on the GPU, then read back: a tile's worth, not the whole
    /// picture (the multiview's tiles of 2160p pictures kept there read each whole, 50-140
    /// ms of a frame).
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
        self.read_of(&small, None)
    }

    /// `picture`'s samples, read back (`through` as in [`read_deep`](Self::read_deep)).
    #[cfg(feature = "gpu")]
    fn read_of(
        &self,
        picture: &idn_open_protocol::gpu::GpuPicture,
        through: Option<&ReadBuffers>,
    ) -> Result<Picture, String> {
        let planes = picture
            .read_planes_kept(&self.hand, through.unwrap_or(&self.reads.1))
            .map_err(|e| e.to_string())?;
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
static BT709: std::sync::LazyLock<ColorConfig> = std::sync::LazyLock::new(ColorConfig::default);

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
    /// [`original`](Frame::original): a copy is mostly made to be changed.
    fn clone(&self) -> Frame {
        Frame {
            width: self.width,
            height: self.height,
            planes: self.planes.clone(),
            a: self.a.as_deref().map(pooled),
            sampling: self.sampling,
            coefs: self.coefs.clone(),
            gpu: self.gpu.clone(),
            color: self.color,
            original: None,
            #[cfg(feature = "gpu")]
            brought: false,
        }
    }
}

impl PartialEq for Frame {
    /// The same picture: sizes, samples (not where they are kept), layout, alpha, and the
    /// same coefficients, GPU picture, colours and original.
    fn eq(&self, o: &Frame) -> bool {
        (self.width, self.height, self.sampling) == (o.width, o.height, o.sampling)
            && self.y() == o.y()
            && self.cb() == o.cb()
            && self.cr() == o.cr()
            && self.a == o.a
            && self.coefs == o.coefs
            && self.gpu == o.gpu
            && self.color == o.color
            && self.original == o.original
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
            color: ColorConfig::default(),
            original: None,
            #[cfg(feature = "gpu")]
            brought: false,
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
        self.original = None;
        &mut own(&mut self.planes)[0].data
    }

    /// Its Cb to write to (as [`y_mut`](Self::y_mut)).
    pub fn cb_mut(&mut self) -> &mut [u8] {
        self.original = None;
        &mut own(&mut self.planes)[1].data
    }

    /// Its Cr to write to (as [`y_mut`](Self::y_mut)).
    pub fn cr_mut(&mut self) -> &mut [u8] {
        self.original = None;
        &mut own(&mut self.planes)[2].data
    }

    /// Y, Cb and Cr to write to at once (as [`y_mut`](Self::y_mut)).
    pub fn planes_mut(&mut self) -> [&mut [u8]; 3] {
        self.original = None;
        three(own(&mut self.planes))
    }

    /// Y, Cb and Cr to write to, and the alpha (`None`: opaque).
    pub fn planes_alpha_mut(&mut self) -> ([&mut [u8]; 3], Option<&mut [u8]>) {
        self.original = None;
        let a = self.a.as_deref_mut();
        (three(own(&mut self.planes)), a)
    }

    /// Its planes replaced by these (laid out as its [`sampling`](Self::sampling) at its
    /// size); the old ones go back to the decoder when they were this frame's alone.
    pub fn set_planes(&mut self, y: Vec<u8>, cb: Vec<u8>, cr: Vec<u8>) {
        self.original = None;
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
        self.original = None;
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
        self.original = None;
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
    /// coefficients, its original's samples, each as allocated (its room, not only what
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
            + self.original.as_ref().map_or(0, |o| o.bytes())
    }

    /// What of that is on the GPU: its buffer there, and its original's.
    #[cfg(feature = "gpu")]
    pub(crate) fn bytes_on_gpu(&self) -> usize {
        let original = match self.original.as_ref().map(|o| &o.samples) {
            Some(Samples::OnGpu(g)) => g.bytes(),
            _ => 0,
        };
        self.gpu.as_ref().map_or(0, |g| g.bytes()) + original
    }

    /// The memory it takes, or would take once read back from the GPU, bytes.
    pub(crate) fn bytes_here(&self) -> usize {
        if self.gpu.is_none() {
            return self.bytes();
        }
        let samples = self.width * self.height;
        let alpha = if self.a.is_some() { samples } else { 0 };
        let deep = if self.original.is_some() { 4 } else { 0 };
        samples * (2 + deep) + alpha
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
        if let Some(o) = self.original.as_mut().and_then(Arc::get_mut)
            && let Samples::Here(planes) = &mut o.samples
        {
            planes.iter_mut().for_each(fit);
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

    /// Its samples, in the colours `from` says, made BT.709 limited (what every frame here
    /// is): another matrix or range in place, PQ and HLG tone-mapped. Its alpha stays. For
    /// a picture whose samples are here.
    pub fn to_bt709(&mut self, from: &ColorConfig) {
        use idn_open_protocol::color::{Transfer, recolor, to_bt709};
        if !self.has_samples() {
            return;
        }
        let (w, h) = (self.width, self.height);
        self.color = ColorConfig::default();
        if from.transfer == Transfer::Sdr {
            let t = recolor::terms(from.matrix, from.limited);
            let [y, cb, cr] = self.planes_mut();
            recolor::planes(y, cb, cr, w, Frame::chroma_width(w), &t);
            return;
        }
        let layout = match self.sampling {
            Sampling::S422 => Fourcc::Shq2,
            Sampling::S420 => Fourcc::Shq0,
        };
        let mut made = to_bt709(&self.planes, w, h, layout, from).into_iter();
        if let (Some(y), Some(cb), Some(cr)) = (made.next(), made.next(), made.next()) {
            self.set_planes(y.data, cb.data, cr.data);
        }
    }

    /// Its two woven fields made one picture by `with` (its source's), the top field kept
    /// or the bottom one. For a picture whose samples are here.
    pub fn deinterlace(&mut self, with: &mut idn_open_protocol::fields::Deinterlacer, top: bool) {
        if !self.has_samples() {
            return;
        }
        let sizes = self.sizes();
        for ((k, p), (w, h)) in self.planes_mut().into_iter().enumerate().zip(sizes) {
            with.plane(k, p, w, h, top);
        }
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

    /// This picture (its planes in memory; BT.709, limited range) as a JPEG at `quality`
    /// (1–100), by `idn_common::jpeg`, which makes it JPEG's own Y'CbCr; empty for a
    /// picture whose planes aren't here.
    pub fn jpeg(&self, quality: u8) -> Vec<u8> {
        idn_common::jpeg::encode(
            &idn_common::jpeg::Planes {
                width: self.width,
                height: self.height,
                y: self.y(),
                cb: self.cb(),
                cr: self.cr(),
                limited: true,
                matrix: idn_common::jpeg::Matrix::Bt709,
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
                    color: ColorConfig::default(),
                    original: None,
                    #[cfg(feature = "gpu")]
                    brought: false,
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
        // 4:2:0, each plane exactly its size: the luma as it is, only the chroma copied.
        let ch = Sampling::S420.chroma_height(h);
        let half = p.fourcc == Fourcc::Shq0
            && p.planes.len() == 3
            && fits(&p.planes[0], w)
            && (p.planes[1..].iter())
                .all(|pl| pl.width == cw && pl.height == ch && pl.data.len() == cw * ch);
        if half {
            let mut planes = p.planes.into_iter().map(|pl| pl.data);
            let [y, cb, cr] = std::array::from_fn(|_| planes.next().unwrap_or_default());
            let twice = |c: Vec<u8>| {
                let out = double_rows(&c, cw, h);
                recycle(c);
                out
            };
            return Frame::from_planes(w, h, Sampling::S422, y, twice(cb), twice(cr));
        }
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
            color: ColorConfig::default(),
            original: None,
            #[cfg(feature = "gpu")]
            brought: false,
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
                Ok(p) => g
                    .reads
                    .read(self.recoloured(Frame::from_owned_as(p, keep_420))),
                Err(e) => {
                    let mut f = g.reads.failed(e, (self.width, self.height), keep_420);
                    // (The last one read may be of this source without its key, or with it:
                    // it stands in with an alpha exactly where this one has one.)
                    match (&self.a, &f.a) {
                        (None, Some(_)) => f.a = None,
                        (Some(_), None) => f.a = Some(vec![255; f.width * f.height]),
                        _ => {}
                    }
                    f
                }
            };
        }
        match &self.coefs {
            Some(c) => self.recoloured(Frame::from_owned_as(
                idn_open_protocol::shq::reconstruct(c),
                keep_420,
            )),
            None => self.clone(),
        }
    }

    /// As [`pixels`](Self::pixels), but `None` for one kept on the GPU that can't be read back
    /// (with no other in its place).
    #[cfg(feature = "gpu")]
    pub(crate) fn pixels_read(&self) -> Option<Frame> {
        let Some(g) = &self.gpu else {
            return Some(self.pixels());
        };
        let p = g.read().ok()?;
        Some(
            g.reads
                .read(self.recoloured(Frame::from_owned_as(p, false))),
        )
    }

    /// This picture in this memory with all its bits: for one that is kept a while, and would
    /// take a buffer of the GPU's for as long; read through `down`. `Err`: a part of it can't be
    /// read.
    #[cfg(feature = "gpu")]
    pub(crate) fn brought_down(&self, down: &ReadBuffers) -> Result<Frame, String> {
        if let Some(f) = self.sixteen_down(down)? {
            return Ok(f.into_brought());
        }
        let mut f = match &self.gpu {
            // (Not the one that stands in for others that can't be read: it is an old one.)
            Some(g) => {
                let read = g.read_of(&g.picture, Some(down))?;
                self.recoloured(Frame::from_owned_as(read, false))
            }
            None => self.clone(),
        };
        f.original = self.original_through(Some(down))?;
        f.fit_memory();
        Ok(f.into_brought())
    }

    /// This picture as one that was read from the GPU.
    #[cfg(feature = "gpu")]
    pub(crate) fn into_brought(mut self) -> Frame {
        self.brought = true;
        self
    }

    /// Whether it was read from the GPU, and goes up there again each time it is to be shown.
    #[cfg(feature = "gpu")]
    pub(crate) fn to_go_up(&self) -> bool {
        self.brought
    }

    /// What of it goes up then, bytes: its samples, and those of 16 bits it is kept with while
    /// the program takes them.
    #[cfg(feature = "gpu")]
    pub(crate) fn up_bytes(&self) -> usize {
        let deep = match self.original.as_ref().map(|o| &o.samples) {
            Some(Samples::Here(planes)) => planes.iter().map(|p| p.len() * 2).sum(),
            _ => 0,
        };
        self.y().len() + self.cb().len() + self.cr().len() + deep
    }

    /// It went up, or a part of it, and this thread took that long over it: noted where it was
    /// read from there.
    #[cfg(feature = "gpu")]
    pub(crate) fn went_up(&self, took: Duration) {
        if self.brought {
            GONE_UP.set(GONE_UP.get() + took);
        }
    }

    /// How long that took on this thread since the last look.
    #[cfg(feature = "gpu")]
    pub(crate) fn gone_up() -> Duration {
        GONE_UP.take()
    }

    /// The same for one of 16 bits a sample itself, without an alpha: read once, its 8 bits
    /// rounded from those here (it was read twice, 32 MB each time at 2160p). `None`: another.
    #[cfg(feature = "gpu")]
    fn sixteen_down(&self, down: &ReadBuffers) -> Result<Option<Frame>, String> {
        use idn_open_protocol::picture::Depth;
        let (w, h) = (self.width, self.height);
        let Some(g) = self.gpu.as_ref().filter(|g| {
            let at = &g.picture.planes;
            g.picture.desc.depth == Depth::Sixteen
                && self.original.is_none()
                && at.len() == 3
                && at[1].width as usize == Frame::chroma_width(w)
        }) else {
            return Ok(None);
        };
        let deep = g.read_deep(Some(down))?;
        // (Rounded as `Plane16::to_8bit` does.)
        let [y, cb, cr] = deep.each_ref().map(|plane| {
            let mut out = Plane::buffer(plane.len());
            for (out, v) in out.iter_mut().zip(plane) {
                *out = ((u32::from(*v) + 128) >> 8).min(255) as u8;
            }
            out
        });
        let eight = Frame::from_planes(w, h, Sampling::S422, y, cb, cr);
        let mut f = self.recoloured(eight);
        f.original = Some(Arc::new(Original {
            color: self.color,
            samples: Samples::Here(deep),
        }));
        f.fit_memory();
        Ok(Some(f))
    }

    /// What it has of more than 8 bits, in this memory; `None`: it has no such.
    #[cfg(feature = "gpu")]
    pub(crate) fn original_here(&self) -> Result<Option<Arc<Original>>, String> {
        self.original_through(None)
    }

    /// The same, `through` the reader's own buffers.
    #[cfg(feature = "gpu")]
    fn original_through(
        &self,
        through: Option<&ReadBuffers>,
    ) -> Result<Option<Arc<Original>>, String> {
        use idn_open_protocol::picture::Depth;
        let deep = |color, g: &OnGpu| -> Result<Arc<Original>, String> {
            let samples = Samples::Here(g.read_deep(through)?);
            Ok(Arc::new(Original { color, samples }))
        };
        Ok(match (&self.original, &self.gpu) {
            (Some(o), _) => match &o.samples {
                Samples::Here(_) => Some(o.clone()),
                Samples::OnGpu(g) => Some(deep(o.color, g)?),
            },
            // One of 16 bits itself.
            (None, Some(g)) if g.picture.desc.depth == Depth::Sixteen => Some(deep(self.color, g)?),
            _ => None,
        })
    }

    /// `f`, made of this picture's samples, said to be in its colours.
    fn recoloured(&self, mut f: Frame) -> Frame {
        f.color = self.color;
        f
    }

    /// Whether its samples aren't here (coefficients, or kept on the GPU): those who need
    /// them take [`pixels`](Self::pixels).
    pub fn deferred(&self) -> bool {
        self.coefs.is_some() || self.gpu.is_some()
    }

    /// A picture kept on the GPU (§E.27), as decoded or received there: its sizes, no
    /// samples here (one of four planes has alpha). `reads`: its source's.
    #[cfg(feature = "gpu")]
    pub fn on_gpu(
        picture: idn_open_protocol::gpu::GpuPicture,
        hand: idn_open_protocol::gpu::GpuHandIn,
        reads: Arc<ReadBack>,
    ) -> Frame {
        let (w, h) = (
            picture.planes[0].width as usize,
            picture.planes[0].height as usize,
        );
        let mut f = Frame::from_planes(w, h, Sampling::S422, Vec::new(), Vec::new(), Vec::new());
        f.color = picture.desc.color;
        f.a = (picture.planes.len() > 3).then(Vec::new);
        f.gpu = Some(Arc::new(OnGpu {
            picture,
            hand,
            reads,
        }));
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
    /// at all.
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
        let fit = Letterbox::fit(self.width, self.height, width, height, 1);
        let (ox, oy, sw, sh) = fit.rect();
        let scaled = self.scaled((0.0, 0.0, 1.0, 1.0), sw, sh);
        let mut out = self.recoloured(Frame::black(width, height));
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
    /// `width` × `height`, bilinear, averaged below half size (8-bit weights, rows in
    /// parallel), as 4:2:2.
    pub fn scaled(&self, crop: (f64, f64, f64, f64), width: usize, height: usize) -> Frame {
        #[cfg(feature = "gpu")]
        if let Some(g) = &self.gpu
            // (Shrunk there without an alpha.)
            && self.a.is_none()
            && crop == (0.0, 0.0, 1.0, 1.0)
            && width <= self.width
            && height <= self.height
            && let Ok(p) = g.read_shrunk(width, height)
        {
            // Shrunk there: the size asked for exactly.
            return g.reads.read(self.recoloured(Frame::from_owned(p)));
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
                self.recoloured(Frame::from_owned(idn_open_protocol::shq::reconstruct_half(
                    c,
                )))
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
        let mut f = self.recoloured(Frame::from_planes(width, height, Sampling::S422, y, cb, cr));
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
mod tests;
