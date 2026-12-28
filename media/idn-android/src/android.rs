//! Android's own parts: MediaCodec decoding H.264/HEVC straight to the app's Surface,
//! each picture released at its moment (`releaseOutputBufferAtTime`), and AAudio playing
//! the sound on the device's output (HDMI), timed against the same clock. A screen
//! turned on its side gets the picture turned by the decoder itself (`rotation-degrees`,
//! for Surface output), from the next keyframe after the turn changes.

use crate::clock;
use crate::decode_queue::{Pending, Queue, Release, Step};
use crate::keepup::DecoderLoad;
use crate::player::{AudioOut, VideoOut};
use crate::sound::{self, Fit};
use crate::thumb::Planes420;
use idn_common::sync::LockOk as _;
use idn_open_protocol::codec::Codec;
use idn_open_protocol::input::CompressedVideo;
use ndk::audio::{
    AudioContentType, AudioFormat, AudioPerformanceMode, AudioStream, AudioStreamBuilder,
    AudioUsage, Clockid,
};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    MediaFormat,
};
use ndk::native_window::NativeWindow;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn mime(c: Codec) -> &'static str {
    match c {
        Codec::H264 => "video/avc",
        Codec::Hevc => "video/hevc",
        Codec::Av1 => "video/av01",
    }
}

/// The codecs this device has a decoder for (asked when the app didn't say).
pub fn probe_codecs() -> Vec<Codec> {
    [Codec::Hevc, Codec::H264]
        .into_iter()
        .filter(|c| MediaCodec::from_decoder_type(mime(*c)).is_some())
        .collect()
}

/// Per-chip decoder settings, by the decoder's name: the keys that make a vendor's
/// decoder hand pictures out as soon as they are decoded (no reordering wait). Filled in
/// as each chip family is tested (one device each); the standard `low-latency` key
/// goes to every decoder.
const LOW_LATENCY_KEYS: &[(&str, &[&str])] = &[
    // Qualcomm Snapdragon (Codec2 and OMX names).
    (
        "c2.qti.",
        &[
            "vendor.qti-ext-dec-low-latency.enable",
            "vendor.qti-ext-dec-picture-order.enable",
        ],
    ),
    (
        "OMX.qcom.",
        &[
            "vendor.qti-ext-dec-low-latency.enable",
            "vendor.qti-ext-dec-picture-order.enable",
        ],
    ),
];

/// A decoder open on the Surface.
struct Open {
    codec: MediaCodec,
    which: Codec,
    size: (u32, u32),
    /// The turn it was configured with (clockwise degrees).
    rotation: u16,
    /// The decoder's name (`c2.vendor.hevc.decoder`).
    name: String,
    /// The access units in the decoder.
    pending: Pending,
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = self.codec.stop();
    }
}

#[derive(Default)]
struct Inner {
    window: Option<NativeWindow>,
    open: Option<Open>,
    /// What waits for the decoder, and the rules it goes by.
    queue: Queue,
    errors: u64,
    /// The name of the decoder last opened.
    name: Option<String>,
    /// The size the decoder says it puts out, cropped (it may differ from the header's).
    out_size: Option<(u32, u32)>,
    /// The feed's latest keyframe (its codec, size, access unit): a thumbnail's picture
    /// where the screen can't be read back. (The one that went to the decoder, shared.)
    last_key: Option<(Codec, (u32, u32), Arc<Vec<u8>>)>,
    /// The turn asked for (clockwise: 0, 90, 180, 270): a decoder opened with another
    /// one is opened again at the next keyframe.
    rotation: u16,
}

// SAFETY: an AMediaCodec may be called from any thread, one call at a time (Android's
// NDK media docs); every use of `Inner` is behind the `Video` mutex.
unsafe impl Send for Inner {}

/// The decoder and the Surface: shared between the player and the app's Surface changes.
#[derive(Clone, Default)]
pub struct Video(Arc<Mutex<Inner>>);

impl Video {
    /// The app's Surface (or none: it went). A decoder open goes on the new one; with no
    /// Surface the decoder closes (Android takes the old one away). The same Surface
    /// again (a relayout) changes nothing.
    pub fn set_window(&self, window: Option<NativeWindow>) {
        let mut g = self.0.lock_ok();
        let same = match (&window, &g.window) {
            (Some(a), Some(b)) => a.ptr() == b.ptr(),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        match (&window, &g.open) {
            (Some(w), Some(o)) => {
                if o.codec.set_output_surface(w).is_err() {
                    g.open = None;
                    g.queue.need_key();
                }
            }
            (None, _) => {
                g.open = None;
                g.queue.surface_gone();
            }
            _ => {}
        }
        g.window = window;
    }
}

/// A decoder for `which` and the format it is configured with, at `size`.
fn decoder(which: Codec, size: (u32, u32)) -> io::Result<(MediaCodec, MediaFormat)> {
    let codec = MediaCodec::from_decoder_type(mime(which))
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no decoder for it"))?;
    let mut f = MediaFormat::new();
    f.set_str("mime", mime(which));
    f.set_i32("width", size.0 as i32);
    f.set_i32("height", size.1 as i32);
    Ok((codec, f))
}

/// `bytes` copied into the decoder's next free input buffer and queued (presentation
/// time `us`, `flags`), waiting up to `wait` for one. `Ok(false)`: none was free.
fn queue(
    codec: &MediaCodec,
    bytes: &[u8],
    us: u64,
    flags: u32,
    wait: Duration,
) -> io::Result<bool> {
    match codec.dequeue_input_buffer(wait).map_err(io::Error::other)? {
        DequeuedInputBufferResult::Buffer(mut b) => {
            let buf = b.buffer_mut();
            if buf.len() < bytes.len() {
                return Err(io::Error::other(
                    "an access unit larger than the decoder's buffer",
                ));
            }
            // SAFETY: `buf` holds at least `bytes.len()` bytes (checked above).
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    buf.as_mut_ptr() as *mut u8,
                    bytes.len(),
                );
            }
            codec
                .queue_input_buffer(b, 0, bytes.len(), us, flags)
                .map_err(io::Error::other)?;
            Ok(true)
        }
        DequeuedInputBufferResult::TryAgainLater => Ok(false),
    }
}

/// A decoder on `window`, its pictures turned `rotation` degrees clockwise.
fn open(window: &NativeWindow, which: Codec, size: (u32, u32), rotation: u16) -> io::Result<Open> {
    let (codec, mut f) = decoder(which, size)?;
    // Turned on the way to the Surface (the decoder's own output stays as received).
    if rotation != 0 {
        f.set_i32("rotation-degrees", rotation as i32);
    }
    // Real time, and pictures out as soon as decoded.
    f.set_i32("priority", 0);
    f.set_i32("low-latency", 1);
    let name = codec.name().unwrap_or_default();
    for (prefix, keys) in LOW_LATENCY_KEYS {
        if name.starts_with(prefix) {
            for k in *keys {
                f.set_i32(k, 1);
            }
        }
    }
    codec
        .configure(&f, Some(window), MediaCodecDirection::Decoder)
        .map_err(io::Error::other)?;
    codec.start().map_err(io::Error::other)?;
    let name = name.to_string();
    Ok(Open {
        codec,
        which,
        size,
        rotation,
        name,
        pending: Pending::default(),
    })
}

/// The picture size a decoder's output format says, cropped (1920×1088 coded is
/// 1920×1080 shown).
fn shown_size(f: &MediaFormat) -> Option<(u32, u32)> {
    let crop = (
        f.i32("crop-left"),
        f.i32("crop-top"),
        f.i32("crop-right"),
        f.i32("crop-bottom"),
    );
    let (w, h) = match crop {
        (Some(l), Some(t), Some(r), Some(b)) if r >= l && b >= t => (r - l + 1, b - t + 1),
        _ => (f.i32("width")?, f.i32("height")?),
    };
    (w > 0 && h > 0).then_some((w as u32, h as u32))
}

impl Inner {
    /// Gives the decoder the access units whose time has come (synced: `DECODE_AHEAD`
    /// before their moment; else at once), as far as it has free input buffers. Never
    /// waits.
    fn feed(&mut self) -> io::Result<()> {
        let now = clock::now_ns();
        while self.queue.due(now).is_some() {
            let Some(window) = self.window.clone() else {
                self.queue.clear();
                return Ok(());
            };
            let on = self.open.as_ref().map(|o| (o.which, o.size, o.rotation));
            match self.queue.step(on, self.rotation) {
                Some(Step::Feed) => {}
                Some(Step::Open(codec, size)) => {
                    self.open = None;
                    match open(&window, codec, size, self.rotation) {
                        Ok(o) => {
                            self.name = Some(o.name.clone());
                            self.open = Some(o);
                            self.queue.opened();
                        }
                        Err(e) => {
                            self.queue.failed();
                            self.errors += 1;
                            return Err(e);
                        }
                    }
                    self.out_size = None;
                }
                Some(Step::Dropped) => continue,
                None => break,
            }
            self.queue.offered(now);
            let Some(w) = self.queue.due(now) else {
                break;
            };
            let o = self.open.as_mut().expect("open");
            match queue(&o.codec, &w.data, w.us, 0, Duration::ZERO) {
                Ok(true) => self.queue.fed(&mut o.pending),
                // Full: the rest waits for its pictures to come out.
                Ok(false) => break,
                Err(e) => {
                    self.queue.failed();
                    self.errors += 1;
                    self.open = None;
                    self.queue.need_key();
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// The decoded pictures ready now, each released at its moment (dropped when late;
    /// at once when unsynced). Never waits.
    fn drain(&mut self) {
        let Some(o) = self.open.as_mut() else {
            return;
        };
        let now = clock::now_ns();
        loop {
            match o.codec.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(b)) => {
                    let us = b.info().presentation_time_us() as u64;
                    let r = match self.queue.release(&mut o.pending, us, now) {
                        Release::Late => o.codec.release_output_buffer(b, false),
                        Release::At(ns) => o.codec.release_output_buffer_at_time(b, ns),
                        Release::Now => o.codec.release_output_buffer(b, true),
                    };
                    if r.is_err() {
                        self.errors += 1;
                        self.open = None;
                        self.queue.need_key();
                        return;
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    if let Some(sz) = shown_size(&o.codec.output_format()) {
                        self.out_size = Some(sz);
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => return,
                Err(_) => {
                    self.errors += 1;
                    self.open = None;
                    self.queue.need_key();
                    return;
                }
            }
        }
    }
}

impl VideoOut for Video {
    fn frame(&mut self, mut v: CompressedVideo) -> io::Result<()> {
        let mut g = self.0.lock_ok();
        if g.window.is_none() {
            // (Not dropped: nothing to show it on, `has_surface`.)
            g.queue.no_surface();
            return Ok(());
        }
        let data = Arc::new(std::mem::take(&mut v.data));
        if v.keyframe {
            g.last_key = Some((v.codec, (v.header.width, v.header.height), data.clone()));
        }
        let g = &mut *g;
        let at = v.present_at.map(clock::mono_ns);
        let pending = g.open.as_ref().map(|o| &o.pending);
        if !g.queue.take_shared(&v, data, at, pending, clock::now_ns()) {
            return Ok(());
        }
        let r = g.feed();
        g.drain();
        r
    }

    fn poll(&mut self) -> Option<((u32, u32), u16)> {
        let mut g = self.0.lock_ok();
        let _ = g.feed();
        g.drain();
        let size = g.out_size.or(g.open.as_ref().map(|o| o.size))?;
        let turn = g.open.as_ref().map_or(g.rotation, |o| o.rotation);
        g.queue.shown_since().then_some((size, turn))
    }

    fn rotate(&mut self, degrees: u16) {
        self.0.lock_ok().rotation = degrees;
    }

    fn reset(&mut self) {
        let mut g = self.0.lock_ok();
        g.open = None;
        g.queue.reset();
        g.last_key = None;
    }

    fn silent(&mut self) -> bool {
        let mut g = self.0.lock_ok();
        let silent = g.window.is_some() && g.open.is_some() && g.queue.silent(clock::now_ns());
        if silent {
            g.errors += 1;
            g.open = None;
            g.queue.clear();
            g.queue.need_key();
        }
        silent
    }

    fn has_surface(&self) -> bool {
        self.0.lock_ok().window.is_some()
    }

    fn counts(&self) -> (u64, u64, u64) {
        let g = self.0.lock_ok();
        (g.queue.shown, g.queue.dropped, g.errors)
    }

    fn load(&self) -> DecoderLoad {
        self.0.lock_ok().queue.load()
    }

    fn decoder_name(&self) -> Option<String> {
        self.0.lock_ok().name.clone()
    }
}

/// `color-format` values a decoder's output buffer comes in: planar (I420) and
/// semi-planar (NV12); the flexible one is NV12 on the devices that report it.
const COLOR_I420: i32 = 19;
/// `BUFFER_FLAG_END_OF_STREAM`.
const END_OF_STREAM: u32 = 4;

impl Video {
    /// A JPEG `width` pixels wide of the feed's latest keyframe, decoded once on the
    /// side (where the screen can't be read back: PixelCopy refused), turned as the
    /// screen shows it. `Err`: no keyframe yet, or the device's decoder wouldn't give it.
    pub fn snapshot(&self, width: u32) -> io::Result<Vec<u8>> {
        let ((which, size, data), turn) = {
            let g = self.0.lock_ok();
            let key = g
                .last_key
                .clone()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no picture yet"))?;
            (key, g.open.as_ref().map_or(g.rotation, |o| o.rotation))
        };
        let (picture, colours) = decode_once(which, size, &data)?;
        let picture = crate::thumb::turn_420(picture, turn);
        Ok(crate::thumb::jpeg_420(&picture, colours, width))
    }
}

/// Decodes one keyframe to 4:2:0 planes, with their colours ([`crate::thumb::colours_of`]).
fn decode_once(
    which: Codec,
    size: (u32, u32),
    data: &[u8],
) -> io::Result<(Planes420, (idn_common::jpeg::Matrix, bool))> {
    let (codec, mut f) = decoder(which, size)?;
    f.set_i32("color-format", 0x7F42_0888);
    codec
        .configure(&f, None, MediaCodecDirection::Decoder)
        .map_err(io::Error::other)?;
    codec.start().map_err(io::Error::other)?;
    let r = (|| {
        for (bytes, flags) in [(data, 0), (&[][..], END_OF_STREAM)] {
            if !queue(&codec, bytes, 0, flags, Duration::from_millis(500))? {
                return Err(io::Error::other("the decoder took no input"));
            }
        }
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < end {
            match codec
                .dequeue_output_buffer(Duration::from_millis(50))
                .map_err(io::Error::other)?
            {
                DequeuedOutputBufferInfoResult::Buffer(b) if b.info().size() > 0 => {
                    let f = codec.output_format();
                    let (w, h) = (
                        f.i32("width").unwrap_or(size.0 as i32).max(1) as usize,
                        f.i32("height").unwrap_or(size.1 as i32).max(1) as usize,
                    );
                    let stride = f
                        .i32("stride")
                        .filter(|s| *s as usize >= w)
                        .unwrap_or(w as i32) as usize;
                    let rows = f
                        .i32("slice-height")
                        .filter(|s| *s as usize >= h)
                        .unwrap_or(h as i32) as usize;
                    let (sw, sh) = shown_size(&f).map_or((w, h), |(a, b)| (a as usize, b as usize));
                    let planar = f.i32("color-format") == Some(COLOR_I420);
                    let colours =
                        crate::thumb::colours_of(f.i32("color-standard"), f.i32("color-range"));
                    let bytes = b.buffer();
                    let off = b.info().offset().max(0) as usize;
                    let r = split_420(&bytes[off.min(bytes.len())..], sw, sh, stride, rows, planar);
                    let _ = codec.release_output_buffer(b, false);
                    return r
                        .map(|planes| (planes, colours))
                        .ok_or_else(|| io::Error::other("the decoded picture was short"));
                }
                DequeuedOutputBufferInfoResult::Buffer(b) => {
                    let _ = codec.release_output_buffer(b, false);
                }
                _ => {}
            }
        }
        Err(io::Error::other("the decoder gave no picture"))
    })();
    let _ = codec.stop();
    r
}

/// The shown `w` × `h` of a 4:2:0 buffer (rows `stride` bytes, `rows` rows of Y before
/// the chroma), as separate Y, Cb, Cr planes.
fn split_420(
    b: &[u8],
    w: usize,
    h: usize,
    stride: usize,
    rows: usize,
    planar: bool,
) -> Option<Planes420> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut y = Vec::with_capacity(w * h);
    for r in 0..h {
        y.extend_from_slice(b.get(r * stride..r * stride + w)?);
    }
    let base = stride * rows;
    let (mut u, mut v) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    for r in 0..ch {
        if planar {
            let cs = stride / 2;
            let ub = base + r * cs;
            let vb = base + cs * rows.div_ceil(2) + r * cs;
            u.extend_from_slice(b.get(ub..ub + cw)?);
            v.extend_from_slice(b.get(vb..vb + cw)?);
        } else {
            let row = b.get(base + r * stride..base + r * stride + 2 * cw)?;
            for p in row.as_chunks::<2>().0 {
                u.push(p[0]);
                v.push(p[1]);
            }
        }
    }
    Some((w, h, y, u, v))
}

/// A block of sound for the output thread, from feed `generation`.
struct Block {
    stereo: Vec<f32>,
    rate: u32,
    at_ns: Option<i64>,
    generation: u64,
}

/// The device's sound output: a thread writing to an AAudio stream, opened at the feed's
/// rate (again when it changes). A stop moves the generation on: blocks of the earlier
/// feed still queued are dropped, not played.
pub struct Audio {
    tx: Option<SyncSender<Block>>,
    generation: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Blocks waiting for the output thread at most: more and the newest is dropped (the
/// thread is behind; sound catches up).
// (By count, sized for the smallest blocks a desk sends, 64 samples, over the sync's
// audio lead: about 190 at 48 kHz.)
const AUDIO_QUEUE: usize = 1024;
/// A stream the device wouldn't open at a rate is tried again after this long.
const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// A stream whose write failed (its device went) is opened again after this long: soon,
/// but not once per block while the device is gone.
const REOPEN_AFTER_FAILED: Duration = Duration::from_millis(500);
/// Unsynced sound buffered in the output at most before blocks are dropped to catch up.
const MAX_BUFFERED_S: f64 = 0.15;
/// How long a write may wait for room in the stream.
const WRITE_WAIT_NS: i64 = 200_000_000;

impl Audio {
    pub fn start() -> Audio {
        let (tx, rx) = std::sync::mpsc::sync_channel(AUDIO_QUEUE);
        let generation = Arc::new(AtomicU64::new(0));
        let g = generation.clone();
        let thread = std::thread::Builder::new()
            .name("idn-audio-out".into())
            .spawn(move || audio_thread(rx, g))
            .ok();
        Audio {
            tx: Some(tx),
            generation,
            thread,
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // The channel closed ends the thread.
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl AudioOut for Audio {
    fn block(&mut self, stereo: &[f32], rate: u32, at_ns: Option<i64>) {
        if rate == 0 || stereo.is_empty() {
            return;
        }
        let b = Block {
            stereo: stereo.to_vec(),
            rate,
            at_ns,
            generation: self.generation.load(Ordering::Relaxed),
        };
        if let Some(tx) = &self.tx
            && let Err(TrySendError::Full(_)) = tx.try_send(b)
        {
            // Behind: this block goes.
        }
    }

    fn stop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
}

/// An output stream at `rate`, stereo float, if the device gives exactly that.
fn open_stream(rate: u32) -> Option<AudioStream> {
    let s = AudioStreamBuilder::new()
        .ok()?
        .format(AudioFormat::PCM_Float)
        .channel_count(2)
        .sample_rate(rate as i32)
        .performance_mode(AudioPerformanceMode::LowLatency)
        .usage(AudioUsage::Media)
        .content_type(AudioContentType::Movie)
        .open_stream()
        .ok()?;
    // (A stream at another rate or width would play at the wrong speed or garbled.)
    if s.sample_rate() != rate as i32
        || s.channel_count() != 2
        || s.format() != AudioFormat::PCM_Float
    {
        return None;
    }
    s.request_start().ok()?;
    Some(s)
}

fn audio_thread(rx: Receiver<Block>, generation: Arc<AtomicU64>) {
    idn_common::rt::flush_denormals();
    let mut stream: Option<(AudioStream, u32, u64)> = None;
    let mut buf: Vec<f32> = Vec::new();
    // The rate the device last refused or failed at, when, and the wait before the next
    // try at it.
    let mut refused: Option<(u32, std::time::Instant, Duration)> = None;
    loop {
        // A stop with nothing coming after: the stream stops within the wait.
        let b = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(b) => b,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let now = generation.load(Ordering::Relaxed);
                if stream.as_ref().is_some_and(|(_, _, g)| *g != now)
                    && let Some((s, _, _)) = stream.take()
                {
                    let _ = s.request_stop();
                }
                continue;
            }
            Err(_) => break,
        };
        // A block of an earlier feed: dropped.
        if b.generation != generation.load(Ordering::Relaxed) {
            continue;
        }
        if stream
            .as_ref()
            .is_none_or(|(_, r, g)| *r != b.rate || *g != b.generation)
        {
            if let Some((s, _, _)) = stream.take() {
                let _ = s.request_stop();
            }
            if refused.is_some_and(|(r, at, wait)| r == b.rate && at.elapsed() < wait) {
                continue;
            }
            stream = open_stream(b.rate).map(|s| (s, b.rate, b.generation));
            if stream.is_none() {
                idn_open_protocol::log::log(&format!(
                    "android: the sound output won't open at {} Hz stereo: no sound",
                    b.rate
                ));
                refused = Some((b.rate, std::time::Instant::now(), REOPEN_AFTER));
            } else {
                refused = None;
            }
        }
        let Some((s, rate, _)) = &stream else {
            continue;
        };
        let rate = *rate;
        let frames = b.stereo.len() / 2;
        let written = s.frames_written();
        let fit = match b.at_ns {
            Some(at) => {
                // When the next frame written will be heard.
                let next = match s.timestamp(Clockid::Monotonic) {
                    Ok(t) => {
                        t.time_nanoseconds
                            + (written - t.frame_position) * 1_000_000_000 / rate as i64
                    }
                    Err(_) => {
                        clock::now_ns()
                            + (written - s.frames_read()).max(0) * 1_000_000_000 / rate as i64
                    }
                };
                sound::fit(at - next, rate)
            }
            None => {
                let buffered = (written - s.frames_read()).max(0) as f64 / rate as f64;
                if buffered > MAX_BUFFERED_S {
                    Fit::Skip(frames)
                } else {
                    Fit::Play
                }
            }
        };
        buf.clear();
        match fit {
            Fit::Play => buf.extend_from_slice(&b.stereo),
            Fit::Pad(n) => {
                // At most a second of silence: a block far ahead is the clock's, not ours.
                buf.resize(2 * n.min(rate as usize), 0.0);
                buf.extend_from_slice(&b.stereo);
            }
            Fit::Skip(n) if n >= frames => continue,
            Fit::Skip(n) => buf.extend_from_slice(&b.stereo[2 * n..]),
        }
        // All of it, as the stream takes it (a short write leaves the rest to write).
        let mut at = 0;
        let mut failed = None;
        while at < buf.len() {
            let n = ((buf.len() - at) / 2) as i32;
            // SAFETY: `buf[at..]` holds `n` interleaved stereo float frames, the stream's
            // format (checked when opened).
            match unsafe { s.write(buf[at..].as_ptr() as *const _, n, WRITE_WAIT_NS) } {
                Ok(0) => break,
                Ok(w) => at += 2 * w as usize,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        // A write that failed: the stream is dead (its device went: HDMI unplugged, the
        // TV switched off). Dropped, so a later block opens a new one on the device there
        // is now; it was written to for ever, no sound until the feed was set again.
        if let Some(e) = failed
            && let Some((s, _, _)) = stream.take()
        {
            idn_open_protocol::log::log(&format!(
                "android: the sound output failed ({e:?}): opening it again"
            ));
            let _ = s.request_stop();
            refused = Some((rate, std::time::Instant::now(), REOPEN_AFTER_FAILED));
        }
    }
    if let Some((s, _, _)) = stream {
        let _ = s.request_stop();
    }
}
