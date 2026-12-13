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

    /// Where the program's planes are in its buffers, its chroma as `sampling` lays it out
    /// (4:2:0: half the rows, Cr straight after them).
    fn program_planes_at(&self, sampling: Sampling) -> [idn_open_protocol::gpu::PlaneAt; 3] {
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
        // On one memory, still mapped for `read_into`: not for the GPU (and nothing takes
        // it there: `ring_only` isn't so while it is shared).
        if self.unified && self.mapped.get().is_some() {
            return None;
        }
        let buffer = if self.unified {
            &self.readback[i].buffer
        } else {
            &self.share.as_ref()?[i]
        };
        Some((buffer, self.program_planes_at(self.last_sampling)))
    }

    /// The program as composed, shrunk on the GPU to `w` × `h` for the multiview's program
    /// tile: a small read instead of the whole picture's (at 2160p the multiview had the
    /// program read back every frame, 6-8 ms of it, and a frame of over 60 ms when it
    /// stopped, lab 381). Submitted only: the small picture there and the device, for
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
                self.mapped
                    .get()
                    .is_none()
                    .then(|| self.readback[i].buffer.clone())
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
        let pic = GpuPicture {
            buffer: Arc::new(buffer),
            planes: planes.to_vec(),
        };
        let small = shrink.run(&hand, &pic, &sizes)?;
        Some((small, hand))
    }

    /// Whether the frame just read out waits for [`read_into`](Self::read_into)
    /// ([`ring_only`](Self::ring_only)).
    pub fn read_pending(&self) -> bool {
        self.mapped.get().is_some()
    }

    /// The frame just read out, still mapped, copied into `planes` (Y, Cb, Cr, rows
    /// packed: an output's shared memory, laid out as the frame's chroma), then unmapped;
    /// false if there is none or the planes aren't its size.
    pub fn read_into(&self, planes: &mut [&mut [u8]]) -> bool {
        let Some((i, sampling)) = self.mapped.take() else {
            return false;
        };
        let t0 = std::time::Instant::now();
        let (w, h) = self.size;
        let (ys, cs) = Gpu::strides(w);
        let cw = Frame::chroma_width(w);
        let ch = sampling.chroma_height(h);
        let rb = &self.readback[i];
        let ok = planes.len() == 3
            && planes[0].len() == w * h
            && planes[1].len() == cw * ch
            && planes[2].len() == cw * ch;
        if ok && let Ok(data) = rb.buffer.slice(..).get_mapped_range() {
            use idn_open_protocol::mem::copy_uncached;
            let (yb, cb) = (ys * 4, cs * 4);
            let starts = [0, ys * h * 4, (ys * h + cs * ch) * 4];
            for (k, width, stride, rows) in [(0, w, yb, h), (1, cw, cb, ch), (2, cw, cb, ch)] {
                let plane = &mut *planes[k];
                if stride == width {
                    copy_uncached(plane, &data[starts[k]..starts[k] + width * rows]);
                } else {
                    for r in 0..rows {
                        let at = starts[k] + r * stride;
                        copy_uncached(
                            &mut plane[r * width..(r + 1) * width],
                            &data[at..at + width],
                        );
                    }
                }
            }
        }
        rb.buffer.unmap();
        rb.ready.store(false, Ordering::Release);
        self.late_read
            .set(self.late_read.get() + t0.elapsed().as_secs_f64() * 1000.0);
        ok
    }

    /// The time (ms) [`read_into`](Self::read_into) took since the last look, then 0: a
    /// read after the frame's [`timing`](Self::timing) was taken, for the frame clock to
    /// add to its `read`.
    pub fn take_late_read(&self) -> f64 {
        self.late_read.take()
    }

    /// A frame left for [`read_into`](Self::read_into) and not taken: unmapped (its turn
    /// on the GPU comes again).
    pub fn release_read(&self) {
        if let Some((i, _)) = self.mapped.take() {
            self.readback[i].buffer.unmap();
            self.readback[i].ready.store(false, Ordering::Release);
        }
    }
}
