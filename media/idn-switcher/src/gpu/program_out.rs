//! The program out of the compositor: read back, at a tile's size, or left on the GPU for an encoder on the same device.

use super::*;

impl Gpu {
    /// This compositor's GPU, for an output to share pictures from it (§E.27).
    pub fn hand_in(&self) -> idn_open_protocol::gpu::GpuHandIn {
        idn_open_protocol::gpu::GpuHandIn {
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }

    /// Whether an HDR program is composed in its 16 bits here (it was asked for, and its
    /// pictures fit the GPU's buffers, as of the last frame): only then can its picture be taken
    /// on the GPU where it is mixed on its coded samples.
    pub fn hdr_pass_runs(&self) -> bool {
        self.hdr.as_ref().is_some_and(|h| h.fits)
    }

    /// Where the program's planes are in its buffers, its chroma as `sampling` lays it out
    /// (4:2:0: half the rows, Cr straight after them).
    pub(super) fn program_planes_at(
        &self,
        sampling: Sampling,
    ) -> [idn_open_protocol::gpu::PlaneAt; 3] {
        use idn_open_protocol::gpu::PlaneAt;
        let (w, h) = self.size;
        let (ys, cs) = Gpu::strides(w);
        let cw = Frame::chroma_width(w) as u32;
        let ch = sampling.chroma_height(h);
        let plane = |offset: usize, row: usize, width: u32, rows: usize| PlaneAt {
            offset: offset as u64,
            row_bytes: (row * 4) as u32,
            width,
            height: rows as u32,
        };
        [
            plane(0, ys, w as u32, h),
            plane(ys * h * 4, cs, cw, ch),
            plane((ys * h + cs * ch) * 4, cs, cw, ch),
        ]
    }

    /// The frame [`compose_next`](Self::compose_next) or [`take_last`](Self::take_last) just
    /// read out, where it still is on the GPU: the buffer and its Y, Cb and Cr planes. Until
    /// the next frame starts: on one memory (an integrated GPU) the buffer the shader wrote,
    /// else its copy while [`share_program`](Self::share_program) is on. A frame written as
    /// 4:2:0 is given in its own layout (§S.2a: written so only while nothing on the output
    /// needs 4:2:2; the GPU encoders and this process's inputs take 4:2:0 planes).
    pub fn program_on_gpu(&self) -> Option<(&wgpu::Buffer, [idn_open_protocol::gpu::PlaneAt; 3])> {
        let i = self.last_out?;
        let buffer = if self.unified {
            (self.went_in.as_ref()).unwrap_or(&self.readback[i].buffer)
        } else {
            &self.share.as_ref()?[i]
        };
        Some((buffer, self.program_planes_at(self.last_sampling)))
    }

    /// The program as composed, shrunk on the GPU to `w` × `h` for the multiview's program
    /// tile: a small read instead of the whole picture's (at 2160p the multiview had the
    /// program read back every frame, 6-8 ms of it, and a frame of over 60 ms when it
    /// stopped). Submitted only: the small picture there and the device, for
    /// another thread to read back with [`read_small`] (waited for on the frame clock, the
    /// read lengthened a 2160p frame to about 10 ms). `None` where it can't (the caller
    /// reads it all).
    pub fn program_small_on_gpu(
        &mut self,
        w: usize,
        h: usize,
    ) -> Option<(
        idn_open_protocol::gpu::GpuPicture,
        idn_open_protocol::gpu::GpuHandIn,
    )> {
        use idn_open_protocol::gpu::{GpuPicture, PlaneShrink};
        // (As `program_on_gpu`, a frame written as 4:2:0 too: its chroma shrunk from its
        // own rows, to half the tile's.)
        let last = self.last_out.map(|i| (i, self.last_sampling));
        let shared = |i: usize| -> Option<wgpu::Buffer> {
            if self.unified {
                let b = (self.went_in.as_ref()).unwrap_or(&self.readback[i].buffer);
                Some(b.clone())
            } else {
                self.share.as_ref().map(|s| s[i].clone())
            }
        };
        let (buffer, sampling) = match last.and_then(|(i, s)| Some((shared(i)?, s))) {
            Some(b) => b,
            // On a GPU of its own memory, not shared: what the compositor wrote last.
            None if !self.unified && self.last_out.is_some() => {
                (self.out.clone(), self.out_sampling)
            }
            None => return None,
        };
        let planes = self.program_planes_at(sampling);
        let hand = self.hand_in();
        let shrink = self
            .shrink
            .get_or_insert_with(|| PlaneShrink::new(&self.device));
        let cw = Frame::chroma_width(w);
        let ch = sampling.chroma_height(h);
        let sizes = [
            (w as u32, h as u32),
            (cw as u32, ch as u32),
            (cw as u32, ch as u32),
        ];
        let pic = GpuPicture::eight(Arc::new(buffer), planes.to_vec());
        let small = shrink.run(&hand, &pic, &sizes)?;
        Some((small, hand))
    }

    /// Whether the multiview has the program from
    /// [`program_small_on_gpu`](Self::program_small_on_gpu) while its samples aren't here: on
    /// one memory always, else while it is shared.
    pub fn small_without_samples(&self) -> bool {
        self.unified || self.share_program
    }

    /// Frame `p`, done on the GPU, left for its receivers to read: its buffer goes with it, and
    /// another takes its place here.
    pub(super) fn leave_to_read(&mut self, p: &Pending) {
        let here = &mut self.readback[p.index];
        let (buffer, device) = (here.buffer.clone(), &self.device);
        let (bytes, unified) = (buffer.size(), self.unified);
        // (Mapped again by nobody before its next turn: the two are only changed over.)
        let with_frame = Mapped {
            buffer: buffer.clone(),
            ready: here.ready.clone(),
            failed: here.failed.clone(),
        };
        let (lent, next) = (self.places).lend(with_frame, || Gpu::down(device, bytes, unified));
        *here = next;
        self.went_in = unified.then_some(buffer);
        self.to_read = Some(Arc::new(ReadLater {
            lent,
            device: self.device.clone(),
            wait: self.read_wait,
            size: p.size,
            sampling: p.sampling,
        }));
    }

    /// What reads the frame that just came out, once: for one left to its receivers
    /// ([`read_later`](Self::read_later)).
    pub fn take_read_later(&mut self) -> Option<Arc<ReadLater>> {
        self.to_read.take()
    }
}
