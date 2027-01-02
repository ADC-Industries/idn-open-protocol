//! An output's pictures on the GPU (§E.27): sent from the application's device, offered to
//! readers on this machine, tapped as GPU textures.

use super::*;
#[cfg(feature = "gpu")]
use crate::picture::Depth;

impl Output {
    /// Whether a picture sent on the GPU too ([`send_planes_gpu`](Output::send_planes_gpu))
    /// is of use now: a receiver on this machine takes pictures there, or the next one
    /// starts that (it makes the GPU ring, which is then offered). A picture that isn't on
    /// the GPU already is worth uploading for it only then. Cheap: for every frame.
    #[cfg(feature = "gpu")]
    pub fn wants_gpu_pictures(&self) -> bool {
        self.sender.wants_gpu_pictures()
    }

    /// The GPU this application draws or computes with (its wgpu device), for pictures sent
    /// with [`send_planes_gpu`](Output::send_planes_gpu); `None` stops using it.
    #[cfg(feature = "gpu")]
    pub fn use_gpu(&self, gpu: Option<crate::gpu::GpuHandIn>) {
        self.sender.use_gpu(gpu);
    }

    /// As [`send_planes`](Output::send_planes), with the same picture on the GPU given with
    /// [`use_gpu`](Output::use_gpu) too: in `src` (`STORAGE`), its planes where `from` says
    /// (rows and starts on 4 bytes). Receivers on this machine on the same GPU that take
    /// pictures there ([`InputConfig::gpu`](crate::input::InputConfig::gpu)) get it GPU to
    /// GPU, and while only such receivers read this output's shared memory its samples
    /// aren't copied there at all (`gpu/1`, §E.27). `src` has been copied when this returns.
    /// Linux with Vulkan for now; elsewhere the same as `send_planes`.
    #[cfg(feature = "gpu")]
    pub fn send_planes_gpu(
        &self,
        f: PlanarFrame,
        src: &wgpu::Buffer,
        from: &[crate::gpu::PlaneAt],
    ) -> Result<(), SendError> {
        let src = (src, Depth::Eight);
        self.send_planes_by(f, true, |m| self.sender.send_gpu(m, src, from))
    }

    /// As [`send_planes_gpu`](Output::send_planes_gpu) and
    /// [`send_planes_gpu_sizes`](Output::send_planes_gpu_sizes) for a picture above 8 bits:
    /// `src` has 16 bits a sample, little-endian, an 8-bit value v as v × 256 (as
    /// [`Plane16`](crate::shq::Plane16) has them; `from`'s rows in bytes, its widths in
    /// samples). `precise` is the same picture in this memory, `f`'s planes then as for
    /// [`send_planes_precise`](Output::send_planes_precise): give it while
    /// [`samples_wanted`](Output::samples_wanted) is true. `None`: on the GPU only, `f`'s
    /// planes with their sizes and no samples.
    ///
    /// A receiver on this machine that asked for more than 8 bits
    /// ([`InputConfig::precise`](crate::input::InputConfig::precise)) gets the 16 on the
    /// GPU while every one that takes this output's pictures there does. Receivers over the
    /// network get SpeedHQ encoded on the GPU from the 16, the proxy and smaller sizes too.
    /// All others get them rounded to 8, on the GPU too. Say how many bits count, and the
    /// colours, with the output's own ([`OutputConfig::color_info`]).
    #[cfg(feature = "gpu")]
    pub fn send_planes_gpu_precise(
        &self,
        f: PlanarFrame,
        precise: Option<Arc<Vec<crate::shq::Plane16>>>,
        src: &wgpu::Buffer,
        from: &[crate::gpu::PlaneAt],
    ) -> Result<(), SendError> {
        let src = (src, Depth::Sixteen);
        let send = |m| self.sender.send_gpu(m, src, from);
        match precise {
            Some(p) => self.send_planes_precise_by(f, p, send),
            None => self.send_planes_by(f, false, send),
        }
    }

    /// As [`send_planes_gpu`](Output::send_planes_gpu), `f`'s planes with their sizes and
    /// no samples: the picture is on the GPU only, for receivers that take it there,
    /// while [`samples_wanted`](Output::samples_wanted) is false. A receiver or tap that
    /// comes meanwhile gets no picture from it (the next with samples is its first).
    #[cfg(feature = "gpu")]
    pub fn send_planes_gpu_sizes(
        &self,
        f: PlanarFrame,
        src: &wgpu::Buffer,
        from: &[crate::gpu::PlaneAt],
    ) -> Result<(), SendError> {
        let src = (src, Depth::Eight);
        self.send_planes_by(f, false, |m| self.sender.send_gpu(m, src, from))
    }

    /// As [`send_planes_filled`](Output::send_planes_filled), with the same picture on the
    /// GPU in `src` too, as [`send_planes_gpu_sizes`](Output::send_planes_gpu_sizes) has
    /// it. `src` is used on the GPU before `fill` is called, so it must not be the mapped
    /// memory `fill` reads.
    #[cfg(feature = "gpu")]
    pub fn send_planes_gpu_filled(
        &self,
        f: PlanarFrame,
        src: &wgpu::Buffer,
        from: &[crate::gpu::PlaneAt],
        fill: &mut crate::machine::PlaneFill,
    ) -> Result<(), SendError> {
        self.send_planes_by(f, false, |m| {
            self.sender.send_gpu_filled(m, src, from, fill)
        })
    }

    /// As [`send_planes_later`](Output::send_planes_later), with the same picture on the GPU in
    /// `src` too, as [`send_planes_gpu_sizes`](Output::send_planes_gpu_sizes) has it. All that
    /// is made from `src` has been given to the GPU when this returns; nothing is read `from`
    /// before that, so it may be the memory of `src` itself, mapped only as it is read.
    #[cfg(feature = "gpu")]
    pub fn send_planes_gpu_later(
        &self,
        f: PlanarFrame,
        src: &wgpu::Buffer,
        at: &[crate::gpu::PlaneAt],
        from: Arc<dyn crate::picture::SamplesLater>,
    ) -> Result<(), SendError> {
        let straight = !self.samples_wanted_off_ring();
        self.send_planes_by(f, false, |mut m| {
            m.planes = crate::picture::Planes8::later(m.planes.sizes(), from, straight);
            self.sender.send_gpu(m, (src, Depth::Eight), at);
        })
    }

    /// Whether everything taking this output's pictures takes them on the GPU now: this
    /// process's inputs given a GPU ([`InputConfig::gpu`](crate::input::InputConfig::gpu))
    /// and nothing else (no receiver over the network or this machine's shared memory, no
    /// recorder). A picture then needn't come to this memory: see
    /// [`send_planes_gpu_only`](Output::send_planes_gpu_only).
    #[cfg(feature = "gpu")]
    pub fn gpu_only(&self) -> bool {
        self.sender.gpu_only()
    }

    /// As [`gpu_only`](Output::gpu_only), with what takes the pictures otherwise (for
    /// logs).
    #[cfg(feature = "gpu")]
    pub fn gpu_only_why(&self) -> Result<(), &'static str> {
        self.sender.gpu_only_why()
    }

    /// A picture that is on the GPU only (a decoder's, kept there: §E.27), for this
    /// process's inputs that take it there, while [`gpu_only`](Output::gpu_only) holds:
    /// `f`'s planes have their sizes and no samples. A receiver that comes meanwhile gets
    /// no picture from it (the sender's next picture has its samples again). One of 16 bits
    /// a sample goes so to the inputs that asked for more than 8, and rounded on the GPU to
    /// the others: for that the output needs the GPU it is on ([`use_gpu`](Output::use_gpu));
    /// without, it is refused ([`SendError::BadFrame`]), for its samples to be sent instead.
    /// Its colours go by `f` ([`PlanarFrame::color`]) and the output.
    #[cfg(feature = "gpu")]
    pub fn send_planes_gpu_only(
        &self,
        f: PlanarFrame,
        picture: crate::gpu::GpuPicture,
    ) -> Result<(), SendError> {
        if self.gpu().is_none() {
            picture
                .needs_eight("an output without a GPU of its own")
                .map_err(|e| SendError::BadFrame(e.to_string()))?;
        }
        self.send_planes_by(f, false, |mut m| {
            m.gpu = Some(picture);
            self.sender.send(m)
        })
    }

    /// As [`tap_while`](Output::tap_while), taking pictures on the application's GPU
    /// ([`use_gpu`](Output::use_gpu)) where the output has them there: each frame's
    /// [`TappedFrame::gpu`] is then the tap's own copy, and its `planes` may have no
    /// samples. Such a tap doesn't make [`samples_wanted`](Output::samples_wanted) true:
    /// a recorder that encodes from the GPU leaves the picture there. The copy has 8 bits a
    /// sample: for more, [`tap_gpu_precise_while`](Output::tap_gpu_precise_while).
    #[cfg(feature = "gpu")]
    pub fn tap_gpu_while(
        &self,
        wanted: impl Fn() -> bool + Send + Sync + 'static,
        f: impl Fn(&TappedFrame) + Send + Sync + 'static,
    ) -> Tap {
        self.tap_by(Some(Arc::new(wanted)), Some(Depth::Eight), f)
    }

    /// As [`tap_gpu_while`](Output::tap_gpu_while), for a tap that takes 16 bits a sample
    /// on the GPU too: [`TappedFrame::gpu`] is as the output sent it, and its
    /// [`desc`](crate::gpu::GpuPicture::desc) says which.
    #[cfg(feature = "gpu")]
    pub fn tap_gpu_precise_while(
        &self,
        wanted: impl Fn() -> bool + Send + Sync + 'static,
        f: impl Fn(&TappedFrame) + Send + Sync + 'static,
    ) -> Tap {
        self.tap_by(Some(Arc::new(wanted)), Some(Depth::Sixteen), f)
    }

    /// Whether a tap of this process on the GPU (a recorder encoding from there) wants
    /// pictures now: each must then come with its copy on the GPU or with its samples.
    #[cfg(feature = "gpu")]
    pub fn gpu_taps_wanting(&self) -> bool {
        self.sender.gpu_taps_wanting()
    }

    /// The application's GPU this output was given ([`use_gpu`](Output::use_gpu)).
    #[cfg(feature = "gpu")]
    pub fn gpu(&self) -> Option<crate::gpu::GpuHandIn> {
        self.sender.gpu_hand()
    }

    /// [`gpu`](Output::gpu) asked later, as often as needed (the GPU may be given after a
    /// recorder taps the output); `None` once the output is gone.
    #[cfg(feature = "gpu")]
    pub fn gpu_lookup(&self) -> impl Fn() -> Option<crate::gpu::GpuHandIn> + Send + Sync + 'static {
        let sender = Arc::downgrade(&self.sender);
        move || sender.upgrade()?.gpu_hand()
    }
}
