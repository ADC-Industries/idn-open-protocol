//! An open decoder (software or on a GPU), and the pictures it hands over.

use super::*;

/// An open decoder.
pub struct Decoder {
    ctx: *mut ff::AVCodecContext,
    pkt: Packet,
    frame: Frame,
    next: Frame,
    pub hardware: bool,
}

// SAFETY: the context, packet and frames are its own, used through &mut self only.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the context allocated in `open`, freed once.
        unsafe { ff::avcodec_free_context(&mut self.ctx) };
    }
}

/// Chooses the GPU's format ([`HwDecode::attach`] keeps it in `opaque`) when the decoder
/// offers it, else the first software format.
pub(super) unsafe extern "C" fn pick_hw(
    ctx: *mut ff::AVCodecContext,
    fmts: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    let mut p = fmts;
    // SAFETY: FFmpeg calls this with its context and a list of formats ended by
    // AV_PIX_FMT_NONE; `opaque` holds the format `attach` put there.
    unsafe {
        let want = (*ctx).opaque as isize as i32;
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == want {
                return *p;
            }
            p = p.add(1);
        }
        *fmts
    }
}

/// A decoded picture's planes as FFmpeg gave them.
pub struct Picture<'a> {
    pub format: ff::AVPixelFormat,
    pub width: usize,
    pub height: usize,
    pub planes: [(&'a [u8], usize); 3],
    /// `AVFrame::color_range` as an integer (1 = MPEG/limited, 2 = JPEG/full, 0 = unset).
    pub color_range: c_int,
    /// `AVFrame::colorspace` as an integer (1 = BT.709, 5/6 = BT.601, 9/10 = BT.2020).
    pub colorspace: c_int,
    /// The planes are GPU memory mapped for reading, which the CPU doesn't cache: read
    /// them with [`copy_uncached`], not plain copies.
    pub uncached: bool,
}

/// Copies `src` to `dst` from memory the CPU doesn't cache (see
/// [`idn_open_protocol::mem::copy_uncached`]).
pub fn copy_uncached(dst: &mut [u8], src: &[u8]) {
    idn_open_protocol::mem::copy_uncached(dst, src)
}

impl Decoder {
    pub fn open(id: ff::AVCodecID, device: Option<&HwDecode>) -> io::Result<Self> {
        // SAFETY: a lookup in FFmpeg's codec table, checked for null.
        let codec = unsafe { ff::avcodec_find_decoder(id) };
        if codec.is_null() {
            return Err(io::Error::other(format!(
                "no decoder for {id:?} in this FFmpeg"
            )));
        }
        // SAFETY: `codec` was found above (not null).
        let ctx = oom(unsafe { ff::avcodec_alloc_context3(codec) })?;
        let dec = Decoder {
            ctx,
            pkt: Packet::checked()?,
            frame: Frame::new()?,
            next: Frame::new()?,
            hardware: device.is_some(),
        };
        // SAFETY: `ctx` just allocated for `codec` and not open yet.
        unsafe {
            let c = &mut *ctx;
            // A picture out for each access unit in: no frame-threading delay.
            c.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            // Slices in parallel (no added delay, unlike frame threads), on every core:
            // FFmpeg's default is one thread.
            c.thread_type = ff::FF_THREAD_SLICE;
            c.thread_count = 0;
            // No picture larger than 8K (8192x4320) from the stream's own description:
            // a header saying 1080p could carry parameters of 16000x16000, gigabytes a
            // picture (bug run 2026-11-24).
            c.max_pixels = 8192 * 4320;
            if let Some(hw) = device {
                hw.attach(ctx);
            }
            check(
                ff::avcodec_open2(ctx, codec, ptr::null_mut()),
                "opening the decoder",
            )?;
        }
        Ok(dec)
    }

    /// Decodes one access unit tagged `pts`: the newest picture out, if any, still in
    /// GPU memory for a hardware decoder ([`picture_of`] downloads it), with its pts.
    pub fn decode_frame(&mut self, data: &[u8], pts: i64) -> io::Result<Option<(Frame, i64)>> {
        // SAFETY: the decoder's own context, packet and frames, live while it is; the packet is
        // written through its pointer only (no reference held across the fill).
        unsafe {
            fill_packet(self.pkt.0, data, "packet")?;
            // (taken after the fill, which writes the packet through the pointer)
            let p = &mut *self.pkt.0;
            p.pts = pts;
            p.dts = pts;
            let r = ff::avcodec_send_packet(self.ctx, self.pkt.0);
            ff::av_packet_unref(self.pkt.0);
            check(r, "decode")?;
            // Everything the decoder has: normally one picture per access unit, but a
            // decoder may hold one back and give two later. The newest is shown (live
            // video); leaving pictures queued would make the next send fail with EAGAIN.
            // avcodec_receive_frame clears its frame first, even when it then returns
            // EAGAIN, so each picture is received into a scratch frame and moved over.
            let mut got = false;
            loop {
                let r = ff::avcodec_receive_frame(self.ctx, self.next.0);
                if r == EAGAIN || r == ff::AVERROR_EOF {
                    break;
                }
                check(r, "decode")?;
                ff::av_frame_unref(self.frame.0);
                ff::av_frame_move_ref(self.frame.0, self.next.0);
                got = true;
            }
            if !got {
                return Ok(None);
            }
            let out = Frame::new()?;
            ff::av_frame_move_ref(out.0, self.frame.0);
            let pts = match (*out.0).pts {
                ff::AV_NOPTS_VALUE => (*out.0).best_effort_timestamp,
                v => v,
            };
            Ok(Some((out, pts)))
        }
    }
}

/// Calls `f` with a decoded frame's planes, downloading it into `sw` first if it is in
/// GPU memory. May run on another thread than the decoder's (VA-API is thread-safe).
pub fn picture_of<T>(fr: &Frame, sw: &Frame, f: impl FnOnce(Picture) -> T) -> io::Result<T> {
    // SAFETY: `fr` and `sw` are live frames of the caller's; each plane is read only within
    // its linesize × rows (null planes give empty slices; bottom-up ones are refused); the format is checked (`pix_fmt`).
    unsafe {
        let mut fr = fr.0;
        // In GPU memory: mapped for reading and read in place with streaming loads (FFmpeg's
        // download maps it too, then copies plainly: most of a 4K picture's time); a copy
        // made on the GPU's side (the download) where mapping isn't offered.
        let mut mapped: Option<Frame> = None;
        if on_gpu(fr) {
            let m = Frame::new()?;
            if ff::av_hwframe_map(m.0, fr, ff::AV_HWFRAME_MAP_READ as c_int) >= 0 {
                fr = m.0;
                mapped = Some(m);
            } else {
                ff::av_frame_unref(sw.0);
                check(ff::av_hwframe_transfer_data(sw.0, fr, 0), "download")?;
                // The pixels only: its range and colour description too, or a full-range
                // or BT.601 picture is read as limited BT.709 (bug run 2026-12).
                let _ = ff::av_frame_copy_props(sw.0, fr);
                fr = sw.0;
            }
        }
        let fmt = super::pix_fmt((*fr).format);
        let (w, h) = ((*fr).width as usize, (*fr).height as usize);
        // A bottom-up plane (negative stride) is refused here, not read as a short one.
        if (0..3).any(|i| !(*fr).data[i].is_null() && (*fr).linesize[i] <= 0) {
            return Err(io::Error::other("a picture stored bottom-up"));
        }
        let rows = |i: usize, n: usize| -> (&[u8], usize) {
            let stride = (*fr).linesize[i] as usize;
            if (*fr).data[i].is_null() {
                (&[][..], 0)
            } else {
                (
                    std::slice::from_raw_parts((*fr).data[i], stride * n),
                    stride,
                )
            }
        };
        let ch = h.div_ceil(2);
        let pic = Picture {
            format: fmt,
            width: w,
            height: h,
            planes: [rows(0, h), rows(1, ch), rows(2, ch)],
            color_range: (*fr).color_range as c_int,
            colorspace: (*fr).colorspace as c_int,
            uncached: mapped.is_some(),
        };
        // (`mapped` unmaps when dropped, after `f`.)
        Ok(f(pic))
    }
}
