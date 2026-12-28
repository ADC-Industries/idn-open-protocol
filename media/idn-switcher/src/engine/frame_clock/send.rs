//! The frame's pictures sent: the program's (as they are, or made HDR on the way), the
//! preview output's and the inputs recorded on their own.

use super::*;

impl Clock {
    /// The preview output's frame (§S.25), when there is one: its picture handed to its
    /// thread, `n` samples of sound sent, both stamped `stamps`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_preview(
        &mut self,
        sh: &Shared,
        s: &State,
        rs: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        span: &Span,
        stamps: (i64, i64),
    ) {
        if let Some(po) = &sh.outs.preview_out {
            // Its sound: the preview scene's loudest input's (§S.25).
            let sound = s
                .preview
                .and_then(|p| sound_of(p, scene_defs, inputs).first().map(|h| h.0));
            self.preview
                .frame(po, sh, rs, inputs, &self.black, span, sound, stamps);
        }
    }

    /// The program's picture `out` sent (or recorded, or made HDR), stamped `stamps`, with
    /// its closed captions.
    pub(super) fn send_program(&mut self, sh: &Shared, out: Composed, stamps: (i64, i64)) {
        let (w, h) = (self.w, self.h);
        // An HDR program composed on the GPU (P216, or P016 when written 4:2:0), taken
        // before the program's 8-bit planes borrow the GPU below.
        #[cfg(feature = "gpu")]
        let hdr_from_gpu = if sh.outs.program_hdr.is_some() {
            self.gpu.as_mut().and_then(|g| g.take_hdr())
        } else {
            None
        };
        #[cfg(not(feature = "gpu"))]
        let hdr_from_gpu: Option<(Vec<u16>, bool)> = None;
        // Composed on the GPU and still there: shared from there too (§E.27). Passed
        // through as it came: uploaded once, while a receiver here takes it on the GPU.
        // Left for the shared memory to read straight from the GPU's mapped memory.
        #[cfg(feature = "gpu")]
        let (on_gpu, ring) = match (&out, self.gpu.as_mut()) {
            (Composed::Owned(_), Some(g)) => {
                let g: &crate::gpu::Gpu = g;
                (g.program_on_gpu(), g.read_pending().then_some(g))
            }
            (Composed::Shared(p), Some(g)) if sh.outs.program_out.wants_gpu_pictures() => {
                (g.upload_program(p), None)
            }
            _ => (None, None),
        };
        // An HDR program's 8-bit planes stay 4:2:2 (made HDR from them on the CPU, when
        // they are): its own chroma is the HDR picture's, taken down in 16 bits.
        let hdr_420 = sh.outs.program_hdr.is_some().then_some(self.chroma.1);
        let want = if self.chroma.1 && hdr_420.is_none() {
            crate::frame::Sampling::S420
        } else {
            crate::frame::Sampling::S422
        };
        let (planes, sent) = program_planes(out, want, &mut self.pool, &mut self.shared_planes);
        // 4:2:0 where 4:2:2 is wanted: composed on the GPU without its samples read back
        // (none wanted them then), a receiver come since. That one frame isn't sent,
        // rather than sent as written. (4:2:2 where 4:2:0 is
        // wanted goes as it is: every receiver takes 4:2:2.)
        if sent == crate::frame::Sampling::S420 && want == crate::frame::Sampling::S422 {
            caption_next(sh, self.num, self.den);
            return;
        }
        note_sent(
            sh,
            match hdr_420 {
                Some(true) => crate::frame::Sampling::S420,
                Some(false) => crate::frame::Sampling::S422,
                None => sent,
            },
        );
        // The GPU's copy only where it is laid out as sent: a frame written in the other
        // chroma the frame before (pipelined), or a direct picture uploaded 4:2:2 and sent
        // 4:2:0, goes from memory.
        #[cfg(feature = "gpu")]
        let on_gpu = on_gpu
            .filter(|(_, at)| at[1].height as usize == sent.chroma_height(h))
            // (Nor on a GPU made after one failed: the output has none then.)
            .filter(|_| !sh.comp.gpu_lost.load(Ordering::Relaxed));
        let mut f = planar(planes, w, h);
        f.layout = sent.fourcc();
        (f.timecode, f.timestamp) = (Some(stamps.0), Some(stamps.1));
        caption_next(sh, self.num, self.den);
        let hdr = (hdr_from_gpu, hdr_420 == Some(true));
        #[cfg(feature = "gpu")]
        send_program_picture(sh, f, (w, h), hdr, on_gpu, ring);
        #[cfg(not(feature = "gpu"))]
        send_program_picture(sh, f, (w, h), hdr);
    }
}

/// The planes made from the last shared picture of the program (or of a mix), with their
/// chroma.
pub(in crate::engine) type SharedPlanes = Option<(
    std::sync::Weak<Frame>,
    crate::frame::Sampling,
    Arc<Vec<Plane>>,
)>;

/// The program's planes in chroma `want` (§S.2a), and the chroma they are in: a composed
/// frame's handed over (kept in `pool` to be used again); a shared picture's shared with it
/// (no copy) when it is laid out as `want`, else made once and kept in
/// `shared_planes` while it is shown. A frame of the other chroma is converted (on the CPU
/// path: a 4:2:2 composite averaged down to 4:2:0 once; on the GPU, a frame composed in
/// 4:2:0 the frame before an output came to need 4:2:2: written twice up; a direct
/// picture of the other chroma). A frame with no samples here (sizes only, read from the
/// GPU later) goes in its own chroma.
pub(in crate::engine) fn program_planes(
    out: Composed,
    want: crate::frame::Sampling,
    pool: &mut Vec<Arc<Vec<Plane>>>,
    shared_planes: &mut SharedPlanes,
) -> (Arc<Vec<Plane>>, crate::frame::Sampling) {
    match out {
        Composed::Owned(f) => {
            let f = in_chroma(f, want);
            let sampling = f.sampling;
            (to_planes(f, pool), sampling)
        }
        Composed::Shared(f) => planes_of_shared(&f, want, shared_planes),
    }
}

/// The planes of a picture that stays shared (an input's newest, shown as it is by the
/// program or a mix) in chroma `want`, and the chroma they are in: its own when they are
/// laid out so (no copy), else made once and kept in `kept` while it is shown.
pub(in crate::engine) fn planes_of_shared(
    f: &Arc<Frame>,
    want: crate::frame::Sampling,
    kept: &mut SharedPlanes,
) -> (Arc<Vec<Plane>>, crate::frame::Sampling) {
    // Passed through as it is: its own planes, shared.
    if let Some(p) = f.planes_shared(Some(want)) {
        return (p, want);
    }
    match &*kept {
        // The same picture as last frame: the same planes.
        Some((last, s, p)) if *s == want && last.upgrade().is_some_and(|l| Arc::ptr_eq(&l, f)) => {
            (p.clone(), *s)
        }
        _ => {
            // Converted once, straight into the planes; a picture without its samples
            // here made as a composed one is.
            let (p, sampling) = match f.planes_copied(Some(want)) {
                Some(p) => (Arc::new(p), want),
                None => {
                    let pic = in_chroma((**f).clone(), want);
                    let sampling = pic.sampling;
                    (pic.into_shared_planes(), sampling)
                }
            };
            *kept = Some((Arc::downgrade(f), sampling, p.clone()));
            (p, sampling)
        }
    }
}

/// `f` in chroma `want`, where it has samples to convert; else as it is.
fn in_chroma(f: Frame, want: crate::frame::Sampling) -> Frame {
    // (A 4:2:0 picture as coefficients or on the GPU: its own rows for 4:2:0.)
    let f = if f.deferred() { f.pixels_as(want) } else { f };
    if f.sampling == want || !f.has_samples() {
        return f;
    }
    match want {
        crate::frame::Sampling::S420 => f.into_420(),
        crate::frame::Sampling::S422 => f.into_422(),
    }
}

/// Closed captions with this picture (§S.29), for the streams' encoders (a frame of
/// `num`/`den` per second).
fn caption_next(sh: &Shared, num: u64, den: u64) {
    let mut c = sh.captions.lock_ok();
    if c.on {
        let after = c.clear_after;
        let cc = c.captioner.next_frame(num as f64 / den as f64, after);
        sh.outs.program_out.caption_next(cc);
    }
}

/// The program's picture `f` (`size`) sent: an HDR program made HDR on its own thread
/// (from the GPU's 16-bit picture in `hdr`, P216 or P016 (`true`), when there is one) and
/// sent 4:2:0 when `hdr.1` says so; else sent from the GPU (`on_gpu`) or read back from it
/// (`ring`) where it is still there, or from memory.
fn send_program_picture(
    sh: &Shared,
    f: PlanarFrame,
    size: (usize, usize),
    (hdr_from_gpu, hdr_420): (Option<(Vec<u16>, bool)>, bool),
    #[cfg(feature = "gpu")] on_gpu: Option<(&wgpu::Buffer, [idn_open_protocol::gpu::PlaneAt; 3])>,
    #[cfg(feature = "gpu")] ring: Option<&crate::gpu::Gpu>,
) {
    let (w, h) = size;
    // An HDR program: made HDR and sent on its own thread (the frame clock never
    // waits for the conversion).
    if let Some(hdr) = &sh.outs.program_hdr {
        // Composed in HDR on the GPU: sent as it came back (P216 or P016), in the other
        // layout only for the frame after the feed changed (pipelined).
        if let Some((data, is_420)) = hdr_from_gpu {
            sh.comp.hdr_path.store(1, Ordering::Relaxed);
            hdr.send_hdr16(data, is_420, (w, h), (f.timecode, f.timestamp), hdr_420);
        } else {
            sh.comp.hdr_path.store(2, Ordering::Relaxed);
            #[cfg(feature = "gpu")]
            let f = match ring {
                Some(g) if f.planes.first().is_some_and(|p| p.data.is_empty()) => {
                    let mut f = f;
                    let mut planes: Vec<Plane> = (*f.planes).clone();
                    for p in &mut planes {
                        p.data = vec![0; p.width * p.height];
                    }
                    let mut bufs: Vec<&mut [u8]> =
                        planes.iter_mut().map(|p| &mut p.data[..]).collect();
                    g.read_into(&mut bufs);
                    f.planes = Arc::new(planes);
                    f
                }
                _ => f,
            };
            #[cfg(feature = "gpu")]
            let _ = on_gpu;
            hdr.send(f, hdr_420);
        }
    } else {
        // (A frame left on the GPU has planes with sizes only: sent so, or not at all.)
        #[cfg(feature = "gpu")]
        let _ = match (on_gpu, ring) {
            (Some((buffer, from)), Some(g)) => {
                sh.outs
                    .program_out
                    .send_planes_gpu_filled(f, buffer, &from, &mut |p| g.read_into(p))
            }
            (None, Some(g)) => sh
                .outs
                .program_out
                .send_planes_filled(f, &mut |p| g.read_into(p)),
            (on_gpu, None) => match on_gpu {
                Some((buffer, from)) if f.planes.first().is_some_and(|p| p.data.is_empty()) => {
                    sh.outs.program_out.send_planes_gpu_sizes(f, buffer, &from)
                }
                _ if f.planes.first().is_some_and(|p| p.data.is_empty()) => Ok(()),
                Some((buffer, from)) => sh.outs.program_out.send_planes_gpu(f, buffer, &from),
                None => sh.outs.program_out.send_planes(f),
            },
        };
        #[cfg(not(feature = "gpu"))]
        let _ = sh.outs.program_out.send_planes(f);
    }
}

/// ISO recording: each tapped input's newest picture, stamped as this program frame
/// (`stamps`: its files line up with the program's), with its own sound since the last
/// frame (at its own rate, else the program's), held back as its pictures are. After a stall
/// of the frame clock (`span`) that sound begins as long before the frame.
pub(in crate::engine) fn iso_frame(
    inputs: &BTreeMap<u32, Arc<Slot>>,
    stamps: (i64, i64),
    span: &Span,
) {
    for slot in inputs.values() {
        let mut iso = slot.rec.iso.lock_ok();
        if iso.is_empty() {
            continue;
        }
        let (rate, audio) = slot
            .rec
            .sound
            .lock_ok()
            .due(sound_hold(slot), Instant::now());
        // No picture yet: the recording starts with the first one, and so does its sound
        // (kept until then, up to a second of older sound went with the first picture).
        let Some(pic) = slot.pics.latest.lock_ok().clone() else {
            continue;
        };
        let rate = rate.unwrap_or(span.rate).max(1);
        let early = stalled_for(audio.first().map_or(0, Vec::len), rate, span);
        let at = (stamps.0 - early, stamps.1 - early);
        // A tap that is behind skips the picture but not the sound: kept, it goes with
        // the next one (it went with the picture: gaps in the ISO's sound and drift), with the
        // time it was taken at.
        iso.retain_mut(|(_, tx, owed, state)| {
            state.picture();
            let (sound, at) = owed.with(audio.clone(), rate, at);
            match tx.try_send((pic.clone(), sound, rate, stamps, at)) {
                Ok(()) => true,
                Err(std::sync::mpsc::TrySendError::Full((_, sound, _, _, at))) => {
                    owed.keep(sound, at);
                    state.skip();
                    true
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }
}

/// How much earlier than the frame `span` is of the `n` samples at `rate` begin that came for
/// it, 100 ns: by what they are longer than a frame, after a stall of the frame clock.
fn stalled_for(n: usize, rate: u32, span: &Span) -> i64 {
    let long = n as i64 * 10_000_000 / i64::from(rate) - span.time(span.own());
    long.clamp(0, span.early())
}

pub(in crate::engine) fn planar(planes: Arc<Vec<Plane>>, w: usize, h: usize) -> PlanarFrame {
    PlanarFrame {
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        planes,
        timestamp: None,
        timecode: None,
        audio: None,
        coded: None,
    }
}
