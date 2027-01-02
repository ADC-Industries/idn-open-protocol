//! Pictures into a buffer on the GPU, one way for the compositor, the scenes and the filters
//! ([`PictureUpload`]); and into the compositor's regions: each written once while it is shown
//! (held), lifted for an HDR program, the program's own picture put up.

use super::*;
use crate::frame::Samples;
use crate::idct::{Precision, Recon, Upload, most_bytes, words_len};
use idn_open_protocol::gpu::{GpuHandIn, PlaneAt, PlaneCopy, PlaneJob, PlaneNarrow};
use idn_open_protocol::picture::Depth;
use std::sync::OnceLock;

/// A picture's planes' offsets within its place in a buffer, and the bytes it takes;
/// `half`: its chroma kept at 4:2:0 there ([`kept_420`]).
pub(crate) fn layout_of(pic: &Frame, half: bool) -> ([usize; 4], usize) {
    // (A picture as coefficients, or kept on the GPU, has no planes here: its sizes from
    // its dimensions. So for one here in 4:2:0: it goes up as 4:2:2, `PictureUpload::add`.)
    let (w, h) = (pic.width, pic.height);
    let ch = if half { h.div_ceil(2) } else { h };
    let sized = pic.deferred() || pic.sampling == Sampling::S420;
    let len = |v: &[u8], n: usize| if sized { n } else { v.len() };
    let (ly, lc) = (
        round4(len(pic.y(), w * h)),
        round4(len(pic.cb(), Frame::chroma_width(w) * ch)),
    );
    let la = pic.a.as_ref().map_or(0, |a| round4(len(&a[..], w * h)));
    ([0, ly, ly + lc, ly + 2 * lc], ly + 2 * lc + la)
}

/// `pic`'s planes that have samples here, each with its offset of `offs`.
pub(crate) fn planes_at(pic: &Frame, offs: [usize; 4]) -> impl Iterator<Item = (usize, &[u8])> {
    [
        Some(pic.y()),
        Some(pic.cb()),
        Some(pic.cr()),
        pic.a.as_deref(),
    ]
    .into_iter()
    .zip(offs)
    .filter_map(|(plane, at)| Some((at, plane.filter(|p| !p.is_empty())?)))
}

/// `data` as the queue takes it: its whole words, and its last bytes as one more word (the
/// rest of it 0), if there are any.
pub(super) fn whole_words(data: &[u8]) -> (&[u8], Option<[u8; 4]>) {
    let (whole, rest) = data.split_at(data.len() & !3);
    let tail = (!rest.is_empty()).then(|| {
        let mut tail = [0u8; 4];
        tail[..rest.len()].copy_from_slice(rest);
        tail
    });
    (whole, tail)
}

/// `pic`'s planes written into `buffer` through the queue, its place there from byte
/// `base`, each plane at its offset of `offs`.
pub(crate) fn write_planes(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    base: usize,
    offs: [usize; 4],
    pic: &Frame,
) {
    for (at, data) in planes_at(pic, offs) {
        let at = (base + at) as u64;
        let (whole, tail) = whole_words(data);
        if !whole.is_empty() {
            queue.write_buffer(buffer, at, whole);
        }
        if let Some(tail) = tail {
            queue.write_buffer(buffer, at + whole.len() as u64, &tail);
        }
    }
}

/// Whether the two are one device (by the native handles where there are: wgpu's ids start
/// again in each instance).
pub(super) fn same_device(a: &wgpu::Device, b: &wgpu::Device) -> bool {
    use idn_open_protocol::gpu::device_key;
    match (device_key(a), device_key(b)) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

/// How a picture given to [`PictureUpload::add`] gets to its place.
pub(crate) enum Way {
    /// Made or copied there on the GPU ([`PictureUpload::record`]).
    OnGpu,
    /// Its planes written there by the caller: its own, or these (it is on the GPU and
    /// can't be copied there: read back; or here in 4:2:0).
    Planes(Option<Arc<Frame>>),
}

/// Pictures on their way into a buffer of pictures on the GPU, however each came: SpeedHQ
/// coefficients reconstructed there, one kept on the GPU (§E.27) copied there, planes
/// written by the caller. Its buffers are kept with their device.
pub(crate) struct PictureUpload {
    hand: GpuHandIn,
    /// The pipelines, shared with those made from this one ([`sibling`](Self::sibling)).
    recon: Arc<Recon>,
    plane_copy: Arc<PlaneCopy>,
    /// The copy of 16-bit samples as 8-bit ones, made when the first such picture comes.
    narrow: Arc<OnceLock<PlaneNarrow>>,
    /// Pictures as coefficients, and their places to clear first.
    coefs: Upload,
    clears: Vec<(u64, u64)>,
    /// Pictures kept on the GPU: each one's buffer, what its samples are kept in and its
    /// planes' copies.
    copies: Vec<(Arc<wgpu::Buffer>, Depth, Vec<PlaneJob>)>,
}

impl PictureUpload {
    pub(crate) fn new(hand: GpuHandIn, precision: Precision) -> PictureUpload {
        let recon = Arc::new(Recon::new(&hand.device, precision));
        let plane_copy = Arc::new(PlaneCopy::new(&hand.device));
        PictureUpload::with(hand, recon, plane_copy, Arc::default())
    }

    fn with(
        hand: GpuHandIn,
        recon: Arc<Recon>,
        plane_copy: Arc<PlaneCopy>,
        narrow: Arc<OnceLock<PlaneNarrow>>,
    ) -> PictureUpload {
        PictureUpload {
            hand,
            recon,
            plane_copy,
            narrow,
            coefs: Upload::default(),
            clears: Vec::new(),
            copies: Vec::new(),
        }
    }

    /// Another on the same device and pipelines, with buffers of its own.
    pub(crate) fn sibling(&self) -> PictureUpload {
        PictureUpload::with(
            self.hand.clone(),
            self.recon.clone(),
            self.plane_copy.clone(),
            self.narrow.clone(),
        )
    }

    /// The arithmetic coefficients are reconstructed in.
    pub(crate) fn precision(&self) -> Precision {
        self.recon.precision
    }

    /// `Err` where the coefficients of `pics` together (one `what`'s) are past the GPU's
    /// buffers: asked before anything of that frame changes (refused only as they go up, a
    /// staging buffer was left unmapped and the next frame failed the GPU for good).
    pub(crate) fn fit<'a>(
        &self,
        pics: impl IntoIterator<Item = &'a Arc<Frame>>,
        what: &str,
    ) -> Result<(), String> {
        let words: usize = pics
            .into_iter()
            .filter_map(|p| p.coefs.as_ref())
            .map(|c| words_len(c))
            .sum();
        if (words as u64) * 4 > most_bytes(&self.hand.device) {
            return Err(format!(
                "{}{} MB of coefficients in one {what}",
                crate::TOO_LARGE,
                (words * 4) >> 20
            ));
        }
        Ok(())
    }

    /// Records copying a picture's planes from `src` to `dst`, both on this device.
    pub(crate) fn copy_planes(
        &self,
        enc: &mut wgpu::CommandEncoder,
        src: &wgpu::Buffer,
        dst: &wgpu::Buffer,
        jobs: &[PlaneJob],
    ) -> Result<(), String> {
        self.plane_copy
            .encode(&self.hand.device, enc, src, dst, jobs)
            .map_err(|e| format!("GPU: {e}"))
    }

    /// None for the next frame.
    pub(crate) fn clear(&mut self) {
        self.coefs.clear();
        self.clears.clear();
        self.copies.clear();
    }

    /// `p`, its place in the buffer from byte `base` laid out as `offs` and `size` say
    /// ([`layout_of`]; `half` as there).
    pub(crate) fn add(
        &mut self,
        p: &Frame,
        base: usize,
        (offs, size): ([usize; 4], usize),
        half: bool,
    ) -> Way {
        if let Some(g) = &p.gpu {
            // Y as it is, Cb and Cr each row (4:2:2) or each row twice (4:2:0; once where
            // kept so), its alpha as it is; 16-bit samples rounded to 8 on the way. Rows not
            // whole words can't be copied so: read back instead (in 8 bits). Nor can one on
            // another device (the GPU made again after it failed, a source's picture since
            // before): its buffer means nothing here, and failed the GPU again.
            let (w, cw) = (p.width, Frame::chroma_width(p.width));
            let depth = g.picture.desc.depth;
            let words = |at: &PlaneAt| {
                at.offset.is_multiple_of(4)
                    && at.row_bytes.is_multiple_of(4)
                    && at.row_bytes >= at.width * depth.bytes()
            };
            let most = self.hand.device.limits().max_storage_buffer_binding_size;
            if !w.is_multiple_of(4)
                || !cw.is_multiple_of(4)
                || !g.picture.planes.iter().all(words)
                || g.picture.buffer.size() > most
                || !same_device(&g.hand.device, &self.hand.device)
            {
                let s = if half { Sampling::S420 } else { Sampling::S422 };
                let mut s = p.pixels_as(s).into_sampling(s);
                s.original = p.original.clone();
                return Way::Planes(Some(Arc::new(s)));
            }
            let from = &g.picture.planes;
            let job = |k: usize, width: usize| PlaneJob {
                from: from[k],
                to: PlaneAt {
                    offset: (base + offs[k]) as u64,
                    row_bytes: width as u32,
                    width: width as u32,
                    height: if half && (k == 1 || k == 2) {
                        from[k].height
                    } else {
                        p.height as u32
                    },
                },
                double_rows: !half && (from[k].height as usize) < p.height,
            };
            let mut jobs = vec![job(0, w), job(1, cw), job(2, cw)];
            if p.a.is_some() && from.len() > 3 {
                jobs.push(job(3, w));
            }
            self.copies.push((g.picture.buffer.clone(), depth, jobs));
            return Way::OnGpu;
        }
        let Some(c) = &p.coefs else {
            // Here in 4:2:0 (kept so for the CPU compositor, before the GPU was made
            // again): its place is 4:2:2's.
            if p.sampling == Sampling::S420 && p.has_samples() {
                let mut s = p.clone().into_422();
                s.original = p.original.clone();
                return Way::Planes(Some(Arc::new(s)));
            }
            return Way::Planes(None);
        };
        // Reconstructed into its place on the GPU, cleared first (packed when recorded,
        // straight into staging). 4:2:0 (NDI's pictures above 1080p): its chroma rows each
        // serve two of the place's 4:2:2 rows (once where kept 4:2:0).
        let doubled =
            (c.fourcc == idn_open_protocol::shq::Fourcc::Shq0 && !half).then_some(p.height as u32);
        self.coefs
            .add(c.clone(), offs.map(|o| (base + o) as u32), doubled);
        self.clears.push((base as u64, round4(size) as u64));
        Way::OnGpu
    }

    /// The pictures added, recorded into `pics`: the coefficients go up packed into a
    /// mapped staging buffer (an earlier submission on the queue) and are reconstructed,
    /// those on the GPU are copied.
    pub(crate) fn record(
        &mut self,
        enc: &mut wgpu::CommandEncoder,
        pics: &wgpu::Buffer,
    ) -> Result<(), String> {
        let device = &self.hand.device;
        if !self.coefs.is_empty() {
            let (coefs, jobs) = self.coefs.upload(&self.hand).map_err(|e| {
                // Too large for its buffers: that frame alone.
                if e.kind() == std::io::ErrorKind::FileTooLarge {
                    format!("{}{e}", crate::TOO_LARGE)
                } else {
                    format!("GPU: {e}")
                }
            })?;
            for &(at, size) in &self.clears {
                enc.clear_buffer(pics, at, Some(size));
            }
            self.recon.record(device, enc, coefs, pics, &jobs);
        }
        for (src, depth, jobs) in &self.copies {
            match depth {
                Depth::Eight => self.plane_copy.encode(device, enc, src, pics, jobs),
                Depth::Sixteen => self
                    .narrow
                    .get_or_init(|| PlaneNarrow::new(device))
                    .encode(device, enc, src, pics, jobs),
            }
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

impl Gpu {
    /// Writes the scene's pictures for upload (each once, however many layers show it;
    /// those already up stay); each picture's planes' offsets, in the scene's order. In a
    /// frame composed in 4:2:0 (`s420`), 4:2:0 pictures on the GPU or as coefficients go
    /// up with their chroma rows as they came ([`kept_420`]). `lifted`: each is lifted for
    /// the coded HDR program too.
    pub(super) fn upload(
        &mut self,
        pics: &[&Arc<Frame>],
        s420: bool,
        lifted: bool,
    ) -> Result<Vec<[u32; 4]>, String> {
        // (All of this frame's coefficients counted: at most more than will go up.)
        self.ways.fit(pics.iter().copied(), "frame")?;
        // A region big enough for the largest picture; growing it starts afresh.
        let need = pics
            .iter()
            .map(|p| layout_of(p, kept_420(p, s420)).1)
            .max()
            .unwrap_or(4);
        // Regions made for the other chroma: every picture up again (a 4:2:0 picture's
        // region holds its chroma rows once or twice), or before they were lifted.
        if (s420, lifted) != (self.held_420, self.held_lifted) {
            (self.held_420, self.held_lifted) = (s420, lifted);
            self.held = [vec![None; LAYERS], vec![None; LAYERS]];
        }
        // An HDR pass that doesn't fit while the scene's pictures are smaller now (the 4K
        // camera gone): after 300 frames (5–10 s) the region shrinks to them, so the 16-bit
        // pictures may fit again (else the HDR program stayed on the CPU for good).
        let unfit = lifted && self.hdr.as_ref().is_some_and(|h| !h.fits);
        self.small_for = if unfit && need < self.region {
            self.small_for + 1
        } else {
            0
        };
        if self.small_for >= 300 {
            self.small_for = 0;
            self.region = need;
            (self.pics, self.staging) = Gpu::pictures(&self.device, need * LAYERS, self.unified);
            self.held = [vec![None; LAYERS], vec![None; LAYERS]];
        } else if need > self.region {
            self.region = need;
            (self.pics, self.staging) = Gpu::pictures(&self.device, need * LAYERS, self.unified);
            self.held = [vec![None; LAYERS], vec![None; LAYERS]];
        }
        // HDR: the 16-bit pictures beside them (made again empty: every picture lifted
        // again), and this frame's lifts.
        if let Some(h) = self.hdr.as_mut().filter(|_| lifted) {
            if h.ensure_pics(&self.device, (self.region * LAYERS) as u64, self.unified) {
                self.held = [vec![None; LAYERS], vec![None; LAYERS]];
            }
            h.jobs.clear();
        }
        let hdr = self
            .hdr
            .as_ref()
            .filter(|h| lifted && h.fits)
            .map(|h| h.transfer);
        let raw = self.raw_lift.take();
        let mut lifts: Vec<crate::gpu_hdr::LiftJob> = Vec::new();
        let mut direct: Vec<(crate::gpu_hdr::LiftJob, Arc<Frame>)> = Vec::new();
        // HDR: each new picture lifted into the HDR space, or its own 16-bit planes put
        // there as they are (an HDR source in the program's transfer, without alpha).
        let mut lift = |lifts: &mut Vec<crate::gpu_hdr::LiftJob>,
                        base: usize,
                        offs: [usize; 4],
                        p: &Arc<Frame>| {
            let Some(t) = hdr else { return };
            let job = crate::gpu_hdr::LiftJob {
                base: base as u32,
                offs: offs.map(|o| (base + o) as u32),
                w: p.width as u32,
                h: p.height as u32,
                alpha: p.a.is_some(),
                raw: raw.as_ref().is_some_and(|r| Arc::ptr_eq(r, p)),
            };
            let whole = p.original.as_ref().filter(|o| {
                o.color.transfer == t && matches!(o.samples, Samples::Here(_)) && p.a.is_none()
            });
            match whole {
                Some(_) if !job.raw => direct.push((job, p.clone())),
                // Its 8-bit samples already in the program's space: copied up.
                // (With alpha too: its 16-bit planes go in without it, the raw copy has it.)
                _ if p.color.transfer == t => {
                    lifts.push(crate::gpu_hdr::LiftJob { raw: true, ..job })
                }
                _ => lifts.push(job),
            }
        };
        self.copies.clear();
        self.ways.clear();
        let set = if self.unified { self.next } else { 0 };
        let held = &mut self.held[set];
        let held_raw = &mut self.held_raw[set];
        // HDR: a region whose picture is wanted the other way (the pattern lifted as a
        // picture, or a picture copied up raw as the pattern) isn't held.
        let as_raw =
            |p: &Arc<Frame>| hdr.is_some() && raw.as_ref().is_some_and(|r| Arc::ptr_eq(r, p));
        for (h, was) in held.iter_mut().zip(held_raw.iter()) {
            if h.as_ref().is_some_and(|h| as_raw(h) != *was) {
                *h = None;
            }
        }
        // Regions holding a picture this frame needs are kept; the others are free.
        let mut keep = [false; LAYERS];
        for p in pics {
            if let Some(r) = held
                .iter()
                .position(|h| h.as_ref().is_some_and(|h| Arc::ptr_eq(h, p)))
            {
                keep[r] = true;
            }
        }
        let mut out = Vec::with_capacity(pics.len());
        for &p in pics {
            let r = match held
                .iter()
                .position(|h| h.as_ref().is_some_and(|h| Arc::ptr_eq(h, p)))
            {
                Some(r) => r,
                None => {
                    let r = (0..LAYERS)
                        .find(|&r| !keep[r])
                        .expect("a region for each layer");
                    keep[r] = true;
                    let half = kept_420(p, s420);
                    let (offs, size) = layout_of(p, half);
                    let base = r * self.region;
                    // The region holds the picture as it came, not its read-back samples
                    // (else never found held: read back and uploaded each frame, a still
                    // too).
                    let came = p;
                    let read = match self.ways.add(p, base, (offs, size), half) {
                        Way::OnGpu => {
                            lift(&mut lifts, base, offs, p);
                            held[r] = Some(Arc::clone(came));
                            out.push(offs.map(|o| (base + o) as u32));
                            continue;
                        }
                        Way::Planes(read) => read,
                    };
                    let p = read.as_ref().unwrap_or(p);
                    let st = &self.staging[self.next];
                    wait_mapped(&self.device, st)?;
                    let from = std::time::Instant::now();
                    {
                        let mut view = st
                            .buffer
                            .slice(base as u64..(base + size) as u64)
                            .get_mapped_range_mut()
                            .map_err(|e| format!("GPU: {e}"))?;
                        for (at, data) in planes_at(p, offs) {
                            view.slice(at..at + data.len()).copy_from_slice(data);
                        }
                    }
                    came.went_up(from.elapsed());
                    self.copies.push((base as u64, size as u64));
                    lift(&mut lifts, base, offs, p);
                    held[r] = Some(Arc::clone(came));
                    r
                }
            };
            // (A held region was laid out as now: regions are made again when the chroma
            // changes.)
            let half = kept_420(p, s420);
            out.push(layout_of(p, half).0.map(|o| (r * self.region + o) as u32));
        }
        drop(lift);
        for (h, was) in held.iter().zip(held_raw.iter_mut()) {
            *was = h.as_ref().is_some_and(as_raw);
        }
        if let Some(h) = self.hdr.as_mut() {
            h.jobs = lifts;
            h.direct = direct;
        }
        Ok(out)
    }

    /// `f` (a program passed through as it came: planes only, no alpha) uploaded, for its
    /// output to share GPU to GPU (§E.27): the buffer and its Y, Cb and Cr planes, each row
    /// as the picture has it. `None` where its rows aren't whole words (copies to the GPU
    /// go in words), or it has alpha or coefficients. Written only when it is another
    /// picture than the last one.
    pub fn upload_program(&mut self, f: &Arc<Frame>) -> Option<(&wgpu::Buffer, [PlaneAt; 3])> {
        let (w, h) = (f.width, f.height);
        let cw = Frame::chroma_width(w);
        if f.a.is_some()
            || f.deferred()
            || f.sampling != Sampling::S422
            || !w.is_multiple_of(4)
            || !cw.is_multiple_of(4)
        {
            return None;
        }
        if f.y().len() != w * h || f.cb().len() != cw * h || f.cr().len() != cw * h {
            return None;
        }
        let size = ((w + 2 * cw) * h) as u64;
        if self.passed.as_ref().is_none_or(|b| b.size() != size) {
            self.passed = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("program passed through"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.passed_from = std::sync::Weak::new();
        }
        let b = self.passed.as_ref().expect("made above");
        let (c0, c1) = ((w * h) as u64, ((w + cw) * h) as u64);
        // (Written before the output's copy out of it, which is the next submission. The
        // picture last written is held weakly: while it is, no other has its address.)
        if !std::ptr::eq(self.passed_from.as_ptr(), Arc::as_ptr(f)) {
            let from = std::time::Instant::now();
            self.queue.write_buffer(b, 0, f.y());
            self.queue.write_buffer(b, c0, f.cb());
            self.queue.write_buffer(b, c1, f.cr());
            f.went_up(from.elapsed());
            self.passed_from = Arc::downgrade(f);
        }
        let plane = |offset: u64, width: usize| PlaneAt {
            offset,
            row_bytes: width as u32,
            width: width as u32,
            height: h as u32,
        };
        Some((b, [plane(0, w), plane(c0, cw), plane(c1, cw)]))
    }

    /// Whether a picture fits the GPU's regions as it is (else give it fitted to the
    /// program: a picture over 2160p with alpha, or 8K, was refused).
    pub fn fits(pic: &Frame) -> bool {
        layout_of(pic, false).1 <= REGION_BYTES
    }
}
