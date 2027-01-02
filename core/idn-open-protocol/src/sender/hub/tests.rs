use super::deep::{PLAIN_AFTER, planes16};
use super::*;
use crate::codec::{Codec, CodecOutput, Encoded, EncoderConfig, EncoderFactory, VideoEncoder};
use crate::color::{ColorConfig, Matrix, Primaries, Transfer};
use crate::picture::Depth;
use crate::shq::Plane16;

/// What was asked of the stand-in encoders.
#[derive(Default)]
struct Asked {
    opened: Vec<EncoderConfig>,
    eight: Vec<Vec<Plane>>,
    sixteen: Vec<Vec<Plane16>>,
    /// Of each picture of 8 bits, whether a keyframe was forced.
    forced: Vec<bool>,
}

/// Encoders of every codec that note what they are given.
#[derive(Default)]
struct Notes {
    asked: Arc<Mutex<Asked>>,
    /// Opening one for 16 bits fails.
    no_ten: bool,
    /// Those for 16 bits open and then fail on every picture.
    ten_fails: bool,
}

struct Noting {
    asked: Arc<Mutex<Asked>>,
    ten_fails: bool,
}

impl EncoderFactory for Notes {
    fn codecs(&self) -> Vec<Codec> {
        vec![Codec::H264, Codec::Hevc, Codec::Av1]
    }
    fn open(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        self.asked.lock_ok().opened.push(cfg.clone());
        if self.no_ten && cfg.depth == Depth::Sixteen {
            return Err(io::Error::other("no 10 bits"));
        }
        Ok(Box::new(Noting {
            asked: self.asked.clone(),
            ten_fails: self.ten_fails,
        }))
    }
    fn encodes_ten_bits(&self, _: Codec) -> bool {
        true
    }
}

fn unit(pts: i64) -> Vec<Encoded> {
    vec![Encoded {
        data: vec![1],
        keyframe: true,
        extra: Vec::new(),
        pts: Some(pts),
    }]
}

impl VideoEncoder for Noting {
    fn encode(
        &mut self,
        planes: &[Plane],
        _: Fourcc,
        pts: i64,
        force: bool,
    ) -> io::Result<Vec<Encoded>> {
        let mut asked = self.asked.lock_ok();
        asked.eight.push(planes.to_vec());
        asked.forced.push(force);
        Ok(unit(pts))
    }
    fn encode16(&mut self, planes: &[Plane16], pts: i64, _: bool) -> io::Result<Vec<Encoded>> {
        if self.ten_fails {
            return Err(io::Error::other("no"));
        }
        self.asked.lock_ok().sixteen.push(planes.to_vec());
        Ok(unit(pts))
    }
}

fn hub(encoder: Notes) -> Arc<CodecHub> {
    let offered = encoder.codecs();
    Arc::new(CodecHub {
        out: CodecOutput::new(Arc::new(encoder)),
        offered,
        cpu: Vec::new(),
        slots: Mutex::default(),
        coded: Mutex::default(),
        plain: Default::default(),
        deep: Default::default(),
        scaled: EncodeCache::default().scaled.planes.clone(),
        passed: Default::default(),
        encoded: Default::default(),
        #[cfg(feature = "gpu")]
        gpu: Mutex::default(),
    })
}

/// An encoder's thread (not started) for receivers of HEVC in `depth`, at `size`.
fn encoding(hub: &Arc<CodecHub>, depth: Depth, size: Option<(u32, u32)>) -> Encoding {
    let slot = EncSlot {
        key: EncKey {
            codec: Codec::Hevc,
            size,
            low: false,
            every: None,
            only: false,
            depth,
        },
        input: Arc::default(),
        subscribers: Mutex::default(),
        keyframe: AtomicBool::new(true),
        passing: AtomicBool::new(false),
        #[cfg(feature = "gpu")]
        gpu: Default::default(),
    };
    Encoding::new(hub.clone(), Arc::new(slot))
}

const SIZE: (usize, usize) = (64, 36);

/// A 4:2:2 picture of 16-bit samples that aren't all whole 8-bit ones.
fn deep_planes() -> Vec<Plane16> {
    let (w, h) = SIZE;
    [(w, 0x4000u16), (w / 2, 0x7000), (w / 2, 0x9000)]
        .into_iter()
        .map(|(width, from)| Plane16 {
            width,
            height: h,
            data: (0..width * h)
                .map(|i| from + (37 * i % 4096) as u16)
                .collect(),
        })
        .collect()
}

fn picture(deep: bool, color: ColorConfig) -> Arc<MediaFrame> {
    let sixteen = Arc::new(deep_planes());
    Arc::new(MediaFrame {
        width: SIZE.0,
        height: SIZE.1,
        planes: if deep {
            crate::picture::Planes8::from_sixteen(sixteen.clone())
        } else {
            sixteen
                .iter()
                .map(Plane16::to_8bit)
                .collect::<Vec<_>>()
                .into()
        },
        precise: deep.then_some(sixteen),
        color: Some(color),
        ..Default::default()
    })
}

fn pq() -> ColorConfig {
    ColorConfig {
        matrix: Matrix::Bt2020,
        primaries: Primaries::Bt2020,
        transfer: Transfer::Pq,
        ..Default::default()
    }
}

/// An 8-bit picture reaches an 8-bit encoder as it is, sample for sample, one encoder opened
/// for all of them, as before there were deeper ones; at a smaller size, as the output's
/// other receivers get it.
#[test]
fn eight_bit_pictures_are_encoded_as_they_are() {
    let notes = Notes::default();
    let asked = notes.asked.clone();
    let hub = hub(notes);
    let mut e = encoding(&hub, Depth::Eight, None);
    let f = picture(false, ColorConfig::default());
    for _ in 0..3 {
        hub.push(&f);
        e.frame(f.clone());
    }
    assert!(!hub.deep.now());
    let mut small = encoding(&hub, Depth::Eight, Some((32, 18)));
    small.frame(f.clone());
    let a = asked.lock_ok();
    assert_eq!(a.opened.len(), 2);
    assert_eq!(a.opened[0].depth, Depth::Eight);
    assert_eq!(a.opened[0].color, ColorConfig::default());
    assert!(a.sixteen.is_empty());
    assert_eq!(a.eight.len(), 4);
    assert!(a.eight[..3].iter().all(|p| p == &**f.planes.made()));
    assert_eq!(a.eight[3], scaled(&f, 32, 18));
}

/// Samples that were there as the picture was sent and are taken back as they are read.
struct TakenBack;

impl crate::picture::SamplesLater for TakenBack {
    fn read(&self, _: &mut [&mut [u8]]) -> bool {
        false
    }
    fn there(&self) -> bool {
        true
    }
    fn done(&self) {}
}

/// A receiver has just joined, and the picture that was to be its keyframe is taken back
/// before the encoder gets it: the next one is a keyframe, and only that one.
#[test]
fn a_keyframe_asked_for_outlasts_a_picture_taken_back() {
    let notes = Notes::default();
    let asked = notes.asked.clone();
    let hub = hub(notes);
    let mut e = encoding(&hub, Depth::Eight, None);
    let f = picture(false, ColorConfig::default());
    let gone = Arc::new(MediaFrame {
        width: SIZE.0,
        height: SIZE.1,
        planes: crate::picture::Planes8::later(f.planes.sizes(), Arc::new(TakenBack), false),
        color: Some(ColorConfig::default()),
        ..Default::default()
    });
    e.frame(gone.clone());
    assert!(asked.lock_ok().forced.is_empty(), "nothing to encode");
    e.frame(f.clone());
    e.frame(f.clone());
    assert_eq!(asked.lock_ok().forced, [true, false]);
    // So it is for one that joins the running encoder, once requests aren't merged any more.
    e.last_forced = None;
    e.slot.keyframe.store(true, Ordering::Relaxed);
    e.frame(gone);
    e.frame(f.clone());
    e.frame(f);
    assert_eq!(asked.lock_ok().forced, [true, false, true, false]);
    assert_eq!(asked.lock_ok().opened.len(), 1);
}

/// The source's own compressed pictures go on as they are only while none is missing: after
/// one that the encoder's thread never got, the next are encoded, from a keyframe, until the
/// source's next keyframe.
#[test]
fn the_sources_own_pictures_stop_at_a_missing_one() {
    let notes = Notes::default();
    let asked = notes.asked.clone();
    let hub = hub(notes);
    let mut e = encoding(&hub, Depth::Eight, None);
    let plain = picture(false, ColorConfig::default());
    // Picture `id` comes, compressed too; whether it gets to the thread. Gives how many were
    // passed on so far, and whether they are being passed on.
    let mut comes = |id: u64, keyframe: bool, arrives: bool| {
        hub.keep_coded(
            id,
            crate::codec::CodedPicture {
                codec: Codec::Hevc,
                keyframe,
                data: vec![2],
                extra: Vec::new(),
            },
        );
        if arrives {
            e.frame(Arc::new(MediaFrame {
                width: SIZE.0,
                height: SIZE.1,
                planes: plain.planes.clone(),
                color: plain.color,
                content_id: Some(id),
                ..Default::default()
            }));
        }
        (
            hub.passed.load(Ordering::Relaxed),
            e.slot.passing.load(Ordering::Relaxed),
        )
    };
    assert_eq!(comes(1, true, true), (1, true));
    assert_eq!(comes(2, false, true), (2, true));
    comes(3, false, false);
    assert_eq!(comes(4, false, true), (2, false));
    assert_eq!(comes(5, false, true), (2, false));
    assert_eq!(asked.lock_ok().forced, [true, false]);
    // A missing one before a keyframe does no harm.
    comes(6, false, false);
    assert_eq!(comes(7, true, true), (3, true));
    assert_eq!(comes(8, false, true), (4, true));
    comes(9, false, false);
    assert_eq!(comes(10, true, true), (5, true));
    assert_eq!(asked.lock_ok().forced.len(), 2);
}

/// A picture above 8 bits goes to an encoder of 10-bit video with all its bits, in its own
/// colours, at the size asked for; an 8-bit one between them in 16 bits, the same picture.
#[test]
fn a_ten_bit_encoder_gets_every_bit() {
    let notes = Notes::default();
    let asked = notes.asked.clone();
    let hub = hub(notes);
    let mut e = encoding(&hub, Depth::Sixteen, None);
    let deep = picture(true, pq());
    e.frame(deep.clone());
    assert!(!deep.planes.is_made(), "no 8-bit planes made for it");
    let plain = picture(false, pq());
    e.frame(plain.clone());
    let mut small = encoding(&hub, Depth::Sixteen, Some((32, 18)));
    small.frame(deep);
    let a = asked.lock_ok();
    assert_eq!(a.opened.len(), 2);
    assert_eq!(a.opened[0].depth, Depth::Sixteen);
    assert_eq!(a.opened[0].color, pq());
    assert!(a.eight.is_empty());
    assert_eq!(a.sixteen[0], deep_planes());
    let back: Vec<Plane> = a.sixteen[1].iter().map(Plane16::to_8bit).collect();
    assert_eq!(&back, &**plain.planes.made());
    let sizes: Vec<_> = a.sixteen[2].iter().map(|p| (p.width, p.height)).collect();
    assert_eq!(sizes, [(32, 18), (16, 18), (16, 18)]);
}

/// Where no encoder opens for 10 bits its receivers get 8, from the same picture; where one
/// opens and fails each time, after a few tries.
#[test]
fn ten_bits_give_way_to_eight() {
    let notes = Notes {
        no_ten: true,
        ..Default::default()
    };
    let asked = notes.asked.clone();
    let hub_ = hub(notes);
    let mut e = encoding(&hub_, Depth::Sixteen, None);
    let f = picture(true, ColorConfig::default());
    for _ in 0..3 {
        e.frame(f.clone());
    }
    {
        let a = asked.lock_ok();
        let depths: Vec<_> = a.opened.iter().map(|c| c.depth).collect();
        assert_eq!(depths, [Depth::Sixteen, Depth::Eight]);
        assert_eq!(a.eight.len(), 3);
        assert_eq!(&a.eight[0], &**f.planes.made());
    }

    let notes = Notes {
        ten_fails: true,
        ..Default::default()
    };
    let asked = notes.asked.clone();
    let mut e = encoding(&hub(notes), Depth::Sixteen, None);
    for _ in 0..=TEN_BIT_ERRORS {
        e.failed_at = None; // (As five seconds on.)
        e.frame(f.clone());
    }
    let a = asked.lock_ok();
    assert_eq!(a.opened.len(), TEN_BIT_ERRORS as usize + 1);
    assert_eq!(a.opened.last().map(|c| c.depth), Some(Depth::Eight));
    assert_eq!(a.eight.len(), 1);
}

/// Pictures that change their colours get an encoder that says the new ones; what a screen's
/// white is, which video doesn't say, changes nothing.
#[test]
fn other_colours_are_another_encoder() {
    let notes = Notes::default();
    let asked = notes.asked.clone();
    let hub = hub(notes);
    let mut e = encoding(&hub, Depth::Eight, None);
    let brighter = ColorConfig {
        sdr_white_nits: 80.0,
        ..Default::default()
    };
    for c in [ColorConfig::default(), brighter, pq(), pq()] {
        e.frame(picture(false, c));
    }
    let colours: Vec<_> = asked.lock_ok().opened.iter().map(|c| c.color).collect();
    assert_eq!(colours, [ColorConfig::default(), pq()]);
}

/// The source is above 8 bits from its first such picture, and back at 8 after many without:
/// sound and a few plain ones between them change nothing. A receiver is then given what it
/// decodes, and joins an encoder of that depth only.
#[test]
fn receivers_follow_the_sources_depth() {
    let hub = hub(Notes::default());
    let wants = |codec_depth| Wants {
        codec_depth,
        ..Default::default()
    };
    let (ten, eight) = (wants(Depth::Sixteen), wants(Depth::Eight));
    let (deep, plain) = (
        picture(true, ColorConfig::default()),
        picture(false, ColorConfig::default()),
    );
    assert_eq!(hub.depth_for(&ten, Codec::Hevc), Depth::Eight);
    assert!(hub.passes_to(&eight));
    hub.push(&deep);
    for _ in 0..3 {
        (0..PLAIN_AFTER - 1).for_each(|_| hub.push(&plain));
        hub.push(&Arc::new(MediaFrame::default()));
        assert_eq!(hub.depth_for(&ten, Codec::Hevc), Depth::Sixteen);
        assert_eq!(hub.depth_for(&ten, Codec::H264), Depth::Eight);
        assert_eq!(hub.depth_for(&eight, Codec::Hevc), Depth::Eight);
        assert!(hub.passes_to(&ten) && !hub.passes_to(&eight));
        hub.push(&deep);
    }

    let e = encoding(&hub, Depth::Sixteen, None);
    e.slot.subscribers.lock_ok().push(Arc::default());
    hub.slots.lock_ok().push(e.slot.clone());
    let joins = |wn: &Wants| hub.running(None, false, None, |c| hub.depth_for(wn, c));
    assert_eq!(joins(&ten), [(Codec::Hevc, 1)]);
    assert!(joins(&eight).is_empty());

    (0..PLAIN_AFTER).for_each(|_| hub.push(&plain));
    assert_eq!(hub.depth_for(&ten, Codec::Hevc), Depth::Eight);
}

/// A 4:4:4 picture's colour is brought to 4:2:2 for an encoder that takes 16 bits.
#[test]
fn a_444_picture_is_given_as_422() {
    let plane = |v| Plane {
        width: 8,
        height: 4,
        data: vec![v; 32],
    };
    let f = MediaFrame {
        fourcc: Fourcc::Shq4,
        width: 8,
        height: 4,
        planes: vec![plane(100), plane(50), plane(200)].into(),
        ..Default::default()
    };
    let got = planes16(&f, (8, 4));
    let sizes: Vec<_> = got.iter().map(|p| (p.width, p.height, p.data[0])).collect();
    assert_eq!(sizes, [(8, 4, 100 << 8), (4, 4, 50 << 8), (4, 4, 200 << 8)]);
}
