//! What a media library asks of its files, done **in this process**: their facts
//! ([`facts`]), a thumbnail ([`thumbnail`]), a preview copy ([`copy`]), its sound
//! ([`listen`], on the caller's own thread). `idn_library`'s
//! `proxy::make::MediaTools` takes these as they are, for a host that chooses so.
//!
//! **A crash inside a decoder ends the calling process**, whatever a program does here. The
//! media worker ([`worker`](super::worker)) does the same in a process of its own, and is
//! the way IDN's libraries and programs use them.
//!
//! Each but the sound runs on a thread of its own at a low priority, started for it and
//! ended with it, and is waited for on the caller's thread until it is done, past its time
//! limit (`TimedOut`) or told to stop (`Interrupted`). A panic of it is a failed file, not the end
//! of the program. Nothing but files is opened for a file, whatever it names inside, and no
//! picture of more than 128 million pixels is decoded.

use super::convert::{PreviewCopy, preview_copy};
use super::hear::Hearing;
use super::*;
use idn_common::media_worker::{Listen, Samples};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Instant;

/// How often a job that is waited for is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(20);
/// How long a job told to stop is waited for: one that waits on a disk that doesn't answer
/// is left behind, its thread ending when the disk does.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// Runs `job` on a thread of its own at a low priority for at most `limit`, and until
/// `stop`: the flag it is given is then set, for it to end by. A panic of it is an error.
fn run_apart<R: Send + 'static>(
    limit: Duration,
    stop: &AtomicBool,
    job: impl FnOnce(Arc<AtomicBool>) -> io::Result<R> + Send + 'static,
) -> io::Result<R> {
    let ended = |stopped: bool| {
        if stopped {
            io::Error::new(io::ErrorKind::Interrupted, "ffmpeg: stopped")
        } else {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "ffmpeg didn't finish within {} s: stopped",
                    limit.as_secs_f32()
                ),
            )
        }
    };
    if stop.load(Ordering::Relaxed) {
        return Err(ended(true));
    }
    ffi::quiet();
    let end = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let flag = end.clone();
    std::thread::Builder::new()
        .name("idn-media-work".into())
        .spawn(move || {
            idn_common::rt::background_this_thread();
            let work = std::panic::AssertUnwindSafe(|| job(flag));
            let r = std::panic::catch_unwind(work)
                .unwrap_or_else(|_| Err(io::Error::other("the decoder failed on this file")));
            let _ = tx.send(r);
        })?;
    let started = Instant::now();
    loop {
        match rx.recv_timeout(LOOK_EVERY) {
            Ok(r) => return r,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the work ended without a result"));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        let stopped = stop.load(Ordering::Relaxed);
        if stopped || started.elapsed() >= limit {
            end.store(true, Ordering::Relaxed);
            let _ = rx.recv_timeout(STOP_WAIT);
            return Err(ended(stopped));
        }
    }
}

/// What the file at `path` is: `{"duration", "width", "height", "codec", "picture",
/// "alpha", "audio_tracks", "sound_tracks"}`, each `null` where it doesn't say. The size and
/// codec are its first video's, else the codec its first sound's; `picture`: it has a video or
/// a picture (a sound file's cover, whose size is not the item's); `audio_tracks`: how many
/// sound streams [`Listen::stream`] counts; `sound_tracks`: each one's `{"language",
/// "title"}`, `null` when the file says neither of any.
pub fn facts(path: &Path, limit: Duration, stop: &AtomicBool) -> io::Result<Value> {
    let path = path.to_owned();
    run_apart(limit, stop, move |stop| facts_now(&path, stop))
}

/// [`facts`], on this thread.
pub(super) fn facts_now(path: &Path, stop: Arc<AtomicBool>) -> io::Result<Value> {
    Ok(facts_of(&Demuxer::open_local(
        &path.to_string_lossy(),
        stop,
    )?))
}

fn facts_of(d: &Demuxer) -> Value {
    let shown = d.streams.iter().find(|s| s.video && !s.attached_picture);
    let sound = d.streams.iter().find(|s| !s.video);
    // An alpha channel (ProRes 4444, VP9 with alpha, PNG): a pixel format with one.
    let alpha = shown.map(|s| {
        // SAFETY: a name lookup (null for an unknown format).
        let f = name(unsafe { ff::av_get_pix_fmt_name(ffi::pix_fmt(s.pix_fmt)) });
        let f = f.unwrap_or_default();
        ["yuva", "rgba", "bgra", "argb", "abgr", "gbrap", "ya"]
            .iter()
            .any(|a| f.starts_with(a))
    });
    // SAFETY: a codec id from the demuxer; FFmpeg names any id (static string).
    let codec = |s: &StreamInfo| name(unsafe { ff::avcodec_get_name(s.codec_id) });
    json!({
        "duration": d.duration_us.filter(|us| *us > 0).map(|us| us as f64 / 1e6),
        "width": shown.map(|s| s.width), "height": shown.map(|s| s.height),
        "codec": shown.or(sound).and_then(codec),
        "picture": d.streams.iter().any(|s| s.video), "alpha": alpha,
        // (Counted as [`Hearing`] counts them: one whose channels aren't known is no sound.)
        "audio_tracks": sounds(d).count(),
        "sound_tracks": sound_tracks(d),
    })
}

/// The file's sound streams, in its order, as a [`Listen::stream`] counts them.
fn sounds(d: &Demuxer) -> impl Iterator<Item = &StreamInfo> {
    d.streams.iter().filter(|s| !s.video && s.channels > 0)
}

/// What the file says of each of its [`sounds`]: `{"language", "title"}`; none when it says
/// neither of any.
fn sound_tracks(d: &Demuxer) -> Option<Vec<Value>> {
    /// The longest text taken of a file's tag, characters.
    const LONGEST: usize = 200;
    let mut said = false;
    let tracks = sounds(d)
        .map(|s| {
            let tags = d.stream_tags(s.index);
            let tag = |name: &str| {
                tags.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.trim().chars().take(LONGEST).collect::<String>())
                    .filter(|v| !v.is_empty())
            };
            // (`und`: the file says that it doesn't say.)
            let language = tag("language").filter(|l| l != "und");
            let title = tag("title");
            said |= language.is_some() || title.is_some();
            json!({"language": language, "title": title})
        })
        .collect();
    said.then_some(tracks)
}

/// How wide a [`thumbnail`] is.
const THUMB_WIDTH: usize = 320;
/// Its JPEG quality (1 to 100).
const THUMB_QUALITY: u8 = 80;

/// The picture showing at `at` in the video at `path` (past its end, the last), or the
/// picture it is, or a sound file's cover: a JPEG 320 pixels wide, upright, its shape kept.
pub fn thumbnail(
    path: &Path,
    at: Duration,
    limit: Duration,
    stop: &AtomicBool,
) -> io::Result<Vec<u8>> {
    let path = path.to_owned();
    run_apart(limit, stop, move |stop| thumbnail_now(&path, at, stop))
}

/// [`thumbnail`], on this thread.
pub(super) fn thumbnail_now(
    path: &Path,
    at: Duration,
    stop: Arc<AtomicBool>,
) -> io::Result<Vec<u8>> {
    let mut d = Demuxer::open_local(&path.to_string_lossy(), stop.clone())?;
    let videos = || d.streams.iter().filter(|s| s.video);
    let s = videos()
        .find(|s| !s.attached_picture)
        .or_else(|| videos().next())
        .ok_or_else(|| io::Error::other("no picture in the file"))?;
    let (from, rotation) = (Shown::of(s), s.rotation);
    let dec = FileDecoder::open_bounded(s, 2, MOST_PIXELS)?;
    let (f, _) = picture_at(&mut d, dec, from, at, &stop)?;
    jpeg_of(f.as_ref(), rotation)
}

/// `f` as a [`thumbnail`]'s JPEG, turned upright as it says itself (a photo's orientation),
/// else by its stream's `rotation`.
fn jpeg_of(f: FrameRef, rotation: u16) -> io::Result<Vec<u8>> {
    use idn_common::jpeg::{Matrix, Planes, Sampling, encode};
    let quarters = f.rotation().unwrap_or(rotation) / 90 % 4;
    let (w, h) = f.size();
    let (w, h) = (w.max(1), h.max(1));
    let (dw, dh) = if quarters % 2 == 1 { (h, w) } else { (w, h) };
    let size = (
        THUMB_WIDTH,
        (2 * ((THUMB_WIDTH * dh + dw) / (2 * dw))).clamp(2, 16_384),
    );
    let (sw, sh) = if quarters % 2 == 1 {
        (size.1, size.0)
    } else {
        size
    };
    let small = Frame::i420(sw, sh)?;
    // (Its matrix and range kept; RGB as BT.709, limited. The JPEG is made BT.601's.)
    Scaler::run(&mut None, f, &small)?;
    let (full, matrix) = if f.is_rgb() {
        (false, Matrix::Bt709)
    } else {
        // SAFETY: a FrameRef points at a live frame (its contract).
        let (range, space) = unsafe { ((*f.0).color_range as c_int, (*f.0).colorspace as c_int) };
        let (full, matrix) = ffi::ycbcr_colour(range, space, f.format());
        let matrix = match matrix {
            Some("bt_709") => Matrix::Bt709,
            Some("bt_2020") => Matrix::Bt2020,
            _ => Matrix::Bt601,
        };
        (full == Some(true), matrix)
    };
    let (cw, ch) = (sw.div_ceil(2), sh.div_ceil(2));
    let planes = [(0, sw, sh), (1, cw, ch), (2, cw, ch)].map(|(i, w, h)| {
        let p = small.to_plane(i, w, h);
        if quarters == 0 {
            p
        } else {
            crate::player::turn(&p, quarters)
        }
    });
    let jpeg = encode(
        &Planes {
            width: planes[0].width,
            height: planes[0].height,
            y: &planes[0].data,
            cb: &planes[1].data,
            cr: &planes[2].data,
            limited: !full,
            matrix,
            sampling: Sampling::S420,
        },
        THUMB_QUALITY,
    );
    if jpeg.is_empty() {
        return Err(io::Error::other("the picture couldn't be made a JPEG"));
    }
    Ok(jpeg)
}

/// Whether preview copies can be made ([`copy`]): FFmpeg has an H.264 encoder that runs on
/// the CPU. Why not.
pub fn can_copy() -> Result<(), String> {
    if crate::encode::has_file_encoder() {
        Ok(())
    } else {
        Err("this FFmpeg has no H.264 encoder (libx264 or libopenh264)".into())
    }
}

/// A preview copy of the video at `from` written into `to` (an MP4, its index at the
/// front): H.264 at most `height` lines (never scaled up, its shape kept, upright;
/// interlaced pictures deinterlaced), about `kbps`, a keyframe every second for scrubbing,
/// its first sound track as stereo AAC of `sound_kbps`; its tags and chapters. On the CPU,
/// two threads decoding and two encoding. `to` grows as it is made; what is left there when
/// it isn't made is the caller's to remove (looked at first: a full disk may be why).
pub fn copy(
    from: &Path,
    to: &Path,
    height: u32,
    kbps: u32,
    sound_kbps: u32,
    limit: Duration,
    stop: &AtomicBool,
) -> io::Result<()> {
    let (input, output) = (from.to_owned(), to.to_owned());
    run_apart(limit, stop, move |stop| {
        let make = PreviewCopy {
            height,
            kbps,
            sound_kbps,
            stop,
        };
        copy_now(&input, &output, &make)
    })
}

/// [`copy`], on this thread.
pub(super) fn copy_now(from: &Path, to: &Path, make: &PreviewCopy) -> io::Result<()> {
    preview_copy(from, to, make).map(|_| ())
}

/// All of sound stream `stream` (from 0) of the file at `path`, mono at `rate`, from the
/// file's start: decoded as it is read, on the reader's thread.
pub fn listen(path: &Path, stream: usize, rate: u32) -> io::Result<Samples> {
    let what = Listen {
        stream,
        ..Listen::whole(path, rate)
    };
    let mut s = Hearing::open(&what, Arc::default())?;
    Ok(Box::new(move |out: &mut [f32]| s.read(out)))
}

#[cfg(test)]
mod tests;
