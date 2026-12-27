//! [`SoundWriter`]: float samples encoded into a sound file (MP3, Opus or FLAC) with its
//! tags and chapters, in this process, on the caller's thread.

use super::*;
use crate::ffi::{Packet, Params, Resampler};
use crate::mux::{About, Muxer, StreamSpec};
use std::ffi::CString;
use std::sync::Arc;

pub use idn_common::media_worker::{SoundAbout, SoundChapter, SoundFormat};

/// Frames of sound resampled at a time.
const PIECE: usize = 8192;
/// The longest one write to the file may take before it is given up (the caller's stop
/// flag ends it sooner).
const WRITE_WAIT: Duration = Duration::from_secs(3600);

/// How FFmpeg makes each format.
trait Made: Copy {
    /// FFmpeg's encoder for it, and its container.
    fn names(self) -> (&'static str, &'static str);
    /// The rate it is encoded at, for sound at `rate`.
    fn rate(self, rate: u32) -> u32;
    /// How its encoder takes samples.
    fn samples(self) -> ff::AVSampleFormat;
}

impl Made for SoundFormat {
    fn names(self) -> (&'static str, &'static str) {
        match self {
            SoundFormat::Mp3 { .. } => ("libmp3lame", "mp3"),
            SoundFormat::Opus { .. } => ("libopus", "opus"),
            SoundFormat::Flac => ("flac", "flac"),
        }
    }

    fn rate(self, rate: u32) -> u32 {
        match self {
            SoundFormat::Mp3 { .. } => rate.min(48_000),
            SoundFormat::Opus { .. } => 48_000,
            SoundFormat::Flac => rate,
        }
    }

    fn samples(self) -> ff::AVSampleFormat {
        match self {
            SoundFormat::Mp3 { .. } => ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP,
            SoundFormat::Opus { .. } => ff::AVSampleFormat::AV_SAMPLE_FMT_FLT,
            SoundFormat::Flac => ff::AVSampleFormat::AV_SAMPLE_FMT_S32,
        }
    }
}

/// Whether this program's FFmpeg has the encoder for `format`. Why not.
pub fn can_make_sound(format: SoundFormat) -> Result<(), String> {
    let (encoder, container) = format.names();
    if ffi::has_encoder(encoder) {
        Ok(())
    } else {
        Err(format!(
            "this FFmpeg can't make {container} files: it has no {encoder} encoder"
        ))
    }
}

/// An open encoder's context, freed with it.
struct Context(*mut ff::AVCodecContext);

// SAFETY: the context is its own, used through &mut access only.
unsafe impl Send for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: allocated in `SoundWriter::create`, freed once.
        unsafe { ff::avcodec_free_context(&mut self.0) };
    }
}

/// A sound file being written: interleaved float samples in ([`write`](Self::write)), and
/// the file made whole at the end ([`finish`](Self::finish)). Dropped before that, the file
/// is left as far as it came, without its end: the caller's to remove. Encoding is done on
/// the calling thread; little of the sound is held (less than one frame of the encoder's
/// beside what it is given).
///
/// **In this process: a crash inside the encoder ends it.** The media worker's writer
/// ([`worker::SoundWriter`](super::worker::SoundWriter), the same calls) encodes in a process
/// of its own, and is the way the desk's exports are made.
pub struct SoundWriter {
    ctx: Context,
    format: SoundFormat,
    /// The sound's own rate, and the file's.
    rate: u32,
    out_rate: u32,
    channels: usize,
    swr: Option<Resampler>,
    frame: Frame,
    /// Frames of sound the encoder takes at a time.
    frame_size: usize,
    pkt: Packet,
    /// Samples (at the file's rate, interleaved) waiting for a full frame.
    fifo: Vec<f32>,
    /// Frames given to the encoder.
    at: i64,
    mux: Option<Muxer>,
    stop: Arc<AtomicBool>,
}

impl Drop for SoundWriter {
    fn drop(&mut self) {
        if let Some(m) = self.mux.take() {
            m.give_up();
        }
    }
}

/// An audio frame of ours with room for `n` samples a channel.
fn sound_frame(
    format: ff::AVSampleFormat,
    rate: u32,
    channels: usize,
    n: usize,
) -> io::Result<Frame> {
    let f = Frame::new()?;
    // SAFETY: a new frame of ours, its buffers allocated by FFmpeg for what is set.
    unsafe {
        (*f.0).format = format as c_int;
        (*f.0).sample_rate = rate as c_int;
        (*f.0).nb_samples = n as c_int;
        ff::av_channel_layout_default(&mut (*f.0).ch_layout, channels as c_int);
        check(ff::av_frame_get_buffer(f.0, 0), "sound frame")?;
    }
    Ok(f)
}

impl SoundWriter {
    /// A file at `to` (one there is replaced) for sound of `channels` at `rate`. Writing to
    /// it ends with an error (`Interrupted`) once `stop` is set.
    pub fn create(
        to: &Path,
        format: SoundFormat,
        rate: u32,
        channels: usize,
        about: &SoundAbout,
        stop: Arc<AtomicBool>,
    ) -> io::Result<SoundWriter> {
        ffi::quiet();
        can_make_sound(format).map_err(io::Error::other)?;
        let (channels, out_rate) = (channels.max(1), format.rate(rate));
        let (encoder, container) = format.names();
        let encoder = CString::new(encoder).map_err(io::Error::other)?;
        // SAFETY: a lookup by a NUL-terminated name, checked for null.
        let codec = unsafe { ff::avcodec_find_encoder_by_name(encoder.as_ptr()) };
        if codec.is_null() {
            return Err(io::Error::other("no such encoder in this FFmpeg"));
        }
        // SAFETY: `codec` was found above (not null); the allocation is checked by `oom`.
        let ctx = Context(ffi::oom(unsafe { ff::avcodec_alloc_context3(codec) })?);
        // SAFETY: the context allocated above, ours, set up before it is opened.
        let frame_size = unsafe {
            let c = ctx.0;
            (*c).sample_fmt = format.samples();
            (*c).sample_rate = out_rate as c_int;
            ff::av_channel_layout_default(&mut (*c).ch_layout, channels as c_int);
            (*c).time_base = ff::AVRational {
                num: 1,
                den: out_rate as c_int,
            };
            match format {
                SoundFormat::Mp3 { kbps } | SoundFormat::Opus { kbps } => {
                    (*c).bit_rate = i64::from(kbps) * 1000;
                }
                SoundFormat::Flac => (*c).bits_per_raw_sample = 24,
            }
            let opened = ff::avcodec_open2(c, codec, std::ptr::null_mut());
            check(opened, &format!("opening the {container} encoder"))?;
            // (0: it takes any number at a time.)
            match (*c).frame_size {
                n if n > 0 => n as usize,
                _ => 1024,
            }
        };
        let frame = sound_frame(format.samples(), out_rate, channels, frame_size)?;
        let params = Params::from_context(ctx.0)?;
        let options: &[(&str, &str)] = match format {
            SoundFormat::Mp3 { .. } => &[("id3v2_version", "3")],
            _ => &[],
        };
        let mux = Muxer::open_described(
            container,
            &to.to_string_lossy(),
            &[StreamSpec {
                params: &params,
                time_base: (1, out_rate as i32),
                frame_rate: None,
            }],
            options,
            WRITE_WAIT,
            &About {
                tags: &about.tags,
                on_stream: matches!(format, SoundFormat::Opus { .. }),
                chapters: match format {
                    SoundFormat::Mp3 { .. } => &about.chapters,
                    _ => &[],
                },
                stop: Some(stop.clone()),
            },
        )?;
        Ok(SoundWriter {
            ctx,
            format,
            rate,
            out_rate,
            channels,
            swr: None,
            frame,
            frame_size,
            pkt: Packet::checked()?,
            fifo: Vec::new(),
            at: 0,
            mux: Some(mux),
            stop,
        })
    }

    /// Whole frames of interleaved sound appended (a sample that is no number is silence).
    pub fn write(&mut self, sound: &[f32]) -> io::Result<()> {
        for piece in sound.chunks(PIECE * self.channels) {
            let n = piece.len() / self.channels;
            let piece = &piece[..n * self.channels];
            if n == 0 {
                break;
            }
            if self.rate == self.out_rate {
                let held = self.fifo.len();
                self.fifo.extend_from_slice(piece);
                idn_common::pcm::clean(&mut self.fifo[held..]);
            } else {
                let flt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLT;
                let f = sound_frame(flt, self.rate, self.channels, n)?;
                // SAFETY: a frame of ours just made: `n` × `channels` floats in its one plane.
                let to = unsafe {
                    std::slice::from_raw_parts_mut((*f.0).data[0] as *mut f32, piece.len())
                };
                to.copy_from_slice(piece);
                idn_common::pcm::clean(to);
                let asked = Some((f.as_ref(), 0));
                let made =
                    Resampler::interleaved(&mut self.swr, asked, self.out_rate, self.channels)?;
                self.fifo.extend(made);
            }
            self.encode(false)?;
        }
        Ok(())
    }

    /// The end: what is left encoded, the file made whole and closed, waiting at most
    /// `limit` for its last part.
    pub fn finish(mut self, limit: Duration) -> io::Result<()> {
        if self.swr.is_some() {
            let made = Resampler::interleaved(&mut self.swr, None, self.out_rate, self.channels)?;
            self.fifo.extend(made);
        }
        self.encode(true)?;
        self.send(false)?;
        let done = match self.mux.take() {
            Some(m) => m.finish(limit),
            None => Ok(()),
        };
        self.stopped()?;
        done
    }

    fn stopped(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        Ok(())
    }

    /// What waits encoded, a frame at a time; `last`: what is less than a frame too.
    fn encode(&mut self, last: bool) -> io::Result<()> {
        let mut done = 0;
        loop {
            let left = self.fifo.len() / self.channels - done;
            let n = if left >= self.frame_size {
                self.frame_size
            } else if last {
                left
            } else {
                0
            };
            if n == 0 {
                break;
            }
            self.stopped()?;
            self.fill(done, n)?;
            self.send(true)?;
            done += n;
        }
        self.fifo.drain(..done * self.channels);
        Ok(())
    }

    /// `n` frames of what waits, from frame `from` on, put in the encoder's frame.
    fn fill(&mut self, from: usize, n: usize) -> io::Result<()> {
        let ch = self.channels;
        let sound = &self.fifo[from * ch..(from + n) * ch];
        // (The encoder may still hold the last one.)
        self.frame.make_writable()?;
        // SAFETY: our frame, made writable, with room for `frame_size` (≥ `n`) samples of each
        // of its `ch` channels: a plane a channel when planar, else one plane of them all.
        unsafe {
            let f = self.frame.0;
            match self.format {
                SoundFormat::Mp3 { .. } => {
                    for c in 0..ch {
                        let plane = *(*f).extended_data.add(c) as *mut f32;
                        let plane = std::slice::from_raw_parts_mut(plane, n);
                        for (to, s) in plane.iter_mut().zip(sound[c..].iter().step_by(ch)) {
                            *to = *s;
                        }
                    }
                }
                SoundFormat::Opus { .. } => {
                    let all = std::slice::from_raw_parts_mut((*f).data[0] as *mut f32, n * ch);
                    all.copy_from_slice(sound);
                }
                SoundFormat::Flac => {
                    let all = std::slice::from_raw_parts_mut((*f).data[0] as *mut i32, n * ch);
                    for (to, s) in all.iter_mut().zip(sound) {
                        *to = idn_common::pcm::to_i32(*s);
                    }
                }
            }
            // (Fewer for the last only.)
            (*f).nb_samples = n as c_int;
            (*f).pts = self.at;
        }
        self.at += n as i64;
        Ok(())
    }

    /// The frame given to the encoder (`false`: the end), and its packets written.
    fn send(&mut self, frame: bool) -> io::Result<()> {
        let f: *const ff::AVFrame = if frame {
            self.frame.0
        } else {
            std::ptr::null()
        };
        // SAFETY: our open encoder and our frame (null: the end).
        check(
            unsafe { ff::avcodec_send_frame(self.ctx.0, f) },
            "encoding sound",
        )?;
        let Some(mux) = &mut self.mux else {
            return Ok(());
        };
        loop {
            // SAFETY: our open encoder and our packet.
            let r = unsafe { ff::avcodec_receive_packet(self.ctx.0, self.pkt.0) };
            if r == ffi::EAGAIN || r == ff::AVERROR_EOF {
                return Ok(());
            }
            check(r, "encoding sound")?;
            let tb = (1, self.out_rate as i32);
            if let Err(e) = mux.write_packet(0, &mut self.pkt, tb, WRITE_WAIT) {
                // (A write the flag ended says only that it was ended.)
                self.stopped()?;
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
mod tests;
