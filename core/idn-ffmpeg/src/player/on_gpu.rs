//! A file's pictures kept on the application's GPU (§E.27): which ones may stay there, their
//! way from the decoder, and out at their time, those above 8 bits in 16 bits a sample.

use super::*;
use crate::va_gpu::VaToGpu;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture, ReadBuffers, device_key};
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::Plane16;

/// Whether both are the same device.
fn same_gpu(a: &GpuHandIn, b: &GpuHandIn) -> bool {
    device_key(&a.device) == device_key(&b.device)
}

/// Why the pictures the GPU decodes are downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Down {
    /// This takes them in memory.
    Taken(&'static str),
    /// They need work that is done in memory.
    Work(&'static str),
}

impl std::fmt::Display for Down {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Down::Taken(by) => write!(f, "{by} takes them here"),
            Down::Work(what) => f.write_str(what),
        }
    }
}

/// What a picture turned by `rotation` degrees, in full range or not, needs done to it in
/// memory: on the GPU its samples are only laid out, and receivers take them as upright and
/// limited range.
fn work_here(rotation: u16, full_range: bool) -> Result<(), Down> {
    if !rotation.is_multiple_of(360) {
        return Err(Down::Work("they are to be turned"));
    }
    if full_range {
        return Err(Down::Work("they are full range"));
    }
    Ok(())
}

/// The way of decoded pictures onto the application's GPU.
pub(super) struct ToGpu {
    hand: GpuHandIn,
    /// `Err`: this GPU can't take this file's; not tried again on it.
    conv: Result<VaToGpu, ()>,
}

/// A picture kept on the GPU, for its time.
pub(super) struct Kept {
    /// Its planes have their sizes, no samples.
    pub(super) frame: PlanarFrame,
    pub(super) pic: GpuPicture,
    /// The GPU it is on: the application may have given another since.
    pub(super) hand: GpuHandIn,
}

impl Play {
    /// Whether `frame` (the GPU decoder's) may stay on the GPU: everything that takes the
    /// output's pictures takes them there, and it needs no work here.
    pub(super) fn may_stay(&self, frame: &Frame) -> Result<(), Down> {
        self.out.gpu_only_why().map_err(Down::Taken)?;
        let f = frame.as_ref();
        let mut rotation = 0;
        if let Some(s) = self.vstream.as_ref() {
            rotation = s.rotation;
            f.default_range(s.color_range);
        }
        work_here(rotation, f.full_range())
    }

    /// `frame` (a VA-API surface) converted on the application's GPU, and that GPU: in 16 bits
    /// a sample when it goes out in 10 bits, else in 8 (one above them rounded there). `None`
    /// without a GPU, or where it can't be (said once, then downloaded as before).
    pub(super) fn on_gpu(&mut self, frame: &Frame) -> Option<(GpuPicture, GpuHandIn)> {
        let hand = self.ctl.gpu.lock_ok().clone()?;
        if self.va.as_ref().is_none_or(|v| !same_gpu(&v.hand, &hand)) {
            let conv = VaToGpu::new(&hand).map_err(|e| {
                idn_open_protocol::log::log(&format!("player: {e}; pictures downloaded"));
            });
            self.va = Some(ToGpu {
                hand: hand.clone(),
                conv,
            });
        }
        let va = self.va.as_mut()?;
        let conv = va.conv.as_mut().ok()?;
        let most = match sent_bits(frame.description().format, self.cfg.ten_bit) {
            8 => Depth::Eight,
            _ => Depth::Sixteen,
        };
        let pic = match conv.picture_at(frame, most) {
            Ok(p) => p,
            Err(e) => {
                idn_open_protocol::log::log(&format!("player: {e}; pictures downloaded"));
                va.conv = Err(());
                return None;
            }
        };
        // The output rounds 16 bits on its own GPU for what takes 8, so it needs one, this
        // one. (Given only now: an output given a GPU gets a SpeedHQ encoder there, which an
        // 8-bit file's never uses.)
        if pic.desc.depth == Depth::Sixteen
            && self.out.gpu().is_none_or(|has| !same_gpu(&has, &hand))
        {
            self.out.use_gpu(Some(hand.clone()));
        }
        Some((pic, hand))
    }
}

impl Kept {
    /// Handed to `out`, whose GPU the application now says is `now`: as it is while everything
    /// still takes the pictures on the GPU it is on, else with its samples, read back once.
    pub(super) fn send(self, out: &Output, now: Option<&GpuHandIn>) -> io::Result<()> {
        let Kept {
            mut frame,
            pic,
            hand,
        } = self;
        let deep = pic.desc.depth == Depth::Sixteen;
        // (An output on another GPU can't round the picture. One with none refuses it.)
        let elsewhere = deep && out.gpu().is_some_and(|has| !same_gpu(&has, &hand));
        if out.gpu_only() && now.is_some_and(|n| same_gpu(n, &hand)) && !elsewhere {
            // Refused, its samples go instead, without its compressed form (not copied for
            // that: no receiver is there to take it).
            let coded = frame.coded.take();
            let again = frame.clone();
            frame.coded = coded;
            match out.send_planes_gpu_only(frame, pic.clone()) {
                Err(idn_open_protocol::api::SendError::BadFrame(_)) => frame = again,
                r => return on_time::sent(r),
            }
        }
        let read = |e: io::Error| io::Error::other(format!("reading it back: {e}"));
        let kept = ReadBuffers::default();
        let made = if deep {
            let samples = pic.read_planes16_kept(&hand, &kept).map_err(read)?;
            let planes = frame.planes.iter().zip(samples);
            let planes = planes.map(|(p, data)| Plane16 {
                width: p.width,
                height: p.height,
                data,
            });
            let precise = Some(Arc::new(planes.collect()));
            Sent { frame, precise }
        } else {
            let planes = crate::gpu_planes::read_back(&frame.planes, &pic, &hand, &kept);
            frame.planes = Arc::new(planes.map_err(read)?);
            frame.into()
        };
        on_time::sent(made.go(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::api::{PublisherConfig, TappedFrame};
    use idn_open_protocol::gpu::{open_device, slot_layout};
    use idn_open_protocol::picture::{PictureDesc, sizes_only};

    /// Upright pictures in limited range stay on the GPU; the others say what is done to them.
    #[test]
    fn turned_and_full_range_pictures_are_worked_on_in_memory() {
        assert_eq!(work_here(0, false), Ok(()));
        for (rotation, full) in [(90, false), (180, true), (270, false), (0, true)] {
            let why = work_here(rotation, full).unwrap_err();
            let turned = why == Down::Work("they are to be turned");
            assert_eq!(turned, rotation != 0, "{rotation} {full}");
        }
        assert_eq!(
            Down::Taken("multicast").to_string(),
            "multicast takes them here"
        );
    }

    const SIZE: (usize, usize) = (70, 34);

    /// Sample `i` of plane `k`: a 10-bit value, in the high bits.
    fn value(k: usize, i: usize) -> u16 {
        (((i * 7 + k * 131) % 877 + 64) as u16) << 6
    }

    /// A 4:2:0 picture of `depth` on `hand`'s GPU, as the decoder's come.
    fn kept(hand: &GpuHandIn, depth: Depth) -> Kept {
        let (w, h) = SIZE;
        let desc = match depth {
            Depth::Eight => PictureDesc::eight(Fourcc::Shq0, w as u32, h as u32),
            Depth::Sixteen => PictureDesc::sixteen(Fourcc::Shq0, w as u32, h as u32, 10),
        };
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), depth);
        let mut data = vec![0u8; bytes as usize];
        for (k, p) in planes.iter().enumerate() {
            let pw = p.width as usize;
            for i in 0..pw * p.height as usize {
                let row = p.offset as usize + i / pw * p.row_bytes as usize;
                let v = value(k, i);
                match depth {
                    Depth::Eight => data[row + i % pw] = (v >> 8) as u8,
                    Depth::Sixteen => {
                        data[row + 2 * (i % pw)..][..2].copy_from_slice(&v.to_le_bytes())
                    }
                }
            }
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        Kept {
            frame: PlanarFrame {
                layout: Fourcc::Shq0,
                width: w,
                height: h,
                planes: Arc::new(sizes_only(&Fourcc::Shq0.plane_sizes(w, h))),
                ..Default::default()
            },
            pic: GpuPicture::new(Arc::new(buffer), planes, desc),
            hand: hand.clone(),
        }
    }

    /// A kept picture goes out on the GPU while that is where it is taken and the output can
    /// round it there; an output that refuses it, or something that takes samples, gets those
    /// same samples from memory, 16 bits as 16. An 8-bit picture needs nothing of the output.
    #[test]
    fn a_kept_picture_goes_out_there_or_with_its_samples() {
        let Some(hand) = open_device("player test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
            ..Default::default()
        })
        .unwrap();
        // (What is kept, the output has the GPU, the application still gives it, something
        // takes samples; whether it stays on the GPU.)
        for (depth, given, now, samples, stays) in [
            (Depth::Sixteen, true, true, false, true),
            (Depth::Sixteen, false, true, false, false),
            (Depth::Sixteen, true, false, false, false),
            (Depth::Sixteen, true, true, true, false),
            (Depth::Eight, false, true, false, true),
            (Depth::Eight, false, false, false, false),
            (Depth::Eight, false, true, true, false),
        ] {
            let what = format!("{depth:?} {given} {now} {samples}");
            let out = Output::new(&publisher, OutputConfig::new("Kept")).unwrap();
            if given {
                out.use_gpu(Some(hand.clone()));
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let _there = out.tap_gpu_precise_while(
                || true,
                move |f: &TappedFrame| {
                    let _ = tx.send((f.gpu.clone(), f.precise.clone(), f.planes.clone()));
                },
            );
            let _here = samples.then(|| out.tap(|_: &TappedFrame| {}));
            kept(&hand, depth).send(&out, now.then_some(&hand)).unwrap();
            let (gpu, precise, planes) = rx.recv_timeout(Duration::from_secs(10)).expect(&what);
            assert_eq!(gpu.is_some(), stays, "{what}");
            assert_eq!(planes.has_samples(), !stays, "{what}");
            let got: Vec<Vec<u16>> = match (&gpu, &precise) {
                (Some(g), _) => {
                    assert_eq!(g.desc.depth, depth, "{what}");
                    g.read_planes16_kept(&hand, &ReadBuffers::default())
                        .unwrap()
                }
                (None, Some(p)) => p.iter().map(|p| p.data.clone()).collect(),
                (None, None) => {
                    assert_eq!(depth, Depth::Eight, "{what}: rounded for nobody");
                    let up = |v: &u8| u16::from(*v) << 8;
                    let up = |d: &[u8]| d.iter().map(up).collect::<Vec<u16>>();
                    planes.iter().map(|p| up(&p.data)).collect()
                }
            };
            for (k, plane) in got.iter().enumerate() {
                let want = (0..plane.len()).map(|i| match depth {
                    Depth::Eight => value(k, i) & 0xff00,
                    Depth::Sixteen => value(k, i),
                });
                assert!(plane.iter().copied().eq(want), "{what}: plane {k}");
            }
        }
    }
}
