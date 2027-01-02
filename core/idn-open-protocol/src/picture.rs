//! What a picture is, wherever it lies: its layout, its size, 8 or 16 bits a sample and its
//! colours, in one small [`PictureDesc`]. Every picture on the GPU carries one
//! (`GpuPicture::desc`, with the `gpu` feature); a picture in memory says the same in fields
//! of its own (its colours beside its layout and size, 16 bits by having 16-bit planes) and
//! gives one when asked ([`TappedFrame::desc`](crate::api::TappedFrame::desc),
//! [`VideoIn::desc`](crate::input::VideoIn::desc)).
//!
//! Colours are a [`ColorConfig`], the one the conversions take. Its words on the network are
//! [`ColorInfo`]'s; [`PictureDesc::color_info`] and [`ColorInfo::to_config`] go between them.
//!
//! A picture above 8 bits has no 8-bit copy made in advance: [`Planes8`] makes it the first
//! time somebody asks.

use crate::color::ColorConfig;
use crate::ext::ColorInfo;
use crate::shq::{Fourcc, Plane, Plane16};
use std::sync::{Arc, OnceLock};

/// What a sample is kept in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Depth {
    /// A byte.
    #[default]
    Eight,
    /// 16 bits, little-endian on the GPU, the value in the upper bits: an 8-bit `v` is
    /// `v << 8`, a 10-bit one `v << 6` (as P216, P010 and [`Plane16`] have it).
    Sixteen,
}

impl Depth {
    /// Bytes a sample.
    pub const fn bytes(self) -> u32 {
        match self {
            Depth::Eight => 1,
            Depth::Sixteen => 2,
        }
    }
}

/// A picture's layout, size, depth and colours.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureDesc {
    /// Chroma sampling, and whether there is alpha. (Says nothing of a picture that is one
    /// plane of RGBA.)
    pub layout: Fourcc,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// What its samples are kept in.
    pub depth: Depth,
    /// How many of those bits the source meant: 8, 10, 12 or 16. Never less than the 8 of a
    /// byte, nor more than the samples have.
    pub bits: u8,
    /// Matrix, range, transfer, primaries, and how colour relates to alpha.
    pub color: ColorConfig,
}

impl PictureDesc {
    /// An 8-bit picture in the usual colours: BT.709, limited range, SDR.
    pub fn eight(layout: Fourcc, width: u32, height: u32) -> Self {
        PictureDesc {
            layout,
            width,
            height,
            depth: Depth::Eight,
            bits: 8,
            color: ColorConfig::default(),
        }
    }

    /// A picture of 16-bit samples of which `bits` mean something (8 to 16), in the usual
    /// colours; others with [`with_color`](Self::with_color).
    pub fn sixteen(layout: Fourcc, width: u32, height: u32, bits: u8) -> Self {
        PictureDesc {
            depth: Depth::Sixteen,
            bits: bits.clamp(8, 16),
            ..PictureDesc::eight(layout, width, height)
        }
    }

    /// The same picture in these colours.
    pub fn with_color(self, color: ColorConfig) -> Self {
        PictureDesc { color, ..self }
    }

    /// The same kind of picture at another size (a scaled copy).
    pub fn sized(self, width: u32, height: u32) -> Self {
        PictureDesc {
            width,
            height,
            ..self
        }
    }

    /// An 8-bit picture whose planes have `sizes` (width, height): its layout read off them.
    /// Planes that are no layout's (one of RGBA) get 4:4:4's name and the first one's size.
    pub fn of_planes(sizes: &[(u32, u32)]) -> Self {
        let (width, height) = sizes.first().copied().unwrap_or((0, 0));
        let layout = [
            Fourcc::Shq2,
            Fourcc::Shq0,
            Fourcc::Shq4,
            Fourcc::Shq7,
            Fourcc::Shq9,
        ]
        .into_iter()
        .find(|&l| PictureDesc::eight(l, width, height).plane_sizes() == sizes)
        .unwrap_or(Fourcc::Shq4);
        PictureDesc::eight(layout, width, height)
    }

    /// Its planes' sizes in samples: Y, Cb, Cr (and alpha).
    pub fn plane_sizes(&self) -> Vec<(u32, u32)> {
        self.layout
            .plane_sizes(self.width as usize, self.height as usize)
            .into_iter()
            .map(|(w, h)| (w as u32, h as u32))
            .collect()
    }

    /// The bytes its planes take with no padding between rows.
    pub fn bytes(&self) -> u64 {
        let samples: u64 = self
            .plane_sizes()
            .iter()
            .map(|&(w, h)| u64::from(w) * u64::from(h))
            .sum();
        samples * u64::from(self.depth.bytes())
    }

    /// Its colours and bits in the words the network has for them. (Where the chroma samples
    /// sit isn't kept here: the usual place is said.)
    pub fn color_info(&self) -> ColorInfo {
        ColorInfo {
            bits: self.bits,
            ..ColorInfo::from_config(&self.color)
        }
    }
}

/// Planes of `sizes` (width, height) with no samples: how a picture that is elsewhere (on the
/// GPU, or in 16 bits only) says its planes' sizes.
pub fn sizes_only(sizes: &[(usize, usize)]) -> Vec<Plane> {
    sizes
        .iter()
        .map(|&(width, height)| Plane {
            width,
            height,
            data: Vec::new(),
        })
        .collect()
}

/// A picture's 8-bit samples while they are somewhere else than in this process's memory: in
/// memory the GPU wrote, read from there only once somebody takes them, on that one's thread
/// ([`Planes8::later`]). Whoever lends them may take them back while nobody reads them.
pub trait SamplesLater: Send + Sync {
    /// Writes them into `planes` (each one's rows packed, in the layout's order); false when
    /// they were taken back or couldn't be read.
    fn read(&self, planes: &mut [&mut [u8]]) -> bool;
    /// Whether they can still be read. Never waits.
    fn there(&self) -> bool;
    /// They won't be read again: their place may be used for another picture.
    fn done(&self);
}

/// A picture's 8-bit planes: there already, or made from its 16-bit ones, or read from where
/// they are ([`SamplesLater`]), the first time somebody asks for them. Used as the planes themselves (`planes[0]`, `planes.iter()`),
/// which asks. What only needs their sizes, or whether there are samples, doesn't make them:
/// [`sizes`](Self::sizes), [`has_samples`](Self::has_samples), [`len`](Self::len).
///
/// Clones share the planes, and share them being made: once for all.
#[derive(Clone)]
pub struct Planes8(Kept);

#[derive(Clone)]
enum Kept {
    /// They came as they are.
    Here(Arc<Vec<Plane>>),
    /// To be made from 16 bits.
    Asked(Arc<FromSixteen>),
    /// To be read from where they are.
    Later(Arc<FromElsewhere>),
}

struct FromElsewhere {
    sizes: Vec<(usize, usize)>,
    from: Arc<dyn SamplesLater>,
    /// Nothing wants them in this process's memory: read straight to where they go.
    straight: bool,
    /// Once read, or (their sizes only) once that failed.
    eight: OnceLock<Arc<Vec<Plane>>>,
}

impl FromElsewhere {
    fn read(&self) -> Arc<Vec<Plane>> {
        let mut planes: Vec<Plane> = self
            .sizes
            .iter()
            .map(|&(width, height)| Plane {
                width,
                height,
                data: Plane::buffer(width * height),
            })
            .collect();
        let whole = {
            let mut places: Vec<&mut [u8]> = planes.iter_mut().map(|p| &mut p.data[..]).collect();
            self.from.read(&mut places)
        };
        self.from.done();
        if whole {
            return Arc::new(planes);
        }
        // (What the buffers had before is no picture.)
        Arc::new(sizes_only(&self.sizes))
    }
}

struct FromSixteen {
    sixteen: Arc<Vec<Plane16>>,
    eight: OnceLock<Arc<Vec<Plane>>>,
}

impl Planes8 {
    /// Those of a picture above 8 bits, each sample rounded when they are asked for.
    pub fn from_sixteen(sixteen: Arc<Vec<Plane16>>) -> Self {
        Planes8(Kept::Asked(Arc::new(FromSixteen {
            sixteen,
            eight: OnceLock::new(),
        })))
    }

    /// Planes of `sizes` (width, height) whose samples are read `from` where they are, once
    /// somebody asks for them. `straight`: only a place outside this process's memory wants
    /// them (the shared memory of this machine's receivers), which they are then copied into
    /// with no copy here.
    pub fn later(sizes: Vec<(usize, usize)>, from: Arc<dyn SamplesLater>, straight: bool) -> Self {
        Planes8(Kept::Later(Arc::new(FromElsewhere {
            sizes,
            from,
            straight,
            eight: OnceLock::new(),
        })))
    }

    /// Whether they came as ones to be read later ([`later`](Self::later)), read by now or not.
    pub fn is_later(&self) -> bool {
        matches!(self.0, Kept::Later(_))
    }

    /// Whether they were to be read later, and can't be any more: taken back before anyone
    /// read them, or the reading failed. Reads nothing.
    pub fn taken_back(&self) -> bool {
        self.is_later() && !self.has_samples()
    }

    /// Brings samples that are elsewhere into this memory, now; whether the picture's samples
    /// are here. (Ones made from 16 bits are here, as those: not made for this.)
    pub fn bring(&self) -> bool {
        if self.is_later() {
            self.made();
        }
        self.has_samples()
    }

    /// Where the samples are to be read from straight into shared memory: for planes to be
    /// read later that nothing wants here and nobody has read.
    pub(crate) fn straight(&self) -> Option<&dyn SamplesLater> {
        match &self.0 {
            Kept::Later(f) if f.straight && f.eight.get().is_none() => Some(&*f.from),
            _ => None,
        }
    }

    /// As a tap gets them: ones to be read later have their sizes only, as a picture's that
    /// is on the GPU alone.
    pub(crate) fn for_tap(&self) -> Self {
        if self.is_later() {
            return sizes_only(&self.sizes()).into();
        }
        self.clone()
    }

    /// The planes, made now if they aren't yet (or read: of ones that can't be read any more
    /// their sizes only). Ones that came as 8 bits are given as they
    /// came: the same memory.
    pub fn made(&self) -> &Arc<Vec<Plane>> {
        match &self.0 {
            Kept::Here(p) => p,
            Kept::Asked(f) => f
                .eight
                .get_or_init(|| Arc::new(f.sixteen.iter().map(Plane16::to_8bit).collect())),
            Kept::Later(f) => f.eight.get_or_init(|| f.read()),
        }
    }

    /// Whether they are there without any work.
    pub fn is_made(&self) -> bool {
        match &self.0 {
            Kept::Here(_) => true,
            Kept::Asked(f) => f.eight.get().is_some(),
            Kept::Later(f) => f.eight.get().is_some(),
        }
    }

    /// How many there are: none for sound alone. Makes nothing.
    pub fn len(&self) -> usize {
        match &self.0 {
            Kept::Here(p) => p.len(),
            Kept::Asked(f) => f.sixteen.len(),
            Kept::Later(f) => f.sizes.len(),
        }
    }

    /// No planes: no picture. Makes nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the picture's samples are in this memory, as 8 bits or as the 16 these are
    /// made from, or can be read into it still. `false` for planes that have their sizes only (the picture is on the GPU)
    /// and for no planes. Makes nothing.
    pub fn has_samples(&self) -> bool {
        match &self.0 {
            Kept::Here(p) => p.first().is_some_and(|p| !p.data.is_empty()),
            Kept::Asked(f) => f.sixteen.first().is_some_and(|p| !p.data.is_empty()),
            Kept::Later(f) => match f.eight.get() {
                Some(p) => p.first().is_some_and(|p| !p.data.is_empty()),
                None => f.from.there(),
            },
        }
    }

    /// Each plane's width and height in samples. Makes nothing.
    pub fn sizes(&self) -> Vec<(usize, usize)> {
        match &self.0 {
            Kept::Here(p) => p.iter().map(|p| (p.width, p.height)).collect(),
            Kept::Asked(f) => f.sixteen.iter().map(|p| (p.width, p.height)).collect(),
            Kept::Later(f) => f.sizes.clone(),
        }
    }
}

impl std::ops::Deref for Planes8 {
    type Target = Arc<Vec<Plane>>;
    fn deref(&self) -> &Arc<Vec<Plane>> {
        self.made()
    }
}

impl From<Arc<Vec<Plane>>> for Planes8 {
    fn from(planes: Arc<Vec<Plane>>) -> Self {
        Planes8(Kept::Here(planes))
    }
}

impl From<Vec<Plane>> for Planes8 {
    fn from(planes: Vec<Plane>) -> Self {
        Arc::new(planes).into()
    }
}

/// None.
impl Default for Planes8 {
    fn default() -> Self {
        Vec::<Plane>::new().into()
    }
}

/// Their sizes, not their samples.
impl std::fmt::Debug for Planes8 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Planes8")
            .field("sizes", &self.sizes())
            .field("samples", &self.has_samples())
            .field("made", &self.is_made())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{AlphaMode, Matrix, Primaries, Transfer};

    const LAYOUTS: [Fourcc; 5] = [
        Fourcc::Shq0,
        Fourcc::Shq2,
        Fourcc::Shq4,
        Fourcc::Shq7,
        Fourcc::Shq9,
    ];

    /// Plane sizes, odd ones too, and the bytes at both depths.
    #[test]
    fn sizes_and_bytes_by_layout_and_depth() {
        let d = PictureDesc::eight(Fourcc::Shq2, 1920, 1080);
        assert_eq!(d.plane_sizes(), [(1920, 1080), (960, 1080), (960, 1080)]);
        assert_eq!(d.bytes(), 1920 * 1080 * 2);
        let d = PictureDesc::sixteen(Fourcc::Shq2, 1920, 1080, 10);
        assert_eq!(d.plane_sizes(), [(1920, 1080), (960, 1080), (960, 1080)]);
        assert_eq!(d.bytes(), 1920 * 1080 * 4);
        let d = PictureDesc::eight(Fourcc::Shq0, 5, 3);
        assert_eq!(d.plane_sizes(), [(5, 3), (3, 2), (3, 2)]);
        assert_eq!(d.bytes(), 27);
        let d = PictureDesc::eight(Fourcc::Shq7, 4, 2);
        assert_eq!(d.plane_sizes(), [(4, 2), (2, 2), (2, 2), (4, 2)]);
        assert_eq!((Depth::Eight.bytes(), Depth::Sixteen.bytes()), (1, 2));
        assert_eq!(Depth::default(), Depth::Eight);
    }

    /// A scaled copy keeps everything but the size; the bits stay within what samples hold.
    #[test]
    fn another_size_keeps_the_rest() {
        let color = ColorConfig {
            transfer: Transfer::Pq,
            ..Default::default()
        };
        let d = PictureDesc::sixteen(Fourcc::Shq0, 64, 32, 12).with_color(color);
        let s = d.sized(16, 8);
        assert_eq!((s.width, s.height), (16, 8));
        assert_eq!(s.sized(64, 32), d);
        assert_ne!(s, d);
        assert_eq!(
            PictureDesc::sixteen(Fourcc::Shq2, 2, 2, 0).bits,
            8,
            "never less than a byte's"
        );
        assert_eq!(PictureDesc::sixteen(Fourcc::Shq2, 2, 2, 99).bits, 16);
    }

    /// The layout read off a picture's planes is the one they were made for.
    #[test]
    fn a_layout_is_read_off_its_planes() {
        for l in LAYOUTS {
            for (w, h) in [(1920, 1080), (5, 3), (2, 2)] {
                let d = PictureDesc::eight(l, w, h);
                assert_eq!(PictureDesc::of_planes(&d.plane_sizes()), d, "{w}x{h}");
            }
        }
        // One plane of RGBA, and nothing at all.
        let d = PictureDesc::of_planes(&[(64, 4)]);
        assert_eq!((d.layout, d.width, d.height), (Fourcc::Shq4, 64, 4));
        assert_eq!(PictureDesc::of_planes(&[]).width, 0);
    }

    /// Without a word about colour a picture is BT.709 SDR in limited range, which the
    /// network's default words say as well.
    #[test]
    fn the_usual_colours_by_default() {
        let d = PictureDesc::eight(Fourcc::Shq2, 16, 16);
        assert_eq!(d.color, ColorConfig::default());
        assert!(crate::color::is_bt709(&d.color));
        assert_eq!(d.color_info(), ColorInfo::default());
        assert_eq!(ColorInfo::default().to_config(), ColorConfig::default());
    }

    /// Every matrix, range, transfer, primaries and alpha comes back from the words said for
    /// it, and the bits go with them.
    #[test]
    fn colours_there_and_back() {
        for matrix in [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020] {
            for transfer in [Transfer::Sdr, Transfer::Pq, Transfer::Hlg] {
                for primaries in [Primaries::Bt709, Primaries::Bt2020] {
                    for limited in [true, false] {
                        for wire_alpha in [AlphaMode::Straight, AlphaMode::Premultiplied] {
                            let color = ColorConfig {
                                matrix,
                                limited,
                                wire_alpha,
                                transfer,
                                primaries,
                                ..Default::default()
                            };
                            let info = PictureDesc::sixteen(Fourcc::Shq2, 8, 8, 10)
                                .with_color(color)
                                .color_info();
                            assert_eq!(info.bits, 10);
                            assert_eq!(info.to_config(), color);
                        }
                    }
                }
            }
        }
    }

    fn eight_bit() -> Arc<Vec<Plane>> {
        Arc::new(vec![Plane {
            width: 2,
            height: 1,
            data: vec![16, 235],
        }])
    }

    /// Planes that came in 8 bits are handed on as they came: the same memory, in a clone too.
    #[test]
    fn eight_bit_planes_are_the_ones_given() {
        let given = eight_bit();
        let p = Planes8::from(given.clone());
        assert!(p.is_made() && p.has_samples());
        assert!(Arc::ptr_eq(p.made(), &given));
        assert!(Arc::ptr_eq(p.clone().made(), &given));
        assert_eq!(p[0].data, [16, 235]);
    }

    /// From 16 bits: sizes and presence are known without them, they are made when asked
    /// for, rounded, once for every clone.
    #[test]
    fn eight_bits_are_made_once_when_asked_for() {
        let p = Planes8::from_sixteen(Arc::new(vec![Plane16 {
            width: 3,
            height: 1,
            data: vec![16 << 8, (100 << 8) + 128, 0xffff],
        }]));
        let other = p.clone();
        assert_eq!((p.len(), p.sizes()), (1, vec![(3, 1)]));
        assert!(!p.is_empty() && p.has_samples());
        assert!(!format!("{p:?}").is_empty());
        assert!(!p.is_made() && !other.is_made(), "nobody asked yet");
        assert_eq!(p[0].data, [16, 101, 255]);
        assert!(other.is_made());
        assert!(Arc::ptr_eq(p.made(), other.made()));
    }

    /// Samples somewhere else, for the tests: how often they were read and given up, and
    /// whether they are there.
    #[derive(Default)]
    struct Elsewhere {
        reads: std::sync::atomic::AtomicUsize,
        gone: std::sync::atomic::AtomicBool,
    }

    impl SamplesLater for Elsewhere {
        fn read(&self, planes: &mut [&mut [u8]]) -> bool {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            for (p, v) in planes.iter_mut().zip([60, 90, 200]) {
                p.fill(v);
            }
            self.there()
        }
        fn there(&self) -> bool {
            !self.gone.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn done(&self) {
            self.gone.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Samples that are elsewhere: sizes and presence are known without reading them; they are
    /// read once for every clone, and are here from then on, their place given up.
    #[test]
    fn samples_elsewhere_are_read_once_when_asked_for() {
        use std::sync::atomic::Ordering::Relaxed;
        let from = Arc::new(Elsewhere::default());
        let sizes = vec![(4, 2), (2, 2), (2, 2)];
        let p = Planes8::later(sizes.clone(), from.clone(), false);
        let other = p.clone();
        assert_eq!((p.len(), p.sizes()), (3, sizes));
        assert!(p.has_samples() && p.is_later() && !p.taken_back());
        assert!(!p.is_made() && p.straight().is_none());
        assert!(!p.for_tap().has_samples(), "a tap reads none of them");
        assert_eq!(from.reads.load(Relaxed), 0, "nobody asked yet");
        assert!(p.bring());
        assert_eq!((p[0].data.len(), p[0].data[0], p[2].data[3]), (8, 60, 200));
        assert!(Arc::ptr_eq(p.made(), other.made()));
        assert_eq!(from.reads.load(Relaxed), 1);
        assert!(!from.there() && other.has_samples() && !other.taken_back());
    }

    /// Samples taken back before they were read: the picture has its sizes only, and says so,
    /// without panicking whoever takes its planes.
    #[test]
    fn samples_taken_back_are_missing() {
        let from = Arc::new(Elsewhere::default());
        let p = Planes8::later(vec![(4, 2)], from.clone(), true);
        assert!(p.straight().is_some());
        from.done();
        assert!(p.taken_back() && !p.has_samples() && !p.bring());
        assert_eq!((p.sizes(), p[0].data.len()), (vec![(4, 2)], 0));
        assert!(p.straight().is_none() && p.taken_back());
    }

    /// Sizes without samples (a picture on the GPU), and no planes (sound alone).
    #[test]
    fn planes_without_samples() {
        let p = Planes8::from(sizes_only(&[(4, 2)]));
        assert!(!p.has_samples() && !p.is_empty());
        assert_eq!(p.sizes(), [(4, 2)]);
        let none = Planes8::default();
        assert!(none.is_empty() && !none.has_samples() && none.is_made());
    }
}
