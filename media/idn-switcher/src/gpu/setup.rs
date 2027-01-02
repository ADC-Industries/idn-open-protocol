//! The compositor made: its device (its own, or the application's), pipelines and buffers.

use super::*;
use crate::mixing::Trial;
use idn_open_protocol::gpu::slot_layout;
use std::time::Instant;

/// The trial's frames before those that count: the first ones compile the shaders and make the
/// buffers.
const SETTLE: u32 = 5;

impl Gpu {
    /// A GPU compositor for `width` × `height`, on the best adapter there is (not a
    /// software one); `Err` says why there isn't one.
    pub fn new(width: usize, height: usize) -> Result<Gpu, String> {
        // Its buffers are sized for 2160p (an 8K program's would be refused by the GPU).
        if width * height > MAX_PIXELS {
            return Err(format!(
                "{width}x{height} is more than the GPU compositor's 2160p"
            ));
        }
        // Windows: Direct3D 12 (unless WGPU_BACKEND says): what shares pictures with the
        // monitor and OBS (§E.27; OBS's Direct3D 11 opens only Direct3D 12's textures);
        // its shaders by DXC (see gpu::with_idn_defaults).
        use idn_open_protocol::gpu::{AdapterOpts, Software};
        let adapter = idn_open_protocol::gpu::adapter(&AdapterOpts {
            software: if idn_common::switches::on("IDN_SWITCHER_SOFTWARE_GPU") {
                Software::Allowed
            } else {
                Software::No
            },
            ..Default::default()
        })?;
        let info = adapter.get_info();
        let name = idn_open_protocol::gpu::adapter_name(&adapter);
        // Six 2160p pictures with alpha in one buffer; twice that where the GPU has it,
        // for an HDR program's 16-bit pictures (R.24).
        let mut limits = wgpu::Limits::default();
        let need = (REGION_BYTES * LAYERS) as u64;
        let have = adapter.limits();
        if (have.max_storage_buffer_binding_size as u64) < need || have.max_buffer_size < need {
            return Err(format!("{name}: storage buffers too small"));
        }
        let ask = (2 * need)
            .min(have.max_buffer_size)
            .min(have.max_storage_buffer_binding_size as u64);
        limits.max_storage_buffer_binding_size = ask as _;
        limits.max_buffer_size = ask;
        let unified = info.device_type == wgpu::DeviceType::IntegratedGpu
            && adapter
                .features()
                .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
            && !idn_common::switches::on("IDN_SWITCHER_GPU_COPIES");
        // f64 shaders where there are: pictures reconstructed as the CPU would.
        // (And NV12 textures on Direct3D 12, where offered: pictures the GPU decoded, kept
        // there, §E.27. DMA-BUF import needs no asking: it is on wherever the driver has it.)
        let mut features =
            adapter.features() & (wgpu::Features::SHADER_F64 | wgpu::Features::TEXTURE_FORMAT_NV12);
        if unified {
            features |= wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
        }
        // (Shared memory readable by the GPU where it can: cameras on this machine,
        // pass S2.)
        let hand = idn_open_protocol::gpu::open_on(
            &adapter,
            &wgpu::DeviceDescriptor {
                label: Some("idn-switcher"),
                required_limits: limits,
                required_features: features,
                ..Default::default()
            },
        )?;
        let errors = idn_open_protocol::gpu::catch_errors(&hand.device);
        let (device, queue) = (hand.device, hand.queue);
        Ok(Gpu::build(
            device, queue, name, unified, width, height, errors,
        ))
    }

    /// What makes another compositor on this one's device: kept by the engine so a frame
    /// clock started again after a panic composes on the same device, where the inputs
    /// keep their pictures (§E.27); a new device can't use their buffers.
    pub(crate) fn seed(&self) -> GpuSeed {
        GpuSeed {
            device: self.device.clone(),
            queue: self.queue.clone(),
            name: self.name.clone(),
            unified: self.unified,
            errors: self.errors.clone(),
        }
    }

    /// A new compositor on the device of [`Gpu::seed`]'s compositor (its buffers new).
    pub(crate) fn from_seed(seed: &GpuSeed, width: usize, height: usize) -> Gpu {
        Gpu::build(
            seed.device.clone(),
            seed.queue.clone(),
            seed.name.clone(),
            seed.unified,
            width,
            height,
            seed.errors.clone(),
        )
    }

    /// Composite on a wgpu device the host already owns, instead of opening one. Pass a
    /// clone of the host's `Device` and `Queue` (cheap, reference-counted handles) so the
    /// process keeps a single wgpu device — some Vulkan loaders race with more than one.
    /// `name` shows in the switcher state (empty for a default).
    ///
    /// The device must have been created with storage buffers large enough for six 2160p
    /// pictures (`max_storage_buffer_binding_size` and `max_buffer_size`); `Err` says if not.
    /// Enable `MAPPABLE_PRIMARY_BUFFERS` on an integrated GPU for the no-copy path, and
    /// `SHADER_F64` for CPU-exact reconstruction (it falls back to f32 without it). An
    /// adopted device keeps the host's own uncaptured-error handler; the compositor still
    /// reports stalls and failures through the switcher state and the frame results.
    pub fn with_device(
        device: wgpu::Device,
        queue: wgpu::Queue,
        name: &str,
        width: usize,
        height: usize,
    ) -> Result<Gpu, String> {
        if width * height > MAX_PIXELS {
            return Err(format!(
                "{width}x{height} is more than the GPU compositor's 2160p"
            ));
        }
        let need = (REGION_BYTES * LAYERS) as u64;
        let have = device.limits();
        if have.max_storage_buffer_binding_size < need || have.max_buffer_size < need {
            return Err(format!(
                "the device's storage buffers are too small: need {need} bytes for \
                 max_storage_buffer_binding_size and max_buffer_size"
            ));
        }
        let unified = device
            .features()
            .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
            && !idn_common::switches::on("IDN_SWITCHER_GPU_COPIES");
        let name = if name.is_empty() {
            "host-provided device".to_owned()
        } else {
            name.to_owned()
        };
        // The host owns the device's uncaptured-error handler; leave it in place.
        let errors = Arc::new(std::sync::Mutex::new(None::<String>));
        Ok(Gpu::build(
            device, queue, name, unified, width, height, errors,
        ))
    }

    /// The compositor's picture regions made now for the largest picture it takes (the
    /// program's size, with alpha), by composing one: made when a full-size picture first
    /// came (a scene, a camera going from its tile to full size), about 300 MB at 2160p
    /// held that frame for 110 ms. With [`mixing`](Gpu::mixing) linear its passes too.
    pub(crate) fn warm_up(&mut self, w: usize, h: usize) -> Result<(), String> {
        let mut keyed = Frame::black(w, h);
        keyed.a = Some(vec![255; w * h]);
        self.compose(&Scene {
            width: w,
            height: h,
            program: Layer::fitted(Arc::new(keyed), w, h),
            transition: None,
            // (Something to mix: alone at its size a picture isn't mixed in linear light.)
            ftb: match self.mixing {
                Mixing::Coded => 0.0,
                Mixing::Linear => 0.5,
            },
            pattern: None,
            stinger: None,
        })
        .map(|_| ())
    }

    /// Tries the linear mix of a `w` × `h` program, on a compositor made for it
    /// ([`from_seed`](Self::from_seed)): a dissolve between two pictures of that size on this
    /// GPU, both new in each frame, and all that is made of the mix there (an HDR program's 16
    /// bits too), without reading any back. The time is the middle one of `frames`, each waited
    /// for, of a program whose frames last `period`; none: only whether it works. Its
    /// passes are the compositor's to take then ([`into_mix`](Self::into_mix)).
    pub(crate) fn try_linear(
        &mut self,
        (w, h): (usize, usize),
        period: Duration,
        frames: u32,
    ) -> Trial {
        let most = self.device.limits().max_texture_dimension_2d;
        if w.max(h) as u64 > u64::from(most) {
            return Trial::TooSmall(most);
        }
        self.mixing = Mixing::Linear;
        (self.gpu_only, self.hdr_gpu_only) = (true, true);
        let settle = if frames == 0 { 1 } else { SETTLE };
        let pictures = [(); 2].map(|()| self.nothing_on_gpu(w, h));
        let mut f = Frame::empty();
        let mut took = Vec::with_capacity(frames as usize);
        for k in 0..settle + frames {
            let layer = |p: &GpuPicture| {
                let pic = Frame::on_gpu(p.clone(), self.hand_in(), Arc::default());
                Layer::fitted(Arc::new(pic), w, h)
            };
            let [program, preview] = [&pictures[0], &pictures[1]].map(layer);
            let scene = Scene {
                width: w,
                height: h,
                program,
                transition: Some((preview, Kind::Mix, 0.5)),
                ftb: 0.0,
                pattern: None,
                stinger: None,
            };
            let t0 = Instant::now();
            if let Err(e) = self.compose_into(&scene, &mut f) {
                return Trial::Failed(e);
            }
            if k >= settle {
                took.push(t0.elapsed());
            }
        }
        Trial::of(took, period).unwrap_or(Trial::Works)
    }

    /// A `w` × `h` 4:2:2 picture on this GPU, of nothing.
    fn nothing_on_gpu(&self, w: usize, h: usize) -> GpuPicture {
        let desc = PictureDesc::eight(Sampling::S422.fourcc(), w as u32, h as u32);
        let (planes, size) = slot_layout(&desc.plane_sizes(), desc.depth);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("a trial's picture"),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        GpuPicture::new(Arc::new(buffer), planes, desc)
    }

    /// The common setup once a device exists: pipeline, buffers and state.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build(
        device: wgpu::Device,
        queue: wgpu::Queue,
        name: String,
        unified: bool,
        width: usize,
        height: usize,
        errors: Arc<std::sync::Mutex<Option<String>>>,
    ) -> Gpu {
        use idn_open_protocol::gpu::{Bind, GpuHandIn, compute_pipeline};
        let ways = PictureUpload::new(
            GpuHandIn {
                device: device.clone(),
                queue: queue.clone(),
            },
            crate::idct::Precision::for_features(device.features()),
        );
        let (pipeline, layout) = compute_pipeline(
            &device,
            "compose",
            idn_open_protocol::scale::TAPS_WGSL.to_owned() + include_str!("../compose.wgsl"),
            &[Bind::Uniform, Bind::Uniform, Bind::Write, Bind::Read],
        );
        let uniform = |label, size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let globals = uniform("globals", super::GLOBALS);
        let layers = uniform("layers", (LAYERS * 112) as u64);
        let (pics, staging) = Gpu::pictures(&device, 4, unified);
        let (out, readback) = Gpu::outputs(&device, width, height, unified);
        Gpu {
            device,
            queue,
            pipeline,
            layout,
            globals,
            layers,
            out,
            readback,
            staging,
            pics,
            region: 0,
            small_for: 0,
            held: [vec![None; LAYERS], vec![None; LAYERS]],
            held_raw: [vec![false; LAYERS], vec![false; LAYERS]],
            unified,
            copies: Vec::new(),
            ways,
            next: 0,
            last_out: None,
            shrink: None,
            share_program: false,
            gpu_only: false,
            hdr_skips_8bit: false,
            hdr_gpu_only: false,
            hdr_on_gpu: false,
            hdr_unwanted: false,
            read_later: false,
            read_wait: WAIT,
            places: super::read_later::Places::new(super::read_later::out_most()),
            to_read: None,
            went_in: None,
            out_chroma: OutChroma::S422,
            hdr_420: false,
            mixing: Mixing::Coded,
            shoulder: Shoulder::default(),
            linear: None,
            held_420: false,
            held_lifted: false,
            last_sampling: Sampling::S422,
            out_sampling: Sampling::S422,
            share: None,
            passed: None,
            passed_from: std::sync::Weak::new(),
            in_flight: VecDeque::new(),
            size: (width, height),
            name,
            timing: (0.0, 0.0, 0.0),
            reads: 0,
            errors,
            hdr: None,
            unpack: None,
            raw_lift: None,
        }
    }

    /// The pictures' buffer and its two staging buffers (mapped from the start); unified,
    /// the two are the pictures' buffers themselves (and the first a stand-in).
    pub(super) fn pictures(
        device: &wgpu::Device,
        size: usize,
        unified: bool,
    ) -> (wgpu::Buffer, [Mapped; 2]) {
        let size = size.max(4) as u64;
        let pics = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pictures"),
            size: if unified { 4 } else { size },
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // (Unified: cleared on the GPU for pictures reconstructed into them.)
        let usage = if unified {
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST
        } else {
            wgpu::BufferUsages::COPY_SRC
        };
        let up = || {
            Mapped::new(
                device,
                "pictures up",
                size,
                wgpu::BufferUsages::MAP_WRITE | usage,
                true,
            )
        };
        (pics, [up(), up()])
    }

    /// Words of output a row: luma, chroma (8 pixels an invocation).
    pub(super) fn strides(width: usize) -> (usize, usize) {
        let groups = width.div_ceil(8);
        (groups * 2, groups)
    }

    /// The program's buffer and its two readback buffers; unified, the two are the
    /// program's buffers themselves (and the first a stand-in).
    pub(super) fn outputs(
        device: &wgpu::Device,
        width: usize,
        height: usize,
        unified: bool,
    ) -> (wgpu::Buffer, [Mapped; 2]) {
        let (ys, cs) = Gpu::strides(width);
        let bytes = ((ys + 2 * cs) * height * 4) as u64;
        let out = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("program"),
            size: if unified { 4 } else { bytes },
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let down = || Gpu::down(device, bytes, unified);
        (out, [down(), down()])
    }

    /// A buffer of `bytes` the program is read from: on one memory the one the shader writes.
    pub(super) fn down(device: &wgpu::Device, bytes: u64, unified: bool) -> Mapped {
        let usage = if unified {
            wgpu::BufferUsages::STORAGE
        } else {
            wgpu::BufferUsages::COPY_DST
        };
        Mapped::new(
            device,
            "program down",
            bytes,
            wgpu::BufferUsages::MAP_READ | usage,
            false,
        )
    }
}

/// The memory of `device`'s GPU, bytes: its largest heap of its own, by Vulkan. `None` where that
/// isn't known (Direct3D 12, Metal).
pub(crate) fn memory_of(device: &wgpu::Device) -> Option<u64> {
    #[cfg(any(target_os = "linux", windows))]
    {
        use wgpu::hal::api::Vulkan;
        /// `VK_MEMORY_HEAP_DEVICE_LOCAL_BIT`.
        const ITS_OWN: u32 = 1;
        // SAFETY: a plain query of the physical device behind this wgpu device, through its own
        // instance, while the hal device is held; nothing is created or changed.
        let memory = unsafe {
            let hal = device.as_hal::<Vulkan>()?;
            let instance = hal.shared_instance().raw_instance();
            instance.get_physical_device_memory_properties(hal.raw_physical_device())
        };
        let heaps = memory.memory_heaps_as_slice().iter();
        heaps
            .filter(|h| h.flags.as_raw() & ITS_OWN != 0)
            .map(|h| h.size)
            .max()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = device;
        None
    }
}

/// See [`Gpu::seed`].
#[derive(Clone)]
pub(crate) struct GpuSeed {
    device: wgpu::Device,
    queue: wgpu::Queue,
    name: String,
    unified: bool,
    errors: Arc<std::sync::Mutex<Option<String>>>,
}
