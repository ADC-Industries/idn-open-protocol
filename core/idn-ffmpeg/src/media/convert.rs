//! [`convert`]: a media file made into an MP4 every player and decoder takes — H.264 (or
//! HEVC) 8-bit 4:2:0 at a constant frame rate, AAC stereo at 48 kHz — faster than real
//! time, with progress and cancelling, at a low priority (media preparation: a ProRes,
//! MPEG-4 Part 2, 4:2:2, interlaced or variable-rate upload made easy to play live).
//!
//! The pictures are decoded in software, deinterlaced where they are interlaced (one
//! picture a frame, the first field kept and the other's lines rebuilt where they moved),
//! turned upright, fitted inside a size if asked, put on a constant frame rate (repeated
//! or dropped by their times) and encoded on the GPU where this machine has an encoder for
//! the codec, else on the CPU. The sound is read as [`AudioReader`] reads it
//! (sample-accurate on the file's timeline) and encoded as AAC. Written to `OUTPUT.part`
//! and renamed once complete: a cancelled or failed conversion leaves nothing behind.

use super::*;
use crate::encode::FfEncoder;
use crate::mux::{AacEncoder, About, Muxer, StreamSpec};
use idn_open_protocol::codec::{Codec, EncoderConfig, VideoEncoder};
use idn_open_protocol::scale::fit_within;
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Whether pictures are deinterlaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Deinterlace {
    /// Those the file or the picture itself says are interlaced (the default).
    #[default]
    Auto,
    /// Every picture (a file that is interlaced without saying so).
    On,
    /// None.
    Off,
}

/// What [`convert`] makes.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvertConfig {
    /// H.264 (the default: every player) or HEVC (half the size, newer players).
    pub codec: Codec,
    /// Frames a second (numerator, denominator); `None` (the default): the source's
    /// average, as the nearest common rate (23.976, 24, 25, 29.97, 30, 48, 50, 59.94, 60)
    /// when it is within 2 % of one.
    pub frame_rate: Option<(u32, u32)>,
    pub deinterlace: Deinterlace,
    /// Fitted inside this width and height, its shape kept (never made larger); `None`
    /// (the default): its own size.
    pub max_size: Option<(usize, usize)>,
    /// The video's bits a second, in kbit/s; `None` (the default): by its size and rate
    /// (1080p30 H.264 about 7.5 Mbit/s, HEVC 0.6 of that).
    pub video_kbps: Option<u32>,
    /// The sound's rate (default 48 000) and AAC bit rate (default 192 kbit/s), stereo.
    pub audio_rate: u32,
    pub audio_kbps: u32,
    /// On the GPU where this machine has an encoder for the codec (the default), else
    /// (or `false`) on the CPU.
    pub gpu: bool,
    /// Converted at a low priority (the default), on a thread of its own (and on Linux the
    /// decoder's threads it starts): live work on the machine comes first. The caller's
    /// thread keeps its priority.
    pub low_priority: bool,
}

impl Default for ConvertConfig {
    fn default() -> Self {
        ConvertConfig {
            codec: Codec::H264,
            frame_rate: None,
            deinterlace: Deinterlace::Auto,
            max_size: None,
            video_kbps: None,
            audio_rate: 48_000,
            audio_kbps: 192,
            gpu: true,
            low_priority: true,
        }
    }
}

/// How far a [`convert`] is, given to its progress callback about four times a second.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvertProgress {
    /// Converted so far (of the output's timeline), and the whole, where known.
    pub done: Duration,
    pub total: Option<Duration>,
    /// `done / total` (0 to 1), where the total is known.
    pub fraction: Option<f64>,
    /// Pictures written so far.
    pub frames: u64,
    /// How many times faster than real time so far.
    pub speed: f64,
}

/// What a finished [`convert`] made.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvertResult {
    /// The encoder used (`VA-API`, `NVENC`, `OpenH264`, …); empty without video.
    pub encoder: String,
    pub codec: Codec,
    /// The picture's size and rate (0 × 0 without video).
    pub width: usize,
    pub height: usize,
    pub frame_rate: (u32, u32),
    /// The output's length.
    pub duration: Duration,
    /// Pictures written, of them repeated (gaps in a variable-rate source) and source
    /// pictures left out (more than one in a frame), and how many were deinterlaced.
    pub frames: u64,
    pub repeated: u64,
    pub dropped: u64,
    pub deinterlaced: u64,
    /// Has sound.
    pub audio: bool,
    /// What it couldn't keep: an HDR picture made 8-bit without tone mapping, an alpha
    /// channel left out, times of pictures that can't be right.
    pub notes: Vec<String>,
    /// How long it took.
    pub took: Duration,
}

/// Converts `input` into the MP4 `output` (replaced if it exists, once the new one is
/// complete). `progress` is called about four times a second; setting `cancel` stops it
/// (an `Interrupted` error, nothing left behind). It returns once done, and calls
/// `progress` on the caller's thread: call it on a thread of its own. `ffmpeg`: this
/// machine's encoders ([`crate::Ffmpeg::probe`]).
///
/// ```no_run
/// # fn run() -> std::io::Result<()> {
/// use idn_ffmpeg::media::{ConvertConfig, convert};
/// use std::sync::atomic::AtomicBool;
///
/// let ff = idn_ffmpeg::Ffmpeg::probe();
/// let cancel = AtomicBool::new(false);
/// let r = convert("upload.mov", "ready.mp4", &ConvertConfig::default(), &ff,
///     |p| println!("{:.0} %", p.fraction.unwrap_or(0.0) * 100.0), &cancel)?;
/// println!("{}x{} with {} in {:?}", r.width, r.height, r.encoder, r.took);
/// # Ok(()) }
/// ```
pub fn convert(
    input: impl AsRef<Path>,
    output: impl AsRef<Path>,
    cfg: &ConvertConfig,
    ffmpeg: &crate::Ffmpeg,
    mut progress: impl FnMut(&ConvertProgress),
    cancel: &AtomicBool,
) -> io::Result<ConvertResult> {
    let (input, output) = (input.as_ref(), output.as_ref());
    let mut part = output.as_os_str().to_owned();
    part.push(".part");
    let part = std::path::PathBuf::from(part);
    let make = Make::Asked(cfg, ffmpeg);
    let r = if cfg.low_priority {
        at_low_priority(&mut progress, |told| {
            Job::run(input, &part, &make, told, cancel)
        })
    } else {
        Job::run(input, &part, &make, &mut progress, cancel)
    };
    match r {
        Ok(r) => put_in_place(&part, output).map(|()| r),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// What a [`Job`] makes of its file.
enum Make<'a> {
    /// What [`convert`] was asked for, with this machine's encoders.
    Asked(&'a ConvertConfig, &'a crate::Ffmpeg),
    /// A preview copy ([`preview_copy`]).
    Preview(&'a PreviewCopy),
}

/// A preview copy to make ([`preview_copy`]).
pub(super) struct PreviewCopy {
    /// Its most lines (never scaled up).
    pub height: u32,
    /// Its picture's and its sound's kbit/s.
    pub kbps: u32,
    pub sound_kbps: u32,
    /// Ends it, whatever it waits for or writes, once set.
    pub stop: Arc<AtomicBool>,
}

/// The preview copy `make` of the video `input` written into `to`, on this thread: an MP4
/// with its index at the front, H.264 (Main) made on the CPU with a keyframe every second,
/// its first sound track as stereo AAC at its own rate, and its tags and chapters. The video
/// only: a cover isn't one.
/// Files are all that is opened for `input`. What is left in `to` when it fails is the
/// caller's to remove.
pub(super) fn preview_copy(
    input: &Path,
    to: &Path,
    make: &PreviewCopy,
) -> io::Result<ConvertResult> {
    let stop = make.stop.clone();
    Job::run(input, to, &Make::Preview(make), &mut |_| {}, &stop)
}

/// Whether a tag of a video is its copy's too: not those about the file it was in.
fn kept_tag((key, _): &(String, String)) -> bool {
    const FILES_OWN: [&str; 6] = [
        "creation_time",
        "encoder",
        "company_name",
        "product_name",
        "product_version",
        "major_brand",
    ];
    !FILES_OWN.contains(&key.as_str())
}

/// The size of a preview copy of at most `most` lines of a video shown `w` × `h`: even
/// lines, never more than it has, and the nearest even width.
fn preview_size((w, h): (usize, usize), most: usize) -> (usize, usize) {
    let lines = (most.min(h) & !1).max(2);
    ((2 * ((lines * w + h) / (2 * h.max(1)))).max(2), lines)
}

/// The AAC rate nearest to `rate`.
fn aac_rate(rate: u32) -> u32 {
    const RATES: [u32; 12] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000,
    ];
    RATES
        .into_iter()
        .min_by_key(|r| r.abs_diff(rate))
        .unwrap_or(48_000)
}

/// The video side of a conversion.
struct VideoOut {
    index: usize,
    stream: usize,
    tb: (i32, i32),
    rate: (u32, u32),
    src: Picture,
    size: (usize, usize),
    deinterlace: Deinterlace,
    /// The file says it is interlaced, and which field comes first.
    file_interlaced: bool,
    file_tff: bool,
    enc: FfEncoder,
    scaler: Option<Scaler>,
    scaler2: Option<Scaler>,
    /// The second scaler's output, kept between pictures.
    scaled2: Option<Frame>,
    /// The previous picture as decoded (for the deinterlacer's motion test).
    prev: Option<Vec<Vec<u8>>>,
    /// The last picture placed and the next output frame's number.
    last: Option<Vec<Plane>>,
    n: u64,
    /// Access units written.
    written: i64,
    repeated: u64,
    dropped: u64,
    deinterlaced: u64,
    /// The last decoded picture's time, for one without a timestamp.
    last_time: Option<Duration>,
    /// Pictures whose timestamp couldn't be right ([`time_fits`]), taken as without one.
    mistimed: u64,
}

/// The sound side.
struct AudioOut {
    stream: usize,
    reader: AudioReader,
    aac: AacEncoder,
    rate: u32,
    /// What its samples are multiplied by.
    gain: f32,
    /// Samples read so far, and the whole (`None`: not known; read to the end).
    pos: u64,
    total: Option<u64>,
    ended: bool,
}

struct Job<'a> {
    mux: Muxer,
    video: Option<VideoOut>,
    audio: Option<AudioOut>,
    total: Option<Duration>,
    started: Instant,
    told: Instant,
    progress: &'a mut dyn FnMut(&ConvertProgress),
    cancel: &'a AtomicBool,
}

/// How far past the file's end a picture's time may lie: a file's length is often a little
/// short of its last pictures.
const PAST_END: Duration = Duration::from_secs(10);
/// The longest gap filled in a file that doesn't say its length (a recording of a screen
/// has a picture only when something moves).
const LONGEST_GAP: Duration = Duration::from_secs(600);

/// Whether a picture's time `t` can be right, `so_far` of the output being made: within the
/// file's length `total` (and [`PAST_END`]), or no more than that after the pictures before
/// it (a file longer than it says); with no length known, at most [`LONGEST_GAP`] after them.
/// (The gap before a picture is filled with the one before it: one damaged time far ahead
/// made hours of repeats, until the disk was full.)
fn time_fits(t: Duration, so_far: Duration, total: Option<Duration>) -> bool {
    let gap = t.saturating_sub(so_far);
    match total {
        Some(total) => gap <= PAST_END || t <= total.saturating_add(PAST_END),
        None => gap <= LONGEST_GAP,
    }
}

const WRITE_WAIT: Duration = Duration::from_secs(30);
/// The trailer's wait: the index, and `+faststart`'s rewrite of the whole file (an hour's
/// upload is a few GB, minutes on a slow disk; a live muxer's drop waits 3 s).
const FINISH_WAIT: Duration = Duration::from_secs(3600);

impl Job<'_> {
    fn run(
        input: &Path,
        part: &Path,
        make: &Make,
        progress: &mut dyn FnMut(&ConvertProgress),
        cancel: &AtomicBool,
    ) -> io::Result<ConvertResult> {
        let started = Instant::now();
        let path = input.to_string_lossy().into_owned();
        let open = || match make {
            Make::Asked(..) => Demuxer::open(&path),
            Make::Preview(p) => Demuxer::open_local(&path, p.stop.clone()),
        };
        let mut demux = open()?;
        let total = demux
            .duration_us
            .filter(|&us| us > 0)
            .map(|us| Duration::from_micros(us as u64));
        // (Its place in the list: the list leaves out streams other than sound and video.)
        let preview = matches!(make, Make::Preview(_));
        let vs = demux
            .streams
            .iter()
            .position(|s| s.video && !(preview && s.attached_picture));
        let sound = demux.streams.iter().find(|s| !s.video && s.channels > 0);
        let sound_rate = sound.map(|s| s.sample_rate);
        // (A preview's mono sound shared by its two sides, as loud as it was.)
        let gain = match sound {
            Some(s) if preview && s.channels == 1 => std::f32::consts::FRAC_1_SQRT_2,
            _ => 1.0,
        };
        if vs.is_none() && preview {
            return Err(io::Error::other("no video in the file"));
        }
        if vs.is_none() && sound_rate.is_none() {
            return Err(io::Error::other("neither video nor sound in the file"));
        }
        let mut notes = Vec::new();
        // The video: its encoder and stream.
        let mut video = None;
        let mut dec = None;
        let mut params = Vec::new();
        let mut encoder = String::new();
        let codec = match make {
            Make::Asked(cfg, _) => cfg.codec,
            Make::Preview(_) => Codec::H264,
        };
        if let Some(i) = vs {
            let s = &demux.streams[i];
            let src = Picture::of(s, PixelFormat::I420, None);
            if src
                .transfer
                .as_deref()
                .is_some_and(|t| t == "smpte2084" || t == "arib-std-b67")
            {
                notes.push("HDR picture made 8-bit SDR without tone mapping".into());
            }
            if depth_of(ffi::pix_fmt(s.pix_fmt)).1 {
                notes.push("alpha channel left out".into());
            }
            let (w, h) = (s.width.max(2), s.height.max(2));
            let (dw, dh) = if src.rotation % 180 == 90 {
                (h, w)
            } else {
                (w, h)
            };
            let size = match make {
                Make::Asked(cfg, _) => fit_within((dw, dh), cfg.max_size, 2),
                Make::Preview(p) => preview_size((dw, dh), p.height as usize),
            };
            let rate = pick_rate(
                match make {
                    Make::Asked(cfg, _) => cfg.frame_rate,
                    Make::Preview(_) => None,
                },
                rate_of(s.frame_rate),
                rate_of(s.base_frame_rate),
            );
            let (field, file_interlaced) = field_order_of(s.field_order);
            let fps = f64::from(rate.0) / f64::from(rate.1);
            let mut ec = EncoderConfig {
                codec,
                width: size.0,
                height: size.1,
                frame_rate: rate,
                bitrate: 0,
                keyframe_interval: 0,
            };
            let enc = match make {
                Make::Asked(cfg, ffmpeg) => {
                    ec.bitrate = cfg.video_kbps.map_or_else(
                        || default_bitrate(cfg.codec, size, fps),
                        |k| u64::from(k) * 1000,
                    );
                    ec.keyframe_interval = (fps * 2.0).round().max(1.0) as u32;
                    let (enc, label) = open_video(ffmpeg, &ec, cfg.gpu)?;
                    encoder = label.into();
                    enc
                }
                Make::Preview(p) => {
                    ec.bitrate = u64::from(p.kbps) * 1000;
                    ec.keyframe_interval = fps.round().max(1.0) as u32;
                    crate::encode::open_file_encoder(&ec, preview_encode(s, ec.bitrate))?
                }
            };
            params.push((enc.parameters()?, (rate.1 as i32, rate.0 as i32)));
            dec = Some(match make {
                Make::Asked(..) => FileDecoder::open(s, None)?,
                Make::Preview(_) => FileDecoder::open_bounded(s, 2, MOST_PIXELS)?,
            });
            video = Some(VideoOut {
                index: s.index,
                stream: 0,
                tb: s.time_base,
                rate,
                src,
                size,
                deinterlace: match make {
                    Make::Asked(cfg, _) => cfg.deinterlace,
                    Make::Preview(_) => Deinterlace::Auto,
                },
                file_interlaced,
                file_tff: !matches!(field, Some("bb" | "bt")),
                enc,
                scaler: None,
                scaler2: None,
                scaled2: None,
                prev: None,
                last: None,
                n: 0,
                written: 0,
                repeated: 0,
                dropped: 0,
                deinterlaced: 0,
                last_time: None,
                mistimed: 0,
            });
        }
        // The sound.
        let mut audio = None;
        if let Some(own) = sound_rate {
            let (rate, kbps) = match make {
                Make::Asked(cfg, _) => (cfg.audio_rate.clamp(8_000, 96_000), cfg.audio_kbps),
                Make::Preview(p) => (aac_rate(own), p.sound_kbps),
            };
            let reader = AudioReader::of(
                open()?,
                AudioReaderConfig {
                    sample_rate: rate,
                    channels: 2,
                    ..Default::default()
                },
            )?;
            let aac = AacEncoder::open(rate, kbps.clamp(32, 512), true)?;
            params.push((aac.parameters()?, (1, rate as i32)));
            let total = reader.length();
            audio = Some(AudioOut {
                stream: params.len() - 1,
                reader,
                aac,
                rate,
                gain,
                pos: 0,
                total,
                ended: false,
            });
        }
        let specs: Vec<StreamSpec> = params
            .iter()
            .map(|(p, tb)| StreamSpec {
                params: p,
                time_base: *tb,
                frame_rate: None,
            })
            .collect();
        // (A preview copy says what its video says of itself.)
        let (tags, chapters, stop) = match make {
            Make::Asked(..) => (Vec::new(), Vec::new(), None),
            Make::Preview(p) => (
                demux.tags().into_iter().filter(kept_tag).collect(),
                demux.chapters(),
                Some(p.stop.clone()),
            ),
        };
        let mux = Muxer::open_described(
            "mp4",
            &part.to_string_lossy(),
            &specs,
            &[("movflags", "+faststart")],
            WRITE_WAIT,
            &About {
                tags: &tags,
                on_stream: false,
                chapters: &chapters,
                stop,
            },
        )?;
        let mut job = Job {
            mux,
            video,
            audio,
            total,
            started,
            told: started,
            progress,
            cancel,
        };
        if let Err(e) = job.fill(&mut demux, dec.as_mut()) {
            // (No index made for a file that is thrown away.)
            job.mux.give_up();
            return Err(e);
        }
        let duration = job.done();
        job.tell(true);
        let v = job.video.as_ref();
        if let Some(n) = v.map(|v| v.mistimed).filter(|&n| n > 0) {
            notes.push(format!(
                "times that can't be right (pictures: {n}), each placed after the one before it"
            ));
        }
        let r = ConvertResult {
            encoder,
            codec,
            width: v.map_or(0, |v| v.size.0),
            height: v.map_or(0, |v| v.size.1),
            frame_rate: v.map_or((0, 1), |v| v.rate),
            duration,
            frames: v.map_or(0, |v| v.n),
            repeated: v.map_or(0, |v| v.repeated),
            dropped: v.map_or(0, |v| v.dropped),
            deinterlaced: v.map_or(0, |v| v.deinterlaced),
            audio: job.audio.is_some(),
            notes,
            took: started.elapsed(),
        };
        // The trailer written (and the file closed) before it is renamed; a file not
        // finished is a failed conversion, not a broken MP4 put in place.
        job.mux.finish(FINISH_WAIT)?;
        Ok(r)
    }

    /// Everything of the file `demux` read, encoded and written, but the trailer.
    fn fill(&mut self, demux: &mut Demuxer, dec: Option<&mut FileDecoder>) -> io::Result<()> {
        if let (Some(v), Some(dec)) = (self.video.as_ref().map(|v| v.index), dec) {
            self.run_video(demux, dec, v)?;
        }
        self.pump_audio(None)?;
        if let Some(a) = self.audio.as_mut() {
            for (data, pts) in a.aac.finish()? {
                self.mux.write(
                    a.stream,
                    &data,
                    pts,
                    1024,
                    (1, a.rate as i32),
                    true,
                    WRITE_WAIT,
                )?;
            }
        }
        Ok(())
    }

    /// The video stream decoded, placed on the output's frames and encoded, the sound
    /// written alongside.
    fn run_video(
        &mut self,
        demux: &mut Demuxer,
        dec: &mut FileDecoder,
        index: usize,
    ) -> io::Result<()> {
        let start_us = demux.start_us;
        let mut eof = false;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if !eof {
                match demux.read()? {
                    Some(p) if p.stream == index => dec.send_or_skip(&p)?,
                    Some(_) => continue,
                    None => {
                        eof = true;
                        dec.drain();
                    }
                }
            }
            let mut got = false;
            while let Some((f, ts)) = dec.receive_or_skip()? {
                got = true;
                self.place(f, ts, start_us)?;
            }
            if eof && !got {
                break;
            }
        }
        // To the file's end (its sound's length) with the last picture, then what the
        // encoder still holds.
        let v = self.video.as_mut().expect("video");
        let fps = f64::from(v.rate.0) / f64::from(v.rate.1);
        let end = self
            .total
            .map_or(v.n, |t| (t.as_secs_f64() * fps).round() as u64)
            .max(v.n.max(1));
        while self.video.as_ref().is_some_and(|v| v.n < end) {
            let Some(last) = self.video.as_ref().and_then(|v| v.last.clone()) else {
                break;
            };
            self.video.as_mut().expect("video").repeated += 1;
            self.emit(&last)?;
        }
        let v = self.video.as_mut().expect("video");
        let out = v.enc.finish()?;
        let (stream, rate) = (v.stream, v.rate);
        for e in out {
            let pts = v.written;
            v.written += 1;
            self.mux.write(
                stream,
                &e.data,
                pts,
                1,
                (rate.1 as i32, rate.0 as i32),
                e.keyframe,
                WRITE_WAIT,
            )?;
        }
        Ok(())
    }

    /// One decoded picture made ready and put on the frames its time falls on.
    fn place(&mut self, f: FrameRef, ts: Option<i64>, start_us: i64) -> io::Result<()> {
        let v = self.video.as_mut().expect("video");
        let fps = f64::from(v.rate.0) / f64::from(v.rate.1);
        let so_far = Duration::from_secs_f64(v.n as f64 / fps);
        let said = ts.map(|ts| file_time(ts, v.tb, start_us));
        let fits = said.filter(|&t| time_fits(t, so_far, self.total));
        if said.is_some() && fits.is_none() {
            v.mistimed += 1;
        }
        // (A time that can't be right: as a picture without one, after the one before it.)
        let t = fits.unwrap_or_else(|| {
            v.last_time
                .map_or(Duration::ZERO, |t| t + Duration::from_secs_f64(1.0 / fps))
        });
        v.last_time = Some(t);
        let planes = v.ready(f)?;
        let slot = (t.as_secs_f64() * fps).round() as u64;
        if slot < v.n {
            // Two pictures in one frame: the newer one shows from the next.
            if v.last.is_some() {
                v.dropped += 1;
            }
            v.last = Some(planes);
            return Ok(());
        }
        // Frames before this picture's: the last one again (from the start: this one).
        while self.video.as_ref().is_some_and(|v| v.n < slot) {
            let fill = self
                .video
                .as_ref()
                .and_then(|v| v.last.clone())
                .unwrap_or_else(|| planes.clone());
            self.video.as_mut().expect("video").repeated += 1;
            self.emit(&fill)?;
        }
        self.emit(&planes)?;
        self.video.as_mut().expect("video").last = Some(planes);
        Ok(())
    }

    /// The next output frame encoded and written, the sound brought up to it.
    fn emit(&mut self, planes: &[Plane]) -> io::Result<()> {
        let v = self.video.as_mut().expect("video");
        let out = v.enc.encode(planes, Fourcc::Shq0, v.n as i64, false)?;
        v.n += 1;
        let (stream, rate) = (v.stream, v.rate);
        for e in out {
            let pts = v.written;
            v.written += 1;
            self.mux.write(
                stream,
                &e.data,
                pts,
                1,
                (rate.1 as i32, rate.0 as i32),
                e.keyframe,
                WRITE_WAIT,
            )?;
        }
        let now = Duration::from_secs_f64(v.n as f64 * f64::from(rate.1) / f64::from(rate.0));
        // The sound half a second ahead of the pictures (the muxer interleaves).
        self.pump_audio(Some(now + Duration::from_millis(500)))?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        self.tell(false);
        Ok(())
    }

    /// The sound read, encoded and written up to `until` (`None`: to its end).
    fn pump_audio(&mut self, until: Option<Duration>) -> io::Result<()> {
        let Some(a) = self.audio.as_mut() else {
            return Ok(());
        };
        const BLOCK: usize = 4096;
        let mut buf = vec![0f32; BLOCK * 2];
        let (mut l, mut r) = (Vec::with_capacity(BLOCK), Vec::with_capacity(BLOCK));
        while !a.ended {
            let want_to = match until {
                Some(t) => (t.as_secs_f64() * f64::from(a.rate)) as u64,
                None => u64::MAX,
            };
            let want_to = a.total.map_or(want_to, |t| want_to.min(t));
            if a.pos >= want_to {
                if a.total.is_some_and(|t| a.pos >= t) {
                    a.ended = true;
                }
                break;
            }
            let n = ((want_to - a.pos).min(BLOCK as u64)) as usize;
            let got = a.reader.read(a.pos, &mut buf[..n * 2])?;
            if got == 0 {
                a.ended = true;
                break;
            }
            a.pos += got as u64;
            l.clear();
            r.clear();
            for k in 0..got {
                l.push(buf[2 * k] * a.gain);
                r.push(buf[2 * k + 1] * a.gain);
            }
            for (data, pts) in a.aac.push(&[&l[..], &r[..]])? {
                self.mux.write(
                    a.stream,
                    &data,
                    pts,
                    1024,
                    (1, a.rate as i32),
                    true,
                    WRITE_WAIT,
                )?;
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if until.is_none() {
                // (Sound alone: progress as it goes.)
                let done = Duration::from_secs_f64(a.pos as f64 / f64::from(a.rate));
                Self::tell_with(
                    self.progress,
                    &mut self.told,
                    self.started,
                    done,
                    self.total,
                    0,
                    false,
                );
            }
        }
        Ok(())
    }

    /// The output's length so far.
    fn done(&self) -> Duration {
        let v = self.video.as_ref().map_or(Duration::ZERO, |v| {
            Duration::from_secs_f64(v.n as f64 * f64::from(v.rate.1) / f64::from(v.rate.0))
        });
        let a = self.audio.as_ref().map_or(Duration::ZERO, |a| {
            Duration::from_secs_f64(a.pos as f64 / f64::from(a.rate))
        });
        v.max(a)
    }

    fn tell(&mut self, last: bool) {
        let done = self.done();
        let frames = self.video.as_ref().map_or(0, |v| v.n);
        Self::tell_with(
            self.progress,
            &mut self.told,
            self.started,
            done,
            self.total,
            frames,
            last,
        );
    }

    fn tell_with(
        progress: &mut dyn FnMut(&ConvertProgress),
        told: &mut Instant,
        started: Instant,
        done: Duration,
        total: Option<Duration>,
        frames: u64,
        last: bool,
    ) {
        if !last && told.elapsed() < Duration::from_millis(250) {
            return;
        }
        *told = Instant::now();
        let secs = started.elapsed().as_secs_f64().max(1e-3);
        progress(&ConvertProgress {
            done,
            total,
            fraction: total
                .filter(|t| !t.is_zero())
                .map(|t| (done.as_secs_f64() / t.as_secs_f64()).clamp(0.0, 1.0)),
            frames,
            speed: done.as_secs_f64() / secs,
        });
    }
}

impl VideoOut {
    /// A decoded picture as the output's: 4:2:0, deinterlaced, upright, its size, limited
    /// range.
    fn ready(&mut self, f: FrameRef) -> io::Result<Vec<Plane>> {
        // SAFETY: a FrameRef points at a live frame (its contract).
        let flags = unsafe { (*f.0).flags };
        let frame_interlaced = flags & FLAG_INTERLACED != 0;
        let tff = if frame_interlaced {
            flags & FLAG_TOP_FIELD_FIRST != 0
        } else {
            self.file_tff
        };
        let deint = match self.deinterlace {
            Deinterlace::On => true,
            Deinterlace::Off => false,
            Deinterlace::Auto => frame_interlaced || self.file_interlaced,
        };
        // (RGB, which may say it is full range, comes out limited: narrowed twice before.)
        let full_range = f.full_range() && !f.is_rgb();
        // Quarter turns counter-clockwise (the display matrix's; any other angle as it is).
        let rotation = self.src.rotation % 360;
        let quarters = if rotation.is_multiple_of(90) {
            rotation / 90
        } else {
            0
        };
        let mut planes = if deint || quarters != 0 {
            // At its own size first: the fields' lines apart, then turned, then scaled.
            let pic = Picture {
                size: None,
                ..self.src.clone()
            };
            let vf = pic.convert(
                f,
                &mut self.scaler,
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                0,
            )?;
            let mut p = i420_planes(vf);
            if deint {
                let now: Vec<Vec<u8>> = p.iter().map(|x| x.data.clone()).collect();
                for (k, pl) in p.iter_mut().enumerate() {
                    let prev = self.prev.as_ref().map(|v| v[k].as_slice());
                    deinterlace_plane(&mut pl.data, prev, pl.width, pl.height, tff);
                }
                self.prev = Some(now);
                self.deinterlaced += 1;
            }
            if quarters != 0 {
                p = p
                    .iter()
                    .map(|pl| crate::player::turn(pl, quarters))
                    .collect();
            }
            if (p[0].width, p[0].height) != self.size {
                p = crate::gateway::scale_planes(
                    &p,
                    Fourcc::Shq0,
                    self.size.0,
                    self.size.1,
                    &mut self.scaler2,
                    &mut self.scaled2,
                )?;
            }
            p
        } else {
            let pic = Picture {
                size: Some(self.size),
                ..self.src.clone()
            };
            let vf = pic.convert(
                f,
                &mut self.scaler,
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                0,
            )?;
            i420_planes(vf)
        };
        if full_range {
            crate::player::to_limited(&mut planes);
        }
        Ok(planes)
    }
}

/// An I420 picture's planes, each with its size.
fn i420_planes(f: VideoFrame) -> Vec<Plane> {
    let (w, h) = (f.width, f.height);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    f.planes
        .into_iter()
        .zip([(w, h), (cw, ch), (cw, ch)])
        .map(|(d, (width, height))| Plane {
            width,
            height,
            data: d.data,
        })
        .collect()
}

/// `AV_FRAME_FLAG_INTERLACED` and `AV_FRAME_FLAG_TOP_FIELD_FIRST` (FFmpeg's frame flags).
const FLAG_INTERLACED: c_int = 1 << 3;
const FLAG_TOP_FIELD_FIRST: c_int = 1 << 4;

/// The encoder for `ec`, opened as every encoder is
/// ([`crate::encode::open_video_encoder`]): with `gpu` the GPU's for its codec where it
/// opens (the CPU's first on a machine set to the CPU), else the CPU's.
fn open_video(
    ff: &crate::Ffmpeg,
    ec: &EncoderConfig,
    gpu: bool,
) -> io::Result<(FfEncoder, &'static str)> {
    let side = if gpu {
        crate::encode::Side::Any
    } else {
        crate::encode::Side::Cpu
    };
    let need = crate::encode::Need {
        global_header: true,
        must_have: true,
    };
    let (e, b, _) = crate::encode::open_video_encoder(ff, ec, side, need)?;
    Ok((e, b.label()))
}

/// How a preview copy of the stream `s` is encoded, at `bitrate`: a quarter more at the
/// most, over two seconds' buffer, on two threads; its colour and its samples' shape said
/// as the file says them (RGB is made BT.709).
fn preview_encode(s: &StreamInfo, bitrate: u64) -> ffi::FileEncode {
    let rgb = ffi::is_rgb(ffi::pix_fmt(s.pix_fmt));
    let (x, y) = s.sample_aspect;
    ffi::FileEncode {
        max_rate: bitrate + bitrate / 4,
        buffer: 2 * bitrate,
        threads: 2,
        space: if rgb {
            ff::AVColorSpace::AVCOL_SPC_BT709
        } else {
            s.color_space
        },
        primaries: s.color_primaries,
        trc: s.color_trc,
        sample_aspect: if s.rotation % 180 == 90 {
            (y, x)
        } else {
            (x, y)
        },
    }
}

/// The output's frame rate: the one asked for, else the source's average as the nearest
/// common rate within 2 %, else as it is (in thousandths), 1 to 120.
fn pick_rate(want: Option<(u32, u32)>, avg: f64, base: f64) -> (u32, u32) {
    if let Some(r) = want.filter(|r| r.0 > 0 && r.1 > 0) {
        return r;
    }
    let r = if avg > 0.0 {
        avg
    } else if base > 0.0 {
        base
    } else {
        30.0
    };
    const COMMON: [(u32, u32); 9] = [
        (24000, 1001),
        (24, 1),
        (25, 1),
        (30000, 1001),
        (30, 1),
        (48, 1),
        (50, 1),
        (60000, 1001),
        (60, 1),
    ];
    let near = COMMON
        .iter()
        .map(|&(n, d)| ((r - f64::from(n) / f64::from(d)).abs() / r, (n, d)))
        .min_by(|a, b| a.0.total_cmp(&b.0));
    match near {
        Some((e, nd)) if e <= 0.02 => nd,
        _ => {
            let k = (r.clamp(1.0, 120.0) * 1000.0).round() as u32;
            let g = gcd(u64::from(k), 1000) as u32;
            (k / g, 1000 / g)
        }
    }
}

/// Bits a second for a picture of `size` at `fps`: about 0.12 bit a pixel for H.264
/// (1080p30: 7.5 Mbit/s), 0.6 of that for HEVC and AV1; 1 to 60 Mbit/s.
fn default_bitrate(codec: Codec, (w, h): (usize, usize), fps: f64) -> u64 {
    let k = if codec == Codec::H264 { 0.12 } else { 0.072 };
    ((w * h) as f64 * fps * k).clamp(1e6, 60e6) as u64
}

/// One plane deinterlaced in place, one picture a frame: the first field's lines kept
/// (`tff`: the top's, even lines), the other's rebuilt. A sample of the other field that
/// hasn't changed since `prev` (nor its neighbours above and below) is kept as it is (a
/// still part keeps its full detail); one that moved is made from the lines above and
/// below along the direction they match best (an edge kept sharp), a little moved: half
/// of each.
fn deinterlace_plane(data: &mut [u8], prev: Option<&[u8]>, w: usize, h: usize, tff: bool) {
    if h < 3 || w == 0 || data.len() < w * h {
        return;
    }
    let src = data.to_vec();
    let at =
        |y: usize, x: isize| -> i32 { i32::from(src[y * w + x.clamp(0, w as isize - 1) as usize]) };
    let first = if tff { 1 } else { 0 };
    for y in (first..h).step_by(2) {
        // The kept lines around it (both of the kept field).
        let up = if y == 0 { 1 } else { y - 1 };
        let dn = if y + 1 < h { y + 1 } else { y - 1 };
        for x in 0..w {
            let xi = x as isize;
            let (a0, b0) = (at(up, xi), at(dn, xi));
            let mut best = ((a0 - b0).abs(), (a0 + b0 + 1) / 2);
            for d in [-1isize, 1] {
                let (a, b) = (at(up, xi + d), at(dn, xi - d));
                // (Straight up and down unless a slant matches clearly better.)
                if (a - b).abs() + 8 < best.0 {
                    best = ((a - b).abs(), (a + b + 1) / 2);
                }
            }
            let spatial = best.1;
            let i = y * w + x;
            let own = i32::from(src[i]);
            let v = match prev {
                Some(p) if p.len() >= w * h => {
                    let d = |k: usize| (i32::from(src[k]) - i32::from(p[k])).abs();
                    let moved = d(i).max(d(up * w + x)).max(d(dn * w + x));
                    if moved < 10 {
                        own
                    } else if moved < 24 {
                        (own + spatial + 1) / 2
                    } else {
                        spatial
                    }
                }
                _ => spatial,
            };
            data[i] = v.clamp(0, 255) as u8;
        }
    }
}

/// Runs `job` on a thread of its own at a low priority, which ends with it: the caller's
/// thread keeps its own (without the right to, a program can't raise a lowered one
/// again). What the job tells reaches `progress` on the caller's thread, the job waiting
/// until it returns.
fn at_low_priority<R: Send>(
    progress: &mut dyn FnMut(&ConvertProgress),
    job: impl FnOnce(&mut dyn FnMut(&ConvertProgress)) -> io::Result<R> + Send,
) -> io::Result<R> {
    let (tell, told) = std::sync::mpsc::channel::<ConvertProgress>();
    let (heard, hear) = std::sync::mpsc::channel::<()>();
    // (`move`: the channels' ends here go with a panic of `progress`, which ends the job.)
    std::thread::scope(move |s| {
        let t = std::thread::Builder::new()
            .name("idn-convert".into())
            .spawn_scoped(s, move || {
                idn_common::rt::background_this_thread();
                job(&mut |p: &ConvertProgress| {
                    if tell.send(p.clone()).is_err() || hear.recv().is_err() {
                        std::panic::resume_unwind(Box::new("the progress callback panicked"));
                    }
                })
            })?;
        for p in told {
            progress(&p);
            let _ = heard.send(());
        }
        t.join().unwrap_or_else(|e| std::panic::resume_unwind(e))
    })
}

/// The finished `part` on the disk and named `output`; removed when it can't be.
fn put_in_place(part: &Path, output: &Path) -> io::Result<()> {
    idn_common::fsutil::put_in_place(part, output).inspect_err(|_| {
        let _ = std::fs::remove_file(part);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The job runs on a thread of its own, its progress is told on the caller's, and the
    /// caller's priority is as it was.
    /// A gap inside the file is filled; a time far past its end is no time at all, and one
    /// a little past it, or in a file longer than it says, is.
    #[test]
    fn a_time_far_past_the_file_is_not_believed() {
        let s = Duration::from_secs;
        let hour = Some(s(3600));
        assert!(time_fits(s(3000), s(1), hour), "a gap inside the file");
        assert!(time_fits(s(3605), s(3599), hour));
        assert!(!time_fits(s(90_000), s(1), hour));
        assert!(!time_fits(s(3700), s(3599), hour));
        // Longer than it says: on from the pictures before.
        assert!(time_fits(s(5001), s(5000), hour));
        assert!(time_fits(s(1), s(5000), hour), "earlier");
        // No length said.
        assert!(time_fits(s(300), s(0), None));
        assert!(!time_fits(s(90_000), s(80_000), None));
        assert!(time_fits(Duration::MAX, s(0), Some(Duration::MAX)));
    }

    #[test]
    fn a_conversion_leaves_the_callers_priority_alone() {
        #[cfg(target_os = "linux")]
        // SAFETY: a plain question about this thread.
        let nice =
            || unsafe { libc::getpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t) };
        #[cfg(not(target_os = "linux"))]
        let nice = || 0;
        let (me, before) = (std::thread::current().id(), nice());
        let mut told = Vec::new();
        let r = at_low_priority(
            &mut |p| told.push((p.frames, std::thread::current().id())),
            |tell| {
                for frames in 1..=2 {
                    tell(&ConvertProgress {
                        done: Duration::ZERO,
                        total: None,
                        fraction: None,
                        frames,
                        speed: 1.0,
                    });
                }
                Ok((std::thread::current().id(), nice()))
            },
        );
        let (job, low) = r.unwrap();
        assert_ne!(job, me);
        assert!(low >= before);
        assert_eq!(told, [(1, me), (2, me)]);
        assert_eq!(nice(), before);
        let e = at_low_priority(&mut |_| {}, |_| Err::<(), _>(io::Error::other("no")));
        assert_eq!(e.unwrap_err().to_string(), "no");
    }

    /// A finished file that can't take its place leaves no part behind.
    #[test]
    fn a_part_that_cant_be_put_in_place_is_removed() {
        let d = std::env::temp_dir().join(format!("idn-convert-place-{}", std::process::id()));
        // A folder where the output should go: no file can replace it.
        let output = d.join("ready.mp4");
        std::fs::create_dir_all(&output).unwrap();
        let part = d.join("ready.mp4.part");
        std::fs::write(&part, b"whole").unwrap();
        assert!(put_in_place(&part, &output).is_err());
        assert!(!part.exists() && output.is_dir());
        // Where it can: there, under its name.
        std::fs::write(&part, b"whole").unwrap();
        let free = d.join("free.mp4");
        put_in_place(&part, &free).unwrap();
        assert!(!part.exists());
        assert_eq!(std::fs::read(&free).unwrap(), b"whole");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sizes_fit_and_stay_even() {
        assert_eq!(fit_within((1920, 1080), None, 2), (1920, 1080));
        assert_eq!(
            fit_within((3840, 2160), Some((1920, 1080)), 2),
            (1920, 1080)
        );
        assert_eq!(fit_within((1080, 1920), Some((1920, 1080)), 2), (608, 1080));
        assert_eq!(fit_within((1280, 720), Some((1920, 1080)), 2), (1280, 720));
        assert_eq!(fit_within((721, 481), None, 2), (720, 480));
        assert_eq!(fit_within((721, 481), Some((1920, 1080)), 2), (720, 480));
        assert_eq!(fit_within((1366, 768), Some((1280, 720)), 2), (1280, 720));
        // Down to 2, no further; a limit of nothing is none.
        assert_eq!(fit_within((100, 8), Some((50, 50)), 2), (50, 4));
        assert_eq!(fit_within((3000, 1), Some((300, 300)), 2), (300, 2));
        assert_eq!(fit_within((10, 10), Some((50, 50)), 2), (10, 10));
        assert_eq!(fit_within((1, 1), None, 2), (2, 2));
        assert_eq!(fit_within((721, 481), Some((0, 0)), 2), (720, 480));
    }

    /// A preview copy's size: even, never larger than the video, its shape kept.
    #[test]
    fn a_preview_copys_size() {
        assert_eq!(preview_size((1920, 1080), 540), (960, 540));
        assert_eq!(preview_size((1280, 720), 360), (640, 360));
        assert_eq!(preview_size((640, 361), 540), (638, 360));
        assert_eq!(preview_size((1080, 1920), 540), (304, 540));
        assert_eq!(preview_size((720, 576), 540), (676, 540));
        assert_eq!(preview_size((5000, 2), 540), (5000, 2));
        assert_eq!(preview_size((2, 5000), 540), (2, 540));
        assert_eq!((aac_rate(48_000), aac_rate(44_100)), (48_000, 44_100));
        assert_eq!((aac_rate(192_000), aac_rate(4_000)), (96_000, 8_000));
    }

    #[test]
    fn rates_snap_to_common_ones() {
        assert_eq!(pick_rate(None, 29.97, 29.97), (30000, 1001));
        assert_eq!(pick_rate(None, 29.6, 30.0), (30000, 1001));
        assert_eq!(pick_rate(None, 25.0, 50.0), (25, 1));
        assert_eq!(pick_rate(None, 0.0, 0.0), (30, 1));
        assert_eq!(pick_rate(None, 12.5, 12.5), (25, 2));
        assert_eq!(pick_rate(Some((50, 1)), 25.0, 25.0), (50, 1));
        assert!(
            rates_differ(29.6, 30.0) && !rates_differ(29.97, 29.97) && !rates_differ(0.0, 30.0)
        );
    }

    #[test]
    fn deinterlacing_rebuilds_the_other_field_where_it_moved() {
        // Combing: even lines 200, odd lines 50 (the second field elsewhere).
        let (w, h) = (8, 8);
        let mut d: Vec<u8> = (0..h)
            .flat_map(|y| vec![if y % 2 == 0 { 200 } else { 50 }; w])
            .collect();
        deinterlace_plane(&mut d, None, w, h, true);
        assert!(d.iter().all(|&v| v == 200), "{d:?}");
        // Still since the last picture: kept as it is.
        let still: Vec<u8> = (0..w * h).map(|i| (i * 3 % 256) as u8).collect();
        let mut s = still.clone();
        deinterlace_plane(&mut s, Some(&still), w, h, true);
        assert_eq!(s, still);
        // Bottom field first: the odd lines kept.
        let mut b: Vec<u8> = (0..h)
            .flat_map(|y| vec![if y % 2 == 0 { 200 } else { 50 }; w])
            .collect();
        deinterlace_plane(&mut b, None, w, h, false);
        assert!(b.iter().all(|&v| v == 50), "{b:?}");
    }

    #[test]
    fn planes_turn_and_ranges_narrow() {
        let p = Plane {
            width: 3,
            height: 2,
            data: vec![1, 2, 3, 4, 5, 6],
        };
        // 1 2 3      3 6
        // 4 5 6  ->  2 5   (90° counter-clockwise)
        //            1 4
        let turn = crate::player::turn;
        let r = turn(&p, 1);
        assert_eq!(
            (r.width, r.height, r.data.clone()),
            (2, 3, vec![3, 6, 2, 5, 1, 4])
        );
        assert_eq!(turn(&r, 3).data, p.data);
        assert_eq!(turn(&p, 2).data, vec![6, 5, 4, 3, 2, 1]);
        let mut planes = vec![
            Plane {
                width: 2,
                height: 1,
                data: vec![0, 255],
            },
            Plane {
                width: 1,
                height: 1,
                data: vec![128],
            },
            Plane {
                width: 1,
                height: 1,
                data: vec![255],
            },
        ];
        crate::player::to_limited(&mut planes);
        assert_eq!(planes[0].data, vec![16, 235]);
        assert_eq!((planes[1].data[0], planes[2].data[0]), (128, 240));
        assert_eq!(default_bitrate(Codec::H264, (1920, 1080), 30.0), 7_464_960);
    }
}
