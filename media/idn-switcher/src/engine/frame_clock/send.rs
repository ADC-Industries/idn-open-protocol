//! The frame's pictures sent: the program's (as they are, or made HDR on the way), the
//! preview output's and the inputs recorded on their own.

use super::*;

impl Clock {
    /// The preview output's frame (§S.25), when there is one: its picture, stamped `stamps`,
    /// handed to its thread.
    pub(super) fn send_preview(
        &mut self,
        sh: &Shared,
        rs: &State,
        pics: &Pictures,
        stamps: (i64, i64),
    ) {
        if let Some(po) = &sh.outs.preview_out {
            self.preview.frame(po, sh, rs, pics, &self.black, stamps);
        }
    }

    /// The program's picture `out` sent (or recorded, or made HDR), stamped `stamps`, with
    /// its closed captions.
    pub(super) fn send_program(&mut self, sh: &Shared, out: Composed, stamps: (i64, i64)) {
        let (w, h) = (self.w, self.h);
        // An HDR program composed on the GPU (read back, there, or both), taken before the
        // program's 8-bit planes borrow the GPU below.
        #[cfg(feature = "gpu")]
        let hdr_from_gpu = if sh.outs.program_hdr.is_some() {
            self.gpu
                .as_mut()
                .and_then(|g| g.take_hdr_program())
                .map(hdr_sender::Sixteen::from)
        } else {
            None
        };
        #[cfg(not(feature = "gpu"))]
        let hdr_from_gpu: Option<hdr_sender::Sixteen> = None;
        // Composed on the GPU and still there: shared from there too (§E.27). Passed
        // through as it came: uploaded once, while a receiver here takes it on the GPU.
        // One left for its receivers to read goes with what reads it.
        #[cfg(feature = "gpu")]
        let later = self.gpu.as_mut().and_then(|g| g.take_read_later());
        #[cfg(feature = "gpu")]
        let on_gpu = match (&out, self.gpu.as_mut()) {
            (Composed::Owned(_), Some(g)) => {
                let g: &crate::gpu::Gpu = g;
                g.program_on_gpu()
            }
            (Composed::Shared(p), Some(g))
                if sh.outs.program_hdr.is_none() && sh.outs.program_out.wants_gpu_pictures() =>
            {
                g.upload_program(p)
            }
            _ => None,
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
        let later = later.filter(|from| {
            // (A recorder came since the frame was started: read here, this once.)
            let here = reads_here(&sh.outs.program_out, hdr_420.is_some(), on_gpu.is_some());
            if here {
                let sizes = f.planes.iter().map(|p| (p.width, p.height)).collect();
                let read = idn_open_protocol::picture::Planes8::later(sizes, from.clone(), false);
                f.planes = read.made().clone();
            }
            !here
        });
        #[cfg(feature = "gpu")]
        send_program_picture(sh, f, (w, h), hdr, on_gpu, later);
        #[cfg(not(feature = "gpu"))]
        send_program_picture(sh, f, (w, h), hdr);
    }
}

/// Whether a frame left for its receivers to read is read on this thread after all: for an
/// HDR program (`hdr`), made from the samples, and for a recorder or stream that takes them, or
/// that takes the picture on the GPU where it isn't there (`on_gpu`).
#[cfg(feature = "gpu")]
fn reads_here(out: &Output, hdr: bool, on_gpu: bool) -> bool {
    hdr || out.taps_want_samples() || (!on_gpu && out.gpu_taps_wanting())
}

/// Whether something in this process takes each of `out`'s pictures, none to be left out: a
/// recording, a stream.
fn every_picture_taken(out: &Output) -> bool {
    #[cfg(feature = "gpu")]
    if out.gpu_taps_wanting() {
        return true;
    }
    out.taps_want_samples()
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
/// (or as the GPU composed it in HDR, in `hdr`, when it did) and sent 4:2:0 when `hdr.1` says
/// so; else sent from the GPU (`on_gpu`) where it is still there, for its receivers to read from
/// there (`later`), or from memory.
fn send_program_picture(
    sh: &Shared,
    f: PlanarFrame,
    size: (usize, usize),
    (hdr_from_gpu, hdr_420): (Option<hdr_sender::Sixteen>, bool),
    #[cfg(feature = "gpu")] on_gpu: Option<(&wgpu::Buffer, [idn_open_protocol::gpu::PlaneAt; 3])>,
    #[cfg(feature = "gpu")] later: Option<Arc<crate::gpu::ReadLater>>,
) {
    let (w, h) = size;
    // An HDR program: made HDR and sent on its own thread (the frame clock never
    // waits for the conversion).
    if let Some(hdr) = &sh.outs.program_hdr {
        let recorded = every_picture_taken(&sh.outs.program_out);
        // Composed in HDR on the GPU: sent as it is, in the other layout only for the frame
        // after the feed changed (pipelined).
        if let Some(picture) = hdr_from_gpu {
            sh.comp.hdr_path.store(1, Ordering::Relaxed);
            let stamps = (f.timecode, f.timestamp);
            hdr.send_hdr16(picture, (w, h), stamps, hdr_420, recorded);
        } else {
            sh.comp.hdr_path.store(2, Ordering::Relaxed);
            #[cfg(feature = "gpu")]
            let _ = (on_gpu, later);
            hdr.send(f, hdr_420, recorded);
        }
    } else {
        // (A frame left on the GPU has planes with sizes only: sent so, or not at all.)
        #[cfg(feature = "gpu")]
        let _ = match (on_gpu, later) {
            (Some((buffer, at)), Some(from)) => {
                (sh.outs.program_out).send_planes_gpu_later(f, buffer, &at, from)
            }
            (None, Some(from)) => sh.outs.program_out.send_planes_later(f, from),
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

/// ISO recording: each tapped input's picture of this frame (the one the program has at this
/// stamp, not one that came while the frame was made), stamped as this program frame
/// (`stamps`: its files line up with the program's). Its sound goes by itself
/// ([`iso_stretch`]).
pub(in crate::engine) fn iso_frame(pics: &Pictures, stamps: (i64, i64)) {
    for p in pics.all() {
        let Some(pic) = &p.pic else {
            continue;
        };
        let mut iso = p.slot.rec.iso.lock_ok();
        iso.retain(|(_, tx, _, state)| iso_picture(tx, state, pic, stamps));
    }
}

/// A picture on its own to a recording's worker; none more while [`ISO_PICTURES`] wait there.
/// False when the worker is gone.
fn iso_picture(
    tx: &std::sync::mpsc::SyncSender<IsoItem>,
    state: &TapState,
    pic: &Arc<Frame>,
    stamps: (i64, i64),
) -> bool {
    use std::sync::mpsc::TrySendError;
    state.picture();
    if state.waiting() >= ISO_PICTURES {
        state.skip();
        return true;
    }
    state.hand();
    match tx.try_send(IsoItem::Picture(pic.clone(), stamps)) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            state.taken();
            state.skip();
            true
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

/// A stretch of an input's own sound to its recordings, its first sample the one `account`
/// says and stamped `at`. A worker that is behind misses none ([`Owed`]).
pub(in crate::engine) fn iso_stretch(
    slot: &Slot,
    sound: &[Vec<f32>],
    account: idn_sound::time::Account,
    at: (i64, i64),
) {
    use std::sync::mpsc::TrySendError;
    slot.rec.iso.lock_ok().retain_mut(|(_, tx, owed, _)| {
        let all = owed.with(sound.to_vec(), at, account);
        match tx.try_send(IsoItem::Sound(all)) {
            Ok(()) => true,
            Err(TrySendError::Full(IsoItem::Sound(all))) => {
                owed.keep(all);
                true
            }
            Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        }
    });
}

pub(in crate::engine) fn planar(planes: Arc<Vec<Plane>>, w: usize, h: usize) -> PlanarFrame {
    PlanarFrame {
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        planes,
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    }
}
