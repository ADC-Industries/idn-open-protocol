//! Pictures reconstructed on the GPU and read back: the samples
//! `idn_open_protocol::shq::reconstruct` gives (bit for bit in f64; in f32 a sample one
//! step off now and then), for receivers whose consumer takes pictures in memory (OBS).
//! The inverse DCT was half a 2160p picture's decode on the CPU.

use crate::idct::{Precision, Recon, Upload, most_bytes};
use idn_common::sync::LockOk as _;
use idn_open_protocol::gpu::{Buffers, GpuHandIn, GpuPicture, GpuWork, map_read, slot_layout};
use idn_open_protocol::picture::{Depth, PictureDesc};
use idn_open_protocol::shq::{CoefPicture, Format, Picture, Plane};
use std::io;
use std::sync::{Arc, Mutex, OnceLock};

/// A GPU device, shared by every [`Reconstructor`] of the process.
pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// The adapter, for the log: `Radeon 680M (Vulkan)`.
    pub name: String,
    /// The reconstruction's arithmetic on this device (f64 where it has it, unless the
    /// environment asks for f32).
    pub precision: Precision,
    /// The device has f64 shaders.
    pub has_f64: bool,
    /// The first error the device reported (a lost device, an out-of-memory): wgpu's
    /// default handler panics.
    errors: Arc<Mutex<Option<String>>>,
}

impl Gpu {
    /// The process's GPU, opened on first use; `None` without a usable one (none, or only
    /// a software one). `IDN_GPU_IDCT=f32` asks for f32 arithmetic.
    pub fn shared() -> Option<Arc<Gpu>> {
        static GPU: OnceLock<io::Result<Arc<Gpu>>> = OnceLock::new();
        GPU.get_or_init(|| Gpu::open().map(Arc::new))
            .as_ref()
            .ok()
            .cloned()
    }

    /// Why there is no shared GPU, if there isn't.
    pub fn open() -> io::Result<Gpu> {
        let adapter =
            idn_open_protocol::gpu::adapter(&Default::default()).map_err(io::Error::other)?;
        let name = idn_open_protocol::gpu::adapter_name(&adapter);
        let features = adapter.features() & wgpu::Features::SHADER_F64;
        let hand = idn_open_protocol::gpu::open_on(
            &adapter,
            &wgpu::DeviceDescriptor {
                label: Some("idn-shq-gpu"),
                required_features: features,
                // The adapter's own limits (the defaults' 128 MiB a binding is less than an
                // 8K picture needs).
                required_limits: adapter.limits(),
                ..Default::default()
            },
        )
        .map_err(io::Error::other)?;
        let errors = idn_open_protocol::gpu::catch_errors(&hand.device);
        let (device, queue) = (hand.device, hand.queue);
        let precision = Precision::for_features(device.features());
        let has_f64 = device.features().contains(wgpu::Features::SHADER_F64);
        Ok(Gpu {
            device,
            queue,
            name,
            precision,
            has_f64,
            errors,
        })
    }

    /// Reconstruct on a wgpu device the host already owns, instead of opening one with
    /// [`shared`](Gpu::shared). Use this to keep a single wgpu device in the process — some
    /// Vulkan loaders race when a process stands up more than one. The host passes a clone
    /// of its `Device` and `Queue` (both are cheap, reference-counted handles). The
    /// arithmetic is chosen as for [`open`](Gpu::open) (f32 on a device without f64
    /// shaders).
    ///
    /// An adopted device keeps the host's own uncaptured-error handler (an opened one gets
    /// ours): a wgpu error reaches whatever the host installed, while
    /// [`Reconstructor::reconstruct`] still returns `Err` when a submission or read-back
    /// fails.
    pub fn adopt(device: wgpu::Device, queue: wgpu::Queue) -> Gpu {
        let precision = Precision::for_features(device.features());
        let has_f64 = device.features().contains(wgpu::Features::SHADER_F64);
        Gpu {
            device,
            queue,
            name: "host-provided device".into(),
            precision,
            has_f64,
            // Not populated: the host owns the device and its uncaptured-error handler
            // (unless it hands its errors on: `with_errors`).
            errors: Arc::new(Mutex::new(None)),
        }
    }

    /// An adopted device whose uncaptured errors its owner keeps in `errors`
    /// ([`idn_open_protocol::gpu::catch_errors`], or a handler of its own): one there fails
    /// the next picture, as on a device opened here, so the caller goes to the CPU.
    pub fn with_errors(mut self, errors: idn_open_protocol::gpu::ErrorSlot) -> Gpu {
        self.errors = errors;
        self
    }

    /// What tells this GPU and its driver apart from others, short (where the system says:
    /// else `gpu`).
    pub(crate) fn id(&self) -> String {
        idn_open_protocol::gpu::device_id(&self.device)
            .map_or_else(|| "gpu".to_owned(), |id| id.chars().take(16).collect())
    }

    /// The device and its queue, as the library's GPU work takes them.
    fn hand(&self) -> GpuHandIn {
        GpuHandIn {
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }

    /// An error the device reported since the last look: taken, so one picture's error
    /// isn't every later picture's, in every source, for good.
    fn check(&self) -> io::Result<()> {
        match self.errors.lock_ok().take() {
            Some(e) => Err(io::Error::other(format!("GPU: {e}"))),
            None => Ok(()),
        }
    }
}

/// One receiver's reconstruction: its pipeline and buffers on the shared [`Gpu`], reused
/// picture after picture (grown when a larger one comes).
pub struct Reconstructor {
    gpu: Arc<Gpu>,
    recon: Recon,
    /// The same for 16-bit samples, from the first picture asked for so.
    recon16: Option<Recon>,
    /// The picture's coefficients on their way up, and the buffer they go to.
    up: Upload,
    /// The samples and their mappable copy.
    buffers: Option<(wgpu::Buffer, wgpu::Buffer)>,
    /// Plane buffers handed back ([`Reconstructor::recycle`]), filled again: a fresh 16 MB
    /// a 2160p picture cost its page faults every time.
    spare: Vec<Vec<u8>>,
    /// Pictures kept on the GPU ([`Reconstructor::reconstruct_gpu`]), taken back once
    /// nothing holds them.
    kept: Buffers,
    /// The last of those, as the GPU's work.
    last: Option<GpuWork>,
}

/// The buffers of pictures kept on the GPU.
fn kept() -> Buffers {
    Buffers::new(
        "reconstructed (kept)",
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        4,
    )
}

impl Reconstructor {
    pub fn new(gpu: Arc<Gpu>) -> Self {
        let precision = gpu.precision;
        Reconstructor::with_precision(gpu, precision)
    }

    /// With the given arithmetic (f64 only where the device has it: else f32).
    pub fn with_precision(gpu: Arc<Gpu>, precision: Precision) -> Self {
        let precision = if gpu.has_f64 {
            precision
        } else {
            Precision::F32
        };
        let recon = Recon::new(&gpu.device, precision);
        Reconstructor {
            gpu,
            recon,
            recon16: None,
            up: Upload::default(),
            buffers: None,
            spare: Vec::new(),
            kept: kept(),
            last: None,
        }
    }

    /// Its buffers let go, the pipelines kept: after a failure, which one of them may be
    /// part of, for the next try to begin with new ones.
    pub(crate) fn let_go(&mut self) {
        self.up = Upload::default();
        self.buffers = None;
        self.spare = Vec::new();
        self.kept = kept();
        self.last = None;
    }

    /// Whether the GPU was done with the last picture left there
    /// ([`reconstruct_gpu`](Self::reconstruct_gpu)), looked at without waiting: asked when
    /// the next one comes, a GPU that keeps up is. `None`: there was none.
    pub(crate) fn last_done(&self) -> Option<bool> {
        self.last.as_ref().map(|w| w.done())
    }

    /// The picture's samples made and left on the GPU, laid out as a `gpu/1` slot is
    /// (rows on 256 bytes; 4:2:0 chroma as it is), for a receiver that draws there (the
    /// monitor, §E.27): nothing comes back to memory. The work is submitted, not waited
    /// for. An error means the GPU can't be relied on (reconstruct on the CPU).
    ///
    /// Asked for in 16 bits ([`CoefPicture::depth`]) the samples have them, with 3 fraction
    /// bits: those of [`Picture::precise`] (bit for bit in f64; in f32 one of those steps,
    /// an eighth of an 8-bit one, off now and then). The picture's `desc` says so, and how
    /// many bits the source meant. Its colours are the frame's: give them with
    /// [`GpuPicture::with_color`].
    pub fn reconstruct_gpu(&mut self, c: &Arc<CoefPicture>) -> io::Result<GpuPicture> {
        self.gpu.check()?;
        let sizes: Vec<(u32, u32)> = c
            .planes
            .iter()
            .take(4)
            .map(|p| (p.width as u32, p.height as u32))
            .collect();
        if sizes.is_empty() {
            return Err(io::Error::other("an empty picture"));
        }
        let (planes, bytes) = slot_layout(&sizes, c.depth);
        room(&self.gpu.device, bytes)?;
        let mut dst = [0u32; 4];
        for (d, p) in dst.iter_mut().zip(&planes) {
            *d = p.offset as u32;
        }
        self.up.clear();
        self.up.add(c.clone(), dst, None);
        let (words, mut jobs) = self.up.upload(&self.gpu.hand())?;
        for (j, p) in jobs.iter_mut().zip(&planes) {
            j.stride = p.row_bytes;
        }
        let device = &self.gpu.device;
        let precision = self.recon.precision;
        let recon = match c.depth {
            Depth::Eight => &self.recon,
            Depth::Sixteen => &*self
                .recon16
                .get_or_insert_with(|| Recon::with_depth(device, precision, Depth::Sixteen)),
        };
        let out = self.kept.get(device, bytes);
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("reconstruct (kept)"),
        });
        // Samples are ORed in, several to a word: from zero.
        enc.clear_buffer(&out, 0, None);
        recon.record(device, &mut enc, words, &out, &jobs);
        let sub = self.gpu.queue.submit([enc.finish()]);
        self.last = Some(GpuWork::new(&self.gpu.device, sub));
        // (The picture isn't held until the next one: its owner may use its memory again.)
        self.up.clear();
        // (Its colours are the frame's, which whoever has the frame knows.)
        Ok(match c.depth {
            Depth::Eight => GpuPicture::eight(out, planes),
            Depth::Sixteen => {
                let (w, h) = (c.width as u32, c.height as u32);
                let desc = PictureDesc::sixteen(c.fourcc, w, h, c.bits);
                GpuPicture::new(out, planes, desc)
            }
        })
    }

    /// A picture's planes back, once its samples are used, for the next one's.
    pub fn recycle(&mut self, p: Picture) {
        self.spare.extend(p.planes.into_iter().map(|pl| pl.data));
        self.spare.truncate(8);
    }

    pub fn gpu(&self) -> &Gpu {
        &self.gpu
    }

    /// The arithmetic this reconstructor uses.
    pub fn precision(&self) -> Precision {
        self.recon.precision
    }

    /// The picture's samples, as `shq::reconstruct` gives them, in 8 bits: `precise` stays
    /// `None` whatever [`CoefPicture::depth`] asks (`shq::reconstruct` makes those too, and
    /// [`reconstruct_gpu`](Self::reconstruct_gpu) a picture to read back in 16 bits). An
    /// error means the GPU can't be relied on: the caller reconstructs on the CPU from then
    /// on.
    pub fn reconstruct(&mut self, c: &Arc<CoefPicture>) -> io::Result<Picture> {
        // Planes one after another in the sample buffer, each from a 4-byte boundary (the
        // shader writes four samples a word).
        let mut dst = [0u32; 4];
        let mut at = 0u64;
        for (pl, p) in c.planes.iter().enumerate().take(4) {
            dst[pl] = at as u32;
            at += ((p.width * p.height) as u64).div_ceil(4) * 4;
        }
        if at == 0 {
            return Err(io::Error::other("an empty picture"));
        }
        // Over what one binding may be: this picture on the CPU, the GPU untouched (an 8K
        // picture's buffers went over the default 128 MiB, and the error that made turned
        // the GPU off for every source). The coefficients' own check is in the upload.
        let most = room(&self.gpu.device, at)?;
        self.up.clear();
        self.up.add(c.clone(), dst, None);
        // Packed straight into a mapped staging buffer (the words were packed into a list
        // of their own first, and copied from there: 13 MB more a 2160p picture).
        let (words, jobs) = self.up.upload(&self.gpu.hand())?;
        let (device, queue) = (&self.gpu.device, &self.gpu.queue);
        if self.buffers.as_ref().is_none_or(|(s, _)| s.size() < at) {
            use wgpu::BufferUsages as U;
            let mk = |label, usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    // (Room to grow, within the limit.)
                    size: (at * 5 / 4 / 4 * 4 + 4).min(most / 4 * 4),
                    usage,
                    mapped_at_creation: false,
                })
            };
            self.buffers = Some((
                mk("samples", U::STORAGE | U::COPY_SRC | U::COPY_DST),
                mk("read back", U::MAP_READ | U::COPY_DST),
            ));
        }
        let (samples, back) = self.buffers.as_ref().expect("made above");
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("reconstruct"),
        });
        // Samples are ORed in, four to a word: from zero.
        enc.clear_buffer(samples, 0, Some(at));
        self.recon.record(device, &mut enc, words, samples, &jobs);
        enc.copy_buffer_to_buffer(samples, 0, back, 0, at);
        let submission = queue.submit([enc.finish()]);
        // (The picture isn't held until the next one: its owner may use its memory again.)
        self.up.clear();
        map_read(device, back.slice(..at), submission)?;
        if let Err(e) = self.gpu.check() {
            // (Left mapped, the next picture's copy into it would fail too.)
            back.unmap();
            return Err(e);
        }
        let planes = {
            let data = back
                .slice(..at)
                .get_mapped_range()
                .map_err(|e| io::Error::other(format!("GPU: {e}")))?;
            let spare = &mut self.spare;
            c.planes
                .iter()
                .zip(dst)
                .map(|(p, d)| {
                    let src = &data[d as usize..d as usize + p.width * p.height];
                    // Mapped GPU memory the CPU doesn't cache (an APU's): streaming loads,
                    // as the switcher reads its program back; a plain copy was most of a
                    // 2160p picture's time. (A recycled buffer is the size already.)
                    let mut v = spare.pop().unwrap_or_default();
                    v.resize(src.len(), 0);
                    idn_open_protocol::mem::copy_uncached(&mut v, src);
                    Plane {
                        width: p.width,
                        height: p.height,
                        data: v,
                    }
                })
                .collect()
        };
        back.unmap();
        Ok(Picture {
            fourcc: c.fourcc,
            width: c.width,
            height: c.height,
            format: Format::New,
            quality: 0,
            short_dc: false,
            high_precision: c.bits > 8,
            planes,
            precise: None,
            coefficients: None,
        })
    }
}

/// The most bytes one buffer of a picture may hold on `device` ([`most_bytes`]), where
/// `bytes` of samples are within it. Else an error of its own kind, `FileTooLarge`: that
/// picture only, not the GPU failing.
fn room(device: &wgpu::Device, bytes: u64) -> io::Result<u64> {
    let most = most_bytes(device);
    if bytes > most {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "a picture too large for this GPU's buffers ({} MB)",
                bytes >> 20
            ),
        ));
    }
    Ok(most)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
    use idn_open_protocol::shq::{Fourcc, Limits, VideoParams, decode_coefficients, reconstruct};

    /// A grainy camera-like picture, coded: its coefficients.
    fn coefficients(w: usize, h: usize, fourcc: Fourcc) -> CoefPicture {
        let mut seed = 0x2545_f491u32;
        let mut noise = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed % 21) as i32 - 10
        };
        let mut plane = |pw: usize, ph: usize, base: i32| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph)
                .map(|i| {
                    let (x, y) = (i % pw, i / pw);
                    (base
                        + ((x / 37 + y / 23) % 6) as i32 * 20
                        + ((x as f32 / 9.0).sin() * 30.0) as i32
                        + noise())
                    .clamp(16, 235) as u8
                })
                .collect(),
        };
        // (4:2:0 for SHQ0: NDI 6.3 sends it above 1080p, spec §3.1; alpha for SHQ7.)
        let planes: Vec<Plane> = fourcc
            .plane_sizes(w, h)
            .into_iter()
            .zip([60, 100, 120, 128])
            .map(|((pw, ph), base)| plane(pw, ph, base))
            .collect();
        let payload = encode(
            &EncodeInput {
                fourcc,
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
            fourcc: fourcc.bytes(),
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        decode_coefficients(&vp, &payload, &Limits::default()).unwrap()
    }

    /// The samples read back equal the CPU's: in f64 exactly, in f32 at most a step off
    /// and rarely; odd sizes, 4:2:0 and alpha included. Skipped (saying so) without a GPU.
    /// A device handed in with `adopt` reconstructs the same samples as one `shared` opens
    /// — so a host can give the crate its own single device. Skipped without a GPU.
    #[test]
    fn an_adopted_device_matches_an_opened_one() {
        let Some(owned) = Gpu::shared() else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let adopted = Arc::new(Gpu::adopt(owned.device.clone(), owned.queue.clone()));
        assert_eq!(adopted.has_f64, owned.has_f64);
        assert_eq!(adopted.precision, owned.precision);
        let c = Arc::new(coefficients(96, 64, Fourcc::Shq2));
        let a = Reconstructor::new(owned).reconstruct(&c).unwrap();
        let b = Reconstructor::new(adopted).reconstruct(&c).unwrap();
        assert_eq!(a.planes.len(), b.planes.len());
        for (pa, pb) in a.planes.iter().zip(&b.planes) {
            assert_eq!(pa.data, pb.data, "adopted and opened devices must agree");
        }
    }

    /// Kept on the GPU in a slot's layout (rows on 256 bytes): the same samples as read
    /// back, picture after picture through the kept buffers.
    #[test]
    fn kept_on_the_gpu_as_read_back() {
        let Some(gpu) = Gpu::shared() else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let hand = idn_open_protocol::gpu::GpuHandIn {
            device: gpu.device.clone(),
            queue: gpu.queue.clone(),
        };
        let mut r = Reconstructor::new(gpu.clone());
        for (w, h, fourcc) in [
            (1920, 1080, Fourcc::Shq2),
            (723, 301, Fourcc::Shq7),
            (722, 302, Fourcc::Shq0),
            (1920, 1080, Fourcc::Shq2),
            (1920, 1080, Fourcc::Shq2),
        ] {
            let c = Arc::new(coefficients(w, h, fourcc));
            let want = r.reconstruct(&c).unwrap();
            let kept = r.reconstruct_gpu(&c).unwrap();
            assert!(kept.planes[0].row_bytes.is_multiple_of(256));
            let got = kept.read_planes(&hand).unwrap();
            assert_eq!(got.len(), want.planes.len());
            for (k, (g, p)) in got.iter().zip(&want.planes).enumerate() {
                assert_eq!(g, &p.data, "{w}x{h} {fourcc:?} plane {k}");
            }
        }
    }

    /// Asked for in 16 bits and kept on the GPU: the samples the CPU makes from the same
    /// coefficients (in f32 at most one of their steps off), the description saying what they
    /// are. An 8-bit picture between them is as ever.
    #[test]
    fn kept_on_the_gpu_in_16_bits() {
        let Some(gpu) = Gpu::shared() else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let hand = gpu.hand();
        let read = idn_open_protocol::gpu::ReadBuffers::default();
        let mut r = Reconstructor::new(gpu.clone());
        for (w, h, fourcc) in [
            (1920, 1080, Fourcc::Shq2),
            (723, 301, Fourcc::Shq7),
            (722, 302, Fourcc::Shq0),
        ] {
            let c = coefficients(w, h, fourcc);
            let eight = Arc::new(c.clone());
            let deep = Arc::new(CoefPicture {
                depth: Depth::Sixteen,
                bits: 10,
                ..c
            });
            let kept = r.reconstruct_gpu(&deep).unwrap();
            let desc = PictureDesc::sixteen(fourcc, w as u32, h as u32, 10);
            assert_eq!(kept.desc, desc);
            assert!(kept.planes[0].row_bytes.is_multiple_of(256));
            let got = kept.read_planes16_kept(&hand, &read).unwrap();
            let want = reconstruct(&deep).precise.expect("asked for");
            assert_eq!(got.len(), want.len());
            let most = match gpu.precision {
                Precision::F64 => 0,
                Precision::F32 => 32,
            };
            for (k, (g, p)) in got.iter().zip(&want).enumerate() {
                assert_eq!(g.len(), p.data.len());
                let worst = g.iter().zip(&p.data).map(|(a, b)| a.abs_diff(*b)).max();
                assert!(
                    worst.unwrap() <= most,
                    "{w}x{h} {fourcc:?} plane {k}: {worst:?} off"
                );
            }
            // The same coefficients in 8 bits, after it: the same as read back.
            let kept = r.reconstruct_gpu(&eight).unwrap();
            assert_eq!(kept.desc, PictureDesc::eight(fourcc, w as u32, h as u32));
            let got = kept.read_planes(&hand).unwrap();
            let want = r.reconstruct(&deep).unwrap();
            assert!(want.precise.is_none(), "read back in 8 bits");
            for (g, p) in got.iter().zip(&want.planes) {
                assert!(g == &p.data, "{w}x{h} {fourcc:?} in 8 bits");
            }
        }
    }

    #[test]
    fn read_back_samples_are_the_cpus() {
        let Some(gpu) = Gpu::shared() else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let mut r = Reconstructor::new(gpu.clone());
        for (w, h, fourcc) in [
            (1920, 1080, Fourcc::Shq2),
            (723, 301, Fourcc::Shq7),
            (64, 48, Fourcc::Shq2),
            (2560, 1440, Fourcc::Shq0),
            (722, 302, Fourcc::Shq0),
        ] {
            let c = Arc::new(coefficients(w, h, fourcc));
            let cpu = reconstruct(&c);
            let got = r.reconstruct(&c).unwrap();
            assert_eq!(Arc::strong_count(&c), 1, "held after it was read back");
            assert_eq!(got.planes.len(), cpu.planes.len());
            let (mut off, mut worst, mut total) = (0usize, 0u8, 0usize);
            for (g, c) in got.planes.iter().zip(&cpu.planes) {
                assert_eq!((g.width, g.height), (c.width, c.height));
                for (a, b) in g.data.iter().zip(&c.data) {
                    worst = worst.max(a.abs_diff(*b));
                    off += usize::from(a != b);
                }
                total += c.data.len();
            }
            eprintln!(
                "{w}x{h} {fourcc:?} {:?} on {}: {off} of {total} samples differ, at most by {worst}",
                gpu.precision, gpu.name
            );
            match gpu.precision {
                Precision::F64 => assert_eq!(off, 0),
                Precision::F32 => assert!(worst <= 1 && off * 1000 < total),
            }
        }
    }

    /// A 2160p picture: the GPU (upload, reconstruction, read back) against the CPU
    /// (cargo test --release -p idn-shq-gpu -- --ignored --nocapture).
    #[test]
    #[ignore = "timing"]
    fn per_2160p_picture() {
        let Some(gpu) = Gpu::shared() else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let c = Arc::new(coefficients(3840, 2160, Fourcc::Shq2));
        let mut r = Reconstructor::new(gpu.clone());
        r.reconstruct(&c).unwrap();
        let t = std::time::Instant::now();
        for _ in 0..20 {
            std::hint::black_box(r.reconstruct(&c).unwrap());
        }
        let g = t.elapsed().as_secs_f64() * 50.0;
        let t = std::time::Instant::now();
        for _ in 0..5 {
            std::hint::black_box(reconstruct(&c));
        }
        let cpu = t.elapsed().as_secs_f64() * 200.0;
        println!(
            "2160p: GPU {:?} ({}) {g:.2} ms a picture, read back included; CPU one thread {cpu:.2} ms",
            gpu.precision, gpu.name
        );
    }
}
