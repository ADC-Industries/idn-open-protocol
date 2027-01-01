//! Android's own parts: MediaCodec decoding H.264/HEVC straight to the app's Surface,
//! each picture released at its moment (`releaseOutputBufferAtTime`), and AAudio playing
//! the sound on the device's output (HDMI), each block with its own time to the ear. A screen
//! turned on its side gets the picture turned by the decoder itself (`rotation-degrees`,
//! for Surface output), from the next keyframe after the turn changes.

use crate::clock;
use crate::decode_queue::{Pending, Queue, Ready, Release, Step, When};
use crate::engine::Playing;
use crate::keepup::DecoderLoad;
use crate::player::{AudioOut, VideoOut};
use crate::thumb::Planes420;
use idn_audio::aaudio::{self, Buffer, Content, Fill, Kept, RATE};
use idn_audio::timed::{self, TimedIn};
use idn_common::sync::LockOk as _;
use idn_open_protocol::codec::Codec;
use idn_open_protocol::input::CompressedVideo;
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    MediaFormat,
};
use ndk::native_window::NativeWindow;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// Gives the decoder the access units whose time has come (`DECODE_AHEAD` before their
    /// moment), as far as it has free input buffers. Never waits.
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

    /// The decoded pictures ready now, each released at its moment (one late on a wall
    /// dropped, else shown at once). Never waits.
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
    fn frame(&mut self, mut v: CompressedVideo, at: When) -> io::Result<()> {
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
        let pending = g.open.as_ref().map(|o| &o.pending);
        if !g.queue.take_shared(&v, data, at, pending, clock::now_ns()) {
            return Ok(());
        }
        let r = g.feed();
        g.drain();
        r
    }

    fn follow(&mut self, delay_ns: i64) {
        self.0.lock_ok().queue.follow(delay_ns);
    }

    fn ready(&mut self) -> Vec<Ready> {
        self.0.lock_ok().queue.ready()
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

/// What the player and the device's sound thread share.
#[derive(Default)]
struct Slot {
    /// The playing end of the feed's sound. The sound thread never waits for it: a block
    /// that finds it being changed is silent.
    playing: Mutex<Option<Playing>>,
    /// How often the device's frames moved against the time: it ran out of sound, or its
    /// stream was opened again.
    faults: AtomicU64,
    /// Playing ends made so far: another stream with the same one was opened again.
    made: AtomicU64,
}

/// The device's sound output: a stream whose blocks are filled by the
/// samples' numbers, each with its own time to the ear, open while a feed has sound.
pub struct Audio {
    slot: Arc<Slot>,
    /// `None`: no thread for it could be started.
    kept: Option<Kept>,
}

impl Audio {
    pub fn start() -> Audio {
        let slot = Arc::new(Slot::default());
        let s = slot.clone();
        let fill: Arc<Fill> = Arc::new(move |out: &mut [f32], latency: &dyn Fn() -> i64| {
            idn_common::rt::flush_denormals();
            out.fill(0.0);
            if let Ok(mut playing) = s.playing.try_lock()
                && let Some(p) = playing.as_mut()
            {
                let latency_ns = latency();
                let (now, clock) = timed::now();
                let faults = s.faults.load(Ordering::Relaxed);
                p.block_at(out, latency_ns, faults, now, clock);
            }
        });
        let s = slot.clone();
        let mut buffer = Buffer::default();
        let mut seen = 0;
        let kept = Kept::idle(
            "idn-audio-out",
            // (Shared with the TV's other programs, as it always was.)
            move |lost| aaudio::open_output(false, Content::Movie, &fill, &lost),
            move |stream, fresh| {
                let again = fresh && s.made.load(Ordering::Relaxed) == seen;
                seen = s.made.load(Ordering::Relaxed);
                if buffer.look(stream, fresh) || again {
                    s.faults.fetch_add(1, Ordering::Relaxed);
                }
            },
            |why| {
                idn_open_protocol::log::log(&match why {
                    Some(e) => format!("android: {e}: no sound until it is back"),
                    None => "android: the sound output is back, or no longer wanted".into(),
                });
            },
        );
        if let Err(e) = &kept {
            idn_open_protocol::log::log(&format!("android: no sound output: {e}"));
        }
        Audio {
            slot,
            kept: kept.ok(),
        }
    }

    /// Another playing end for the sound thread, or none. The one before it is let go here,
    /// not there.
    fn put(&self, playing: Option<Playing>) {
        let old = std::mem::replace(&mut *self.slot.playing.lock_ok(), playing);
        drop(old);
    }
}

impl AudioOut for Audio {
    fn open(&mut self) -> Option<TimedIn> {
        let kept = self.kept.as_ref()?;
        let (sound, out) = timed::ends(RATE as u32, 2);
        let faults = self.slot.faults.load(Ordering::Relaxed);
        self.slot.made.fetch_add(1, Ordering::Relaxed);
        self.put(Some(Playing::new(out, RATE as u32, faults)));
        kept.want(true);
        Some(sound.just_started())
    }

    fn stop(&mut self) {
        self.put(None);
        if let Some(kept) = &self.kept {
            kept.want(false);
        }
    }
}
