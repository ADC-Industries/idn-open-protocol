//! FFmpeg muxing and AAC encoding for the gateways (R.12). As in `ffi`, each pointer is
//! owned by the struct holding it.

use crate::ffi::{EAGAIN, Packet, Params, check, err};
use ffmpeg_sys_next as ff;
use idn_common::text::{UrlMask, url_masked};
use std::ffi::{CString, c_int, c_void};
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The longest hole in the sound filled with silence, seconds: further behind, the clock
/// jumps.
pub(crate) const FILL_MOST_S: i64 = 3;

/// Frames of sound the AAC encoder may refuse one after another (about a second) before
/// that is an error: it takes nothing any more.
const REFUSED_MOST: u32 = 50;
/// A refused frame is logged at most this often.
const REFUSED_LOG_EVERY: Duration = Duration::from_secs(10);

/// An AAC encoder (FFmpeg's own, LGPL): planar float in, 1024-sample frames.
pub struct AacEncoder {
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    pkt: Packet,
    /// Samples waiting for a full frame, per channel (two).
    fifo: [Vec<f32>; 2],
    /// The pts (in samples) of the next frame.
    next_pts: i64,
    synced: bool,
    /// Frames refused one after another ([`REFUSED_MOST`]).
    refused: u32,
    said: idn_open_protocol::log::Throttle,
    pub rate: u32,
}

// SAFETY: the context, frame and packet are its own, used through &mut self only.
unsafe impl Send for AacEncoder {}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: allocated in `open` (the frees take null), freed once.
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

impl AacEncoder {
    /// Stereo AAC-LC at `rate` and `kbps`.
    pub fn open(rate: u32, kbps: u32, global_header: bool) -> io::Result<Self> {
        // SAFETY: a lookup in FFmpeg's codec table, checked for null.
        let codec = unsafe { ff::avcodec_find_encoder(ff::AVCodecID::AV_CODEC_ID_AAC) };
        if codec.is_null() {
            return Err(io::Error::other("no AAC encoder in this FFmpeg"));
        }
        // SAFETY: `codec` was found above (not null).
        let ctx = crate::ffi::oom(unsafe { ff::avcodec_alloc_context3(codec) })?;
        // SAFETY: a plain allocation, checked by `oom`.
        let frame = match crate::ffi::oom(unsafe { ff::av_frame_alloc() }) {
            Ok(f) => f,
            Err(e) => {
                let mut ctx = ctx;
                // SAFETY: allocated above, freed once (no encoder owns it yet).
                unsafe { ff::avcodec_free_context(&mut ctx) };
                return Err(e);
            }
        };
        // (Out of memory here: the context and frame freed too.)
        let pkt = match Packet::checked() {
            Ok(p) => p,
            Err(e) => {
                let (mut ctx, mut frame) = (ctx, frame);
                // SAFETY: allocated above, freed once (no encoder owns them yet).
                unsafe {
                    ff::av_frame_free(&mut frame);
                    ff::avcodec_free_context(&mut ctx);
                }
                return Err(e);
            }
        };
        let enc = AacEncoder {
            ctx,
            frame,
            pkt,
            fifo: [Vec::new(), Vec::new()],
            next_pts: 0,
            synced: false,
            refused: 0,
            said: idn_open_protocol::log::Throttle::new(REFUSED_LOG_EVERY),
            rate,
        };
        // SAFETY: `ctx`, `frame` and `pkt` were allocated above (null-checked) and are ours; the
        // context is set up before it is opened, and read through the pointer after.
        unsafe {
            let c = &mut *ctx;
            c.sample_fmt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
            c.sample_rate = rate as c_int;
            ff::av_channel_layout_default(&mut c.ch_layout, 2);
            c.bit_rate = kbps as i64 * 1000;
            c.time_base = ff::AVRational {
                num: 1,
                den: rate as c_int,
            };
            if global_header {
                c.flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as c_int;
            }
            check(
                ff::avcodec_open2(ctx, codec, ptr::null_mut()),
                "opening AAC",
            )?;
            let f = &mut *frame;
            f.format = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int;
            // Read through the pointer: avcodec_open2 wrote the context after `c` was taken.
            f.nb_samples = (*ctx).frame_size;
            f.sample_rate = rate as c_int;
            ff::av_channel_layout_default(&mut f.ch_layout, 2);
            check(ff::av_frame_get_buffer(frame, 0), "audio frame")?;
        }
        Ok(enc)
    }

    pub fn parameters(&self) -> io::Result<Params> {
        Params::from_context(self.ctx)
    }

    /// Lines the sample clock up with `pts` (samples, where the next pushed sample
    /// belongs by the source's own timestamps): the first time, and again only when the
    /// two have drifted apart by more than `tolerance` samples (a source restart or a
    /// gap). In between, the count of samples pushed is the clock, so timestamp jitter
    /// never makes it jump.
    pub fn sync_to(&mut self, pts: i64, tolerance: i64) {
        let next_in = self.next_pts + self.fifo[0].len() as i64;
        if !self.synced || (next_in - pts).abs() > tolerance {
            self.next_pts = pts - self.fifo[0].len() as i64;
            self.synced = true;
        }
    }

    /// Whether the sample clock has been lined up yet ([`sync_to`](Self::sync_to),
    /// [`align`](Self::align)): before that [`drift`](Self::drift) says nothing.
    pub fn synced(&self) -> bool {
        self.synced
    }

    /// How far the sample clock is ahead of `pts` (samples, where the next pushed sample
    /// belongs by its timestamp).
    pub fn drift(&self, pts: i64) -> i64 {
        self.next_pts + self.fifo[0].len() as i64 - pts
    }

    /// Lines the next pushed sample up with `pts` exactly, never going back on what is
    /// queued or encoded: sound that comes late against the count is preceded by silence
    /// (up to [`FILL_MOST_S`]; more, the clock jumps), early sound loses its first samples, and
    /// how many is returned (to skip from the next push). For the first sound, and sound
    /// after silence was filled in.
    pub fn align(&mut self, pts: i64) -> usize {
        let queued = self.fifo[0].len() as i64;
        let next_in = self.next_pts + queued;
        if !self.synced || pts - next_in > FILL_MOST_S * self.rate as i64 {
            self.next_pts = pts - queued;
            self.synced = true;
            0
        } else if pts > next_in {
            for f in &mut self.fifo {
                f.resize(f.len() + (pts - next_in) as usize, 0.0);
            }
            0
        } else {
            (next_in - pts) as usize
        }
    }

    /// Where the next pushed sample goes (pts, in samples); `None` before the sample clock
    /// was lined up.
    pub fn next_in(&self) -> Option<i64> {
        self.synced
            .then(|| self.next_pts + self.fifo[0].len() as i64)
    }

    /// How many samples the frame being filled still takes (0: none is begun).
    pub fn left_in_frame(&self) -> usize {
        // SAFETY: our open context.
        let n = (unsafe { (*self.ctx).frame_size } as usize).max(1);
        (n - self.fifo[0].len() % n) % n
    }

    /// Puts the next pushed sample at `pts`, whatever was before it. Samples of a frame
    /// begun would move with it: fill that first ([`left_in_frame`](Self::left_in_frame)).
    pub fn jump_to(&mut self, pts: i64) {
        self.next_pts = pts - self.fifo[0].len() as i64;
        self.synced = true;
    }

    /// The end of a file: what is left (padded with silence to a frame) encoded, and the
    /// packets the encoder still holds.
    pub fn finish(&mut self) -> io::Result<Vec<(Vec<u8>, i64)>> {
        // SAFETY: our open context.
        let n = (unsafe { (*self.ctx).frame_size } as usize).max(1);
        let left = self.fifo[0].len() % n;
        let mut out = if left > 0 {
            let pad = vec![0.0f32; n - left];
            self.push(&[&pad[..], &pad[..]])?
        } else {
            Vec::new()
        };
        // SAFETY: our open encoder; a null frame asks it to finish.
        let r = unsafe { ff::avcodec_send_frame(self.ctx, ptr::null()) };
        let sent = if r == ff::AVERROR_EOF {
            Ok(r)
        } else {
            check(r, "AAC")
        };
        // (What was made is given in any case: an error here left it all out.)
        match sent.and_then(|_| self.receive(&mut out)) {
            Err(e) if out.is_empty() => Err(e),
            Err(e) => {
                self.said
                    .log(&format!("sound: the AAC encoder's last frame: {e}"), "such");
                Ok(out)
            }
            Ok(()) => Ok(out),
        }
    }

    /// The packets the encoder has ready, added to `out`.
    fn receive(&mut self, out: &mut Vec<(Vec<u8>, i64)>) -> io::Result<()> {
        loop {
            // SAFETY: our open encoder and our packet.
            let r = unsafe { ff::avcodec_receive_packet(self.ctx, self.pkt.0) };
            if r == EAGAIN || r == ff::AVERROR_EOF {
                return Ok(());
            }
            check(r, "AAC")?;
            // SAFETY: the packet just received, copied out before it is unreferenced.
            unsafe {
                let data = crate::ffi::packet_bytes(self.pkt.0);
                let pts = (*self.pkt.0).pts;
                ff::av_packet_unref(self.pkt.0);
                if !data.is_empty() {
                    out.push((data, pts));
                }
            }
        }
    }

    /// Takes planar samples (one channel is doubled; more than two: the first two) and
    /// returns AAC packets: (data, pts in samples). A sample that is no number is silence.
    /// A frame the encoder refuses is left out; an error only once it refuses
    /// [`REFUSED_MOST`] one after another.
    pub fn push<C: AsRef<[f32]>>(&mut self, channels: &[C]) -> io::Result<Vec<(Vec<u8>, i64)>> {
        let (l, r) = match channels {
            [] => return Ok(Vec::new()),
            [m] => (m, m),
            [l, r, ..] => (l, r),
        };
        // Both channels take exactly the left's length (the right cut or padded): the
        // copy below reads `n` samples from each, and a shorter right channel read past
        // its end.
        let (l, r) = (l.as_ref(), r.as_ref());
        let held = self.fifo[0].len();
        self.fifo[0].extend_from_slice(l);
        self.fifo[1].extend(
            r.iter()
                .copied()
                .chain(std::iter::repeat(0.0))
                .take(l.len()),
        );
        // (The encoder refuses a whole frame for one such sample, and those that overlap it.)
        for f in &mut self.fifo {
            idn_common::pcm::clean(&mut f[held..]);
        }
        // SAFETY: our open context.
        let n = (unsafe { (*self.ctx).frame_size } as usize).max(1);
        let mut out = Vec::new();
        let mut broken = None;
        while self.fifo[0].len() >= n {
            // SAFETY: our frame, made writable, holds `frame_size` (n) samples in each of its two
            // planes; both fifos hold at least n.
            unsafe {
                check(ff::av_frame_make_writable(self.frame), "audio frame")?;
                for ch in 0..2 {
                    let dst = (*self.frame).data[ch] as *mut f32;
                    ptr::copy_nonoverlapping(self.fifo[ch].as_ptr(), dst, n);
                }
                (*self.frame).pts = self.next_pts;
            }
            for f in &mut self.fifo {
                f.drain(..n);
            }
            self.next_pts += n as i64;
            // SAFETY: our open encoder and our frame.
            let r = unsafe { ff::avcodec_send_frame(self.ctx, self.frame) };
            // (A refused frame costs itself only: the packets made before it in this call
            // went with it, and a file's conversion ended there.)
            match check(r, "AAC").and_then(|_| self.receive(&mut out)) {
                Ok(()) => (self.refused, broken) = (0, None),
                Err(e) => {
                    self.refused = self.refused.saturating_add(1);
                    self.said
                        .log(&format!("sound: a frame left out: {e}"), "left out");
                    broken = (self.refused >= REFUSED_MOST).then_some(e);
                }
            }
        }
        match broken {
            Some(e) if out.is_empty() => Err(e),
            _ => Ok(out),
        }
    }
}

/// Network I/O gives up when this deadline (ms since `epoch`) passes: a dead server
/// never blocks a writer for good.
struct Deadline {
    epoch: Instant,
    at_ms: AtomicU64,
    /// Ends whatever is waited for or written, once set ([`Muxer::stop_when`]).
    stop: OnceLock<Arc<AtomicBool>>,
}

unsafe extern "C" fn interrupt(opaque: *mut c_void) -> c_int {
    // SAFETY: `opaque` is the Muxer's Arc'd Deadline, alive as long as the context that
    // calls this.
    let d = unsafe { &*(opaque as *const Deadline) };
    c_int::from(
        d.epoch.elapsed().as_millis() as u64 > d.at_ms.load(Ordering::Relaxed)
            || d.stop.get().is_some_and(|s| s.load(Ordering::Relaxed)),
    )
}

/// A stream to describe to a muxer: its parameters and packet time base.
pub struct StreamSpec<'a> {
    pub params: &'a Params,
    pub time_base: (i32, i32),
    /// Pictures: their rate, said in the file (a timecode counts in it). `None`: not said.
    pub frame_rate: Option<(u32, u32)>,
}

pub use idn_common::media_worker::SoundChapter as Chapter;

/// What a file says of itself beside its streams ([`Muxer::open_described`]).
#[derive(Default)]
pub struct About<'a> {
    /// Its tags (`title`, `artist`, …).
    pub tags: &'a [(String, String)],
    /// The tags on its first stream as well (Ogg keeps them there).
    pub on_stream: bool,
    /// Its chapters, in the container's own way (one that has none leaves them out).
    pub chapters: &'a [Chapter],
    /// Ends whatever is waited for or written once set, opening the file too.
    pub stop: Option<Arc<AtomicBool>>,
}

/// `key` = `value` put in a dictionary of FFmpeg's (a NUL in either is left out).
fn set_tag(d: &mut *mut ff::AVDictionary, key: &str, value: &str) -> io::Result<()> {
    let c = |s: &str| CString::new(s.replace('\0', "")).map_err(io::Error::other);
    let (k, v) = (c(key)?, c(value)?);
    // SAFETY: a dictionary (or null, made then) of the caller's; both strings are copied.
    check(
        unsafe { ff::av_dict_set(d, k.as_ptr(), v.as_ptr(), 0) },
        "tags",
    )
    .map(|_| ())
}

/// `chapters` given to `oc`, which owns them from then on.
///
/// # Safety
/// `oc` is a live output context without chapters, its header not written yet.
unsafe fn set_chapters(oc: *mut ff::AVFormatContext, chapters: &[Chapter]) -> io::Result<()> {
    if chapters.is_empty() {
        return Ok(());
    }
    // SAFETY: FFmpeg's own zeroed allocations, checked for null; the list has room for all
    // of them, and `nb_chapters` counts only those in it: `avformat_free_context` frees
    // them, their tags and the list.
    unsafe {
        let room = chapters.len() * size_of::<*mut ff::AVChapter>();
        (*oc).chapters = crate::ffi::oom(ff::av_mallocz(room))? as *mut *mut ff::AVChapter;
        for (i, c) in chapters.iter().enumerate() {
            let made = crate::ffi::oom(ff::av_mallocz(size_of::<ff::AVChapter>()))?;
            let made = made as *mut ff::AVChapter;
            *(*oc).chapters.add(i) = made;
            (*oc).nb_chapters += 1;
            (*made).id = i as _;
            (*made).time_base = ff::AVRational { num: 1, den: 1000 };
            (*made).start = c.start_ms;
            (*made).end = c.end_ms;
            set_tag(&mut (*made).metadata, "title", &c.name)?;
        }
    }
    Ok(())
}

/// An open muxer writing to a file or a network URL.
pub struct Muxer {
    oc: *mut ff::AVFormatContext,
    deadline: Arc<Deadline>,
    time_bases: Vec<ff::AVRational>,
    pkt: Packet,
    header: bool,
}

// SAFETY: the context and packet are its own, used through &mut self only.
unsafe impl Send for Muxer {}

impl Drop for Muxer {
    fn drop(&mut self) {
        // SAFETY: our context from `open`: the trailer only after a header, its I/O closed if it
        // opened one, then freed once.
        unsafe {
            if self.header {
                self.extend(Duration::from_secs(3));
                ff::av_write_trailer(self.oc);
            }
            if !(*self.oc).oformat.is_null()
                && (*(*self.oc).oformat).flags & ff::AVFMT_NOFILE as c_int == 0
            {
                ff::avio_closep(&mut (*self.oc).pb);
            }
            ff::avformat_free_context(self.oc);
        }
    }
}

impl Muxer {
    /// Opens `url` as `format` (`flv`, `mpegts`, `mp4`, `matroska`) with these streams
    /// and options, writing the header with `tags` (the file's own metadata, by FFmpeg's
    /// names); network operations wait at most `timeout`.
    #[cfg(test)]
    pub fn open(
        format: &str,
        url: &str,
        streams: &[StreamSpec],
        options: &[(&str, &str)],
        timeout: Duration,
    ) -> io::Result<Self> {
        Muxer::open_described(format, url, streams, options, timeout, &About::default())
    }

    /// As [`open`](Self::open), for a file with tags and chapters.
    pub fn open_described(
        format: &str,
        url: &str,
        streams: &[StreamSpec],
        options: &[(&str, &str)],
        timeout: Duration,
        about: &About,
    ) -> io::Result<Self> {
        let (f, u) = (
            CString::new(format).unwrap(),
            CString::new(url).map_err(io::Error::other)?,
        );
        let mut oc = ptr::null_mut();
        check(
            // SAFETY: an out pointer of ours and NUL-terminated strings; the result is checked.
            unsafe {
                ff::avformat_alloc_output_context2(&mut oc, ptr::null(), f.as_ptr(), u.as_ptr())
            },
            "output format",
        )?;
        let deadline = Arc::new(Deadline {
            epoch: Instant::now(),
            at_ms: AtomicU64::new(0),
            stop: OnceLock::new(),
        });
        // (Checked: an unchecked one was used as a null packet when out of memory.)
        let pkt = match Packet::checked() {
            Ok(p) => p,
            Err(e) => {
                // SAFETY: the context allocated above, freed once (no Muxer owns it yet).
                unsafe { ff::avformat_free_context(oc) };
                return Err(e);
            }
        };
        let mut m = Muxer {
            oc,
            deadline,
            time_bases: Vec::new(),
            pkt,
            header: false,
        };
        m.extend(timeout);
        if let Some(stop) = &about.stop {
            m.stop_when(stop.clone());
        }
        // SAFETY: `oc` allocated above and owned by `m` (freed on every early return); the
        // interrupt's opaque is `m.deadline`, kept with it; streams indexed below `nb_streams`.
        unsafe {
            (*oc).interrupt_callback = ff::AVIOInterruptCB {
                callback: Some(interrupt),
                opaque: Arc::as_ptr(&m.deadline) as *mut c_void,
            };
            for s in streams {
                let st = ff::avformat_new_stream(oc, ptr::null());
                if st.is_null() {
                    return Err(io::Error::other("out of memory"));
                }
                check(
                    ff::avcodec_parameters_copy((*st).codecpar, s.params.0),
                    "stream",
                )?;
                (*st).time_base = ff::AVRational {
                    num: s.time_base.0,
                    den: s.time_base.1,
                };
                (*st).sample_aspect_ratio = (*(*st).codecpar).sample_aspect_ratio;
                if let Some((num, den)) = s.frame_rate {
                    (*st).avg_frame_rate = ff::AVRational {
                        num: num as c_int,
                        den: den as c_int,
                    };
                }
                m.time_bases.push((*st).time_base);
            }
            for (k, v) in about.tags {
                set_tag(&mut (*oc).metadata, k, v)?;
                if about.on_stream && !streams.is_empty() {
                    set_tag(&mut (**(*oc).streams).metadata, k, v)?;
                }
            }
            set_chapters(oc, about.chapters)?;
            let mut opts: *mut ff::AVDictionary = ptr::null_mut();
            for (k, v) in options {
                let (k, v) = (CString::new(*k).unwrap(), CString::new(*v).unwrap());
                ff::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            }
            if (*(*oc).oformat).flags & ff::AVFMT_NOFILE as c_int == 0 {
                let r = ff::avio_open2(
                    &mut (*oc).pb,
                    u.as_ptr(),
                    ff::AVIO_FLAG_WRITE as c_int,
                    &(*oc).interrupt_callback,
                    &mut opts,
                );
                if r < 0 {
                    ff::av_dict_free(&mut opts);
                    return Err(err(r, &format!("opening {}", redact(url))));
                }
            }
            let r = ff::avformat_write_header(oc, &mut opts);
            ff::av_dict_free(&mut opts);
            check(r, "writing the header")?;
            // The muxer may change the time bases.
            for (i, tb) in m.time_bases.iter_mut().enumerate() {
                *tb = (**(*oc).streams.add(i)).time_base;
            }
        }
        m.header = true;
        Ok(m)
    }

    /// From now on its writing ends once `stop` is set (a write or the trailer under way
    /// too, `+faststart`'s rewrite of the whole file with it): an error.
    pub fn stop_when(&self, stop: Arc<AtomicBool>) {
        let _ = self.deadline.stop.set(stop);
    }

    /// The file given up: closed as it is, no trailer written.
    pub fn give_up(mut self) {
        self.header = false;
    }

    fn extend(&self, by: Duration) {
        let at = self.deadline.epoch.elapsed() + by;
        self.deadline
            .at_ms
            .store(at.as_millis() as u64, Ordering::Relaxed);
    }

    /// Writes one packet of stream `index`, its times in `tb` units.
    /// Writes a packet: its time `pts` and length `duration`, both in `tb`. The length
    /// matters in a fragmented MP4: a fragment's last packet is as long as it says (a
    /// guess there put a hole of 3-17 ms after a recording's first sound packet, its
    /// sound then played early by players that follow the sample order).
    #[allow(clippy::too_many_arguments)]
    pub fn write(
        &mut self,
        index: usize,
        data: &[u8],
        pts: i64,
        duration: i64,
        tb: (i32, i32),
        keyframe: bool,
        timeout: Duration,
    ) -> io::Result<()> {
        self.extend(timeout);
        // SAFETY: our packet, filled with `data` (length checked), on our open muxer; `index`
        // is checked against our streams by `time_bases[index]` before the write.
        unsafe {
            let p = self.pkt.0;
            crate::ffi::fill_packet(p, data, "packet")?;
            (*p).stream_index = index as c_int;
            (*p).pts = pts;
            (*p).dts = pts;
            (*p).duration = duration.max(0);
            if keyframe {
                (*p).flags |= ff::AV_PKT_FLAG_KEY as c_int;
            }
            ff::av_packet_rescale_ts(
                p,
                ff::AVRational {
                    num: tb.0,
                    den: tb.1,
                },
                self.time_bases[index],
            );
            // Takes the packet's data.
            let r = ff::av_interleaved_write_frame(self.oc, p);
            check(r, "writing")?;
        }
        Ok(())
    }

    /// Writes an encoder's packet of stream `index` as it is, its times in `tb` units: what
    /// it carries beside its data (how much of the last frame is padding, a header made
    /// again at the end) goes with it. The packet is empty after.
    pub(crate) fn write_packet(
        &mut self,
        index: usize,
        pkt: &mut Packet,
        tb: (i32, i32),
        timeout: Duration,
    ) -> io::Result<()> {
        self.extend(timeout);
        let from = ff::AVRational {
            num: tb.0,
            den: tb.1,
        };
        let to = self.time_bases[index];
        // SAFETY: the caller's packet, on our open muxer, which takes its reference; `index`
        // is one of our streams (checked by `time_bases[index]`).
        unsafe {
            (*pkt.0).stream_index = index as c_int;
            ff::av_packet_rescale_ts(pkt.0, from, to);
            check(ff::av_interleaved_write_frame(self.oc, pkt.0), "writing")?;
        }
        Ok(())
    }

    /// Writes the trailer and closes the file, waiting at most `timeout` (an MP4's index is
    /// written here, and `+faststart` rewrites the whole file), and says whether the file
    /// was finished. Dropping a muxer does the same in 3 s but can't say: a file that must
    /// be whole is finished with this.
    pub fn finish(mut self, timeout: Duration) -> io::Result<()> {
        if !self.header {
            return Err(io::Error::other(
                "finishing a file whose header wasn't written",
            ));
        }
        // (Drop doesn't write the trailer again, and its close of a closed file does nothing.)
        self.header = false;
        self.extend(timeout);
        // SAFETY: our context from `open`, its header written: the trailer once, then its
        // I/O closed if it opened one (`avio_closep` nulls `pb`); Drop frees the context.
        let (trailer, close) = unsafe {
            let trailer = ff::av_write_trailer(self.oc);
            let close = if !(*self.oc).oformat.is_null()
                && (*(*self.oc).oformat).flags & ff::AVFMT_NOFILE as c_int == 0
            {
                ff::avio_closep(&mut (*self.oc).pb)
            } else {
                0
            };
            (trailer, close)
        };
        let late = self.deadline.epoch.elapsed().as_millis() as u64
            > self.deadline.at_ms.load(Ordering::Relaxed);
        if late && (trailer < 0 || close < 0) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("finishing the file: not done in {} s", timeout.as_secs()),
            ));
        }
        check(trailer, "writing the trailer")?;
        check(close, "closing the file")?;
        Ok(())
    }
}

/// A URL with any stream key, passphrase or login hidden, for logs and status: the one
/// redaction for outputs (the gateway's targets) and inputs (an ingest's address).
pub fn redact(url: &str) -> String {
    url_masked(
        url,
        &UrlMask {
            mark: "•••",
            keep_user: false,
            query_keys: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn keys_are_hidden() {
        assert_eq!(
            redact("rtmp://a.rtmp.youtube.com/live2/abcd-efgh"),
            "rtmp://a.rtmp.youtube.com/live2/•••"
        );
        assert_eq!(
            redact("rtmps://live-api-s.facebook.com:443/rtmp/FB-123?s_bl=1"),
            "rtmps://live-api-s.facebook.com:443/rtmp/•••?•••"
        );
        assert_eq!(
            redact("srt://ingest.example:9000?streamid=secret&passphrase=x"),
            "srt://ingest.example:9000?•••"
        );
        assert_eq!(redact("/tmp/service.mp4"), "/tmp/service.mp4");
        // A path of one part: it may be the key.
        assert_eq!(redact("rtmp://h/KEY"), "rtmp://h/•••");
        // A scheme in capitals, and a slash after the key.
        assert_eq!(redact("RTMP://h/app/key/"), "RTMP://h/app/•••/");
        assert_eq!(
            redact("rtmp://user:pass@host/app/key"),
            "rtmp://•••@host/app/•••"
        );
        // Ingest addresses (an input that can't be opened shows its address).
        assert_eq!(
            redact("rtsp://admin:pw@cam.local:554/stream1"),
            "rtsp://•••@cam.local:554/stream1"
        );
        assert_eq!(
            redact("srt://host:9000?mode=caller&passphrase=longsecret"),
            "srt://host:9000?•••"
        );
    }
}

#[cfg(test)]
mod aac_tests {
    use super::*;

    /// Channels of different lengths (an `AudioBlock` is the caller's to make): no read
    /// past the shorter one, and the channels stay in step.
    #[test]
    fn uneven_channels_are_evened() {
        let Ok(mut e) = AacEncoder::open(48_000, 128, false) else {
            idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
            return;
        };
        let _ = e.push(&[vec![0.1f32; 4096], vec![0.1f32; 10]]).unwrap();
        let _ = e.push(&[vec![0.1f32; 100], vec![0.1f32; 5000]]).unwrap();
        assert_eq!(e.fifo[0].len(), e.fifo[1].len());
    }

    /// Ten frames of a quiet tone and its packets with the encoder's last ones, `spoil`
    /// done to the first 2,000 samples before they go in.
    fn encoded(e: &mut AacEncoder, spoil: impl Fn(&mut [f32])) -> Vec<(Vec<u8>, i64)> {
        let mut x: Vec<f32> = (0..10 * 1024)
            .map(|i| 0.3 * (i as f32 * 0.06).sin())
            .collect();
        spoil(&mut x[..2000]);
        let mut out = e.push(&[&x[..2500], &x[..2500]]).unwrap();
        out.extend(e.push(&[&x[2500..], &x[2500..]]).unwrap());
        out.extend(e.finish().unwrap());
        out
    }

    /// A sample that is no number, or infinite, is encoded as silence: every packet comes,
    /// the same as with a 0 in its place.
    #[test]
    fn a_sample_that_is_no_number_costs_no_frame() {
        for bad in [f32::NAN, f32::INFINITY] {
            let open = || AacEncoder::open(48_000, 128, false);
            let (Ok(mut a), Ok(mut b)) = (open(), open()) else {
                idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
                return;
            };
            let clean = encoded(&mut a, |x| x[1500] = 0.0);
            let got = encoded(&mut b, |x| x[1500] = bad);
            assert!(clean.len() >= 10, "{}", clean.len());
            assert_eq!(b.refused, 0);
            let times = |p: &[(Vec<u8>, i64)]| p.iter().map(|p| p.1).collect::<Vec<_>>();
            assert_eq!(times(&got), times(&clean));
            assert!(got == clean, "{bad}: another sound");
        }
    }

    /// A frame the encoder refuses is left out alone: the frames before and after it in the
    /// same call are given.
    #[test]
    fn a_refused_frame_costs_itself_only() {
        let Ok(mut e) = AacEncoder::open(48_000, 128, false) else {
            idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
            return;
        };
        // (Put past the cleaning, among what waits for a full frame.)
        let x = vec![0.1f32; 1000];
        let mut got = e.push(&[&x, &x]).unwrap();
        e.fifo[0].resize(8 * 1024, 0.1);
        e.fifo[1].resize(8 * 1024, 0.1);
        e.fifo[0][3 * 1024 + 7] = f32::NAN;
        got.extend(e.push(&[&x, &x]).unwrap());
        got.extend(e.finish().unwrap());
        let times: Vec<i64> = got.iter().map(|p| p.1).collect();
        println!("{times:?}");
        // (Which frames are refused is FFmpeg's to say: those that overlap the sample.)
        assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
        assert!(times.len() >= 6, "{times:?}");
    }

    /// Sound that begins 0.9 s after the track's start is preceded by silence from there;
    /// a clock not started yet begins with the sound.
    #[test]
    fn late_first_sound_is_preceded_by_silence() {
        let open = || AacEncoder::open(48_000, 128, false);
        let (Ok(mut e), Ok(mut unstarted)) = (open(), open()) else {
            idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
            return;
        };
        e.sync_to(0, 0);
        assert_eq!(e.align(43_200), 0);
        assert_eq!((e.next_pts, e.fifo[0].len()), (0, 43_200));
        assert!(e.fifo[0].iter().all(|v| *v == 0.0));
        assert_eq!(e.drift(43_200), 0);

        assert_eq!(unstarted.align(43_200), 0);
        assert_eq!((unstarted.next_pts, unstarted.fifo[0].len()), (43_200, 0));
    }
}
