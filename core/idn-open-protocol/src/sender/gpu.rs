//! A sender's pictures on the GPU (§E.27): taps on this machine that read them there, and
//! pictures copied down only when a receiver needs them on the CPU.

use super::*;
#[cfg(feature = "gpu")]
use crate::picture::Depth;

impl Sender {
    /// As [`tap`](Self::tap), for one that takes pictures on the GPU too (§E.27).
    #[cfg(feature = "gpu")]
    pub fn tap_gpu(&self, f: FrameTap) -> u64 {
        let id = self.tap(f);
        self.gpu_taps.lock_ok().insert(id);
        id
    }

    /// [`tap_gpu`](Self::tap_gpu), wanting pictures only while `wanted` says so.
    #[cfg(feature = "gpu")]
    pub fn tap_gpu_while(&self, wanted: Arc<dyn Fn() -> bool + Send + Sync>, f: FrameTap) -> u64 {
        let id = self.tap_gpu(f);
        self.tap_wanted.lock_ok().insert(id, wanted);
        id
    }

    /// A tap on the GPU wants pictures now (an idle recorder doesn't). Asked with no lock
    /// held, as [`tap_wants_but`](Self::tap_wants_but) asks.
    #[cfg(feature = "gpu")]
    pub(crate) fn gpu_taps_wanting(&self) -> bool {
        let gpu = self.gpu_taps.lock_ok().clone();
        self.tap_wants_but(|id| !gpu.contains(&id))
    }

    /// The application's GPU ([`use_gpu`](Self::use_gpu)).
    #[cfg(feature = "gpu")]
    pub fn gpu_hand(&self) -> Option<crate::gpu::GpuHandIn> {
        self.cache.gpu.hand()
    }

    /// Gives a frame's picture on the GPU in 8 bits a sample, for what takes bytes there
    /// (one that has 16 is rounded once, for all of them); `None` where it isn't there. For
    /// the taps, which must not hold the sender they are kept in.
    #[cfg(feature = "gpu")]
    pub(crate) fn gpu_in_eight(
        &self,
    ) -> impl Fn(&Arc<MediaFrame>) -> Option<crate::gpu::GpuPicture> + Send + Sync + use<> {
        let gpu = self.cache.gpu.clone();
        move |f| gpu.eight(f)
    }

    /// Gives the application's GPU that a frame's picture is on, as it is handed to the taps:
    /// `None` for one sent before the application gave another.
    #[cfg(feature = "gpu")]
    pub(crate) fn gpu_of_frames(
        &self,
    ) -> impl Fn(&MediaFrame) -> Option<crate::gpu::GpuHandIn> + Send + Sync + use<> {
        let gpu = self.cache.gpu.clone();
        move |f| gpu.hand_for(f)
    }

    /// `src`'s planes (and what their samples are kept in) copied on the GPU into a buffer
    /// of the taps' own (kept for the next pictures once no tap holds it): a picture sent
    /// from `hand`, the application's GPU, for this process's taps that take pictures there.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_copy(
        &self,
        hand: &crate::gpu::GpuHandIn,
        (src, depth): (&wgpu::Buffer, Depth),
        from: &[crate::gpu::PlaneAt],
    ) -> Option<crate::gpu::GpuPicture> {
        // Repacked by the compute pass gpu/1's rings use: the application's buffer may be
        // one the shader reads and nothing copies from (an integrated GPU's).
        let sizes: Vec<(u32, u32)> = from.iter().map(|p| (p.width, p.height)).collect();
        let (to, end) = crate::gpu::slot_layout(&sizes, depth);
        let buffer = self.gpu_copies.0.lock_ok().get(&hand.device, end);
        let jobs: Vec<crate::gpu::PlaneJob> = from
            .iter()
            .zip(&to)
            .map(|(&from, &to)| crate::gpu::PlaneJob {
                from,
                to,
                double_rows: false,
            })
            .collect();
        let mut enc = hand.device.create_command_encoder(&Default::default());
        {
            let mut copier = self.gpu_copies.1.lock_ok();
            // (By the device's native handle: wgpu's ids start again in a new instance,
            // as after the compositor's GPU is made again.)
            let key = crate::gpu::device_key(&hand.device);
            if copier
                .as_ref()
                .is_none_or(|(d, _)| key.is_none() || *d != key)
            {
                *copier = Some((key, crate::gpu::PlaneCopy::new(&hand.device)));
            }
            let (_, c) = copier.as_ref().expect("made above");
            c.encode_as(&hand.device, &mut enc, src, &buffer, &jobs, depth)
                .ok()?;
        }
        hand.queue.submit([enc.finish()]);
        let mut pic = crate::gpu::GpuPicture::eight(buffer, to);
        if depth == Depth::Sixteen {
            (pic.desc.depth, pic.desc.bits) = (depth, 16);
        }
        Some(pic)
    }

    /// Whether everything that takes this output's pictures now takes them on the GPU:
    /// this process's inputs given a GPU, and nothing else (no session with a receiver,
    /// no receiver on multicast, no other tap). A picture then needn't come to
    /// this memory at all.
    #[cfg(feature = "gpu")]
    pub fn gpu_only(&self) -> bool {
        self.gpu_only_why().is_ok()
    }

    /// As [`gpu_only`](Self::gpu_only), with what takes the pictures otherwise.
    #[cfg(feature = "gpu")]
    pub fn gpu_only_why(&self) -> Result<(), &'static str> {
        // (A shared encoder only feeds sessions, counted below.)
        if self.multicast_taken() {
            return Err("multicast");
        }
        if !self.clients.lock_ok().is_empty() {
            return Err("a receiver's session");
        }
        // (The GPU taps copied first, never held with `taps`: `samples_wanted_but` takes
        // them in the other order.)
        let gpu = self.gpu_taps.lock_ok().clone();
        let taps = self.taps.lock_ok();
        if taps.is_empty() {
            return Err("nothing");
        }
        if taps.iter().all(|t| gpu.contains(&t.0)) {
            Ok(())
        } else {
            Err("a tap or an input not on the GPU")
        }
    }

    /// The application's GPU, for pictures it sends on the GPU too ([`send_gpu`](Self::send_gpu)).
    /// Another one than before (the application opened it again), or none: all that was made on
    /// that one goes, this machine's rings there too.
    #[cfg(feature = "gpu")]
    pub fn use_gpu(&self, hand: Option<crate::gpu::GpuHandIn>) {
        let warm = hand.is_some() && crate::node::video::shq_on_gpu_allowed();
        // (First of all: what is made from here on is made on it.)
        let other = self.cache.gpu.hand.lock_ok().give(hand.clone());
        if let Some(h) = &self.codec_hub {
            h.gpu.lock_ok().give(hand);
        }
        let mut left = Vec::new();
        if other {
            left = self.cache.another_gpu();
            self.gpu_copies.0.lock_ok().let_go();
            *self.gpu_copies.1.lock_ok() = None;
        }
        if !other && !warm {
            return;
        }
        // The GPU's SpeedHQ encoder made now, apart: made when the first receiver came, its
        // pipelines' making held up the application's GPU work (a 2160p switcher's frame
        // took 26-107 ms as a network receiver joined). What an encode or a copy may still
        // use of the GPU before goes there too.
        let cache = self.cache.clone();
        let _ = std::thread::Builder::new()
            .name("idn-gpu-shq-warm".into())
            .spawn(move || {
                if other {
                    cache.let_go_gpu();
                }
                if warm {
                    cache.gpu.warm();
                }
                left.into_iter().for_each(LeftGpu::done);
            });
    }

    /// As [`send`](Self::send), with the picture also in `src` on the GPU given with
    /// [`use_gpu`](Self::use_gpu) (planes `from`, `STORAGE`): receivers on this machine on
    /// the same GPU take it from there (§E.27). Its samples are kept in the depth given with
    /// `src`; of 16 bits, those that take 8 get them rounded. `src` is copied before this
    /// returns.
    #[cfg(feature = "gpu")]
    pub fn send_gpu(
        &self,
        f: MediaFrame,
        src: (&wgpu::Buffer, Depth),
        from: &[crate::gpu::PlaneAt],
    ) {
        self.send_from_gpu(f, src, from, None);
    }

    /// Whether something of this output takes its pictures on the GPU other than from the
    /// full picture's rings: this process's taps there (a recorder, an input), receivers
    /// whose SpeedHQ is encoded there (§E.27; while `shq` says so) or whose codec is, and
    /// smaller sizes' rings, which it is shrunk for there.
    #[cfg(feature = "gpu")]
    fn gpu_takers(&self, shq: fn() -> bool) -> bool {
        self.gpu_taps_wanting()
            || (self.shq_sessions() && shq())
            || self.codec_gpu_sessions()
            || self.cache.small.want_gpu()
    }

    /// [`send_gpu`](Self::send_gpu), and [`send_gpu_filled`](Self::send_gpu_filled) with
    /// `fill`.
    #[cfg(feature = "gpu")]
    fn send_from_gpu(
        &self,
        f: MediaFrame,
        src: (&wgpu::Buffer, Depth),
        from: &[crate::gpu::PlaneAt],
        fill: Option<&mut crate::machine::PlaneFill>,
    ) {
        let Some(mut f) = self.sound_apart(f) else {
            return;
        };
        // What takes it on the GPU here gets a copy there: the application's buffer holds
        // the next picture by the time it is used.
        if f.gpu.is_none()
            && self.gpu_takers(crate::node::video::shq_on_gpu_allowed)
            && let Some(hand) = self.cache.gpu.hand_for(&f)
        {
            f.gpu = self.gpu_copy(&hand, src, from);
        }
        let f = self.numbered(f);
        // The GPU ring first: the picture ring's header says where it is there.
        self.cache
            .machine
            .gpu_picture(&self.cache.gpu, &f, src, from);
        if let Some(fill) = fill {
            self.ring_filled(&f, fill);
        }
        self.dispatch(f);
    }

    /// Whether receivers on this machine may read this output's shared memory now
    /// (`machine/2`, §E.26): a sender with its pictures on the GPU need only keep them
    /// there for sharing (§E.27) while this holds.
    pub fn on_this_machine(&self) -> bool {
        self.cache.machine.is_live()
    }

    /// Whether a picture sent with [`send_gpu`](Self::send_gpu) is of use now: a tap of
    /// this process on the GPU wants pictures (a recorder encoding from there), or
    /// receivers on this machine may read the rings, and either the GPU ring isn't made
    /// yet (the next GPU picture makes it and it is offered) or one of them takes pictures
    /// there.
    #[cfg(feature = "gpu")]
    pub fn wants_gpu_pictures(&self) -> bool {
        if self.cache.gpu.hand.lock_ok().hand.is_none() {
            return false;
        }
        // (Receivers whose SpeedHQ this output encodes: encoded there, §E.27.)
        if self.gpu_takers(crate::node::video::shq_on_gpu_wanted) {
            return true;
        }
        if !self.on_this_machine() {
            return false;
        }
        let m = self.cache.machine.rings.lock_ok();
        !m.gpu_failed && (m.gpu.is_none() || m.gpu_takers > 0)
    }

    /// As [`send_filled`](Self::send_filled), the picture on the GPU in `src` too (8 bits a
    /// sample), as
    /// [`send_gpu`](Self::send_gpu) has it (`src` isn't the memory `fill` reads: it is
    /// used on the GPU first).
    #[cfg(feature = "gpu")]
    pub fn send_gpu_filled(
        &self,
        f: MediaFrame,
        src: &wgpu::Buffer,
        from: &[crate::gpu::PlaneAt],
        fill: &mut crate::machine::PlaneFill,
    ) {
        self.send_from_gpu(f, (src, Depth::Eight), from, Some(fill));
    }
}
