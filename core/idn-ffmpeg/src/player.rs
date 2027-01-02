//! Files as sources (R.12): a video file played in real time as an IDN output.
//!
//! Every receiver can watch: the file is decoded (any format FFmpeg reads) and sent as
//! SpeedHQ, as chosen for codecs receivers can't take as they are. When the
//! file's video is H.264 or HEVC without B-frames and with keyframes at most about 2 s
//! apart, IDN inputs that take that codec (`codec/1`) get the file's own compressed
//! pictures, with no encode. An input that joins between the file's keyframes gets
//! encoded pictures (the GPU's, or SpeedHQ without one) until the next keyframe.
//!
//! ```no_run
//! # fn run(p: &idn_open_protocol::api::Publisher) -> std::io::Result<()> {
//! use idn_ffmpeg::player::{FilePlayer, PlayerConfig};
//! use idn_open_protocol::api::OutputConfig;
//! use std::sync::Arc;
//!
//! let ff = Arc::new(idn_ffmpeg::Ffmpeg::probe());
//! let player = FilePlayer::open(p, OutputConfig::new("Welcome video"), "/srv/media/welcome.mp4", ff, PlayerConfig::default())?;
//! player.pause();
//! player.seek(std::time::Duration::from_secs(30));
//! player.resume();
//! # Ok(()) }
//! ```

use idn_common::sync::{CondvarOk as _, LockOk as _};
mod list;
mod picture;
mod remote;
pub use list::{
    ListConfig, ListItem, ListPlayer, ListStatus, MAX_ITEMS, Refused, Skipped,
    number as number_items,
};
pub use picture::{
    PICTURE, PictureAnswer, PictureAsk, PictureForm, PictureLimits, PictureStage, ReadPicture,
    picture_answer, picture_main, read_picture,
};
pub use remote::{CLIP_PLAYER, Command, FilePlay, ListReport, Report, hide_paths, show_paths};

use crate::Ffmpeg;
use crate::ffi::{
    Demuxer, Description, FileDecoder, Frame, FrameRef, ReadPacket, Resampler, Scaler, StreamInfo,
    address_wait,
};
use crate::places::Places;
use crate::steps;
pub use crate::steps::{Look, Playing, Watch};
use ffmpeg_sys_next as ff;
use idn_common::backoff::Backoff;
use idn_open_protocol::api::{AudioBlock, Output, OutputConfig, PlanarFrame, Publisher};
use idn_open_protocol::codec::{
    Codec, CodecOutput, CodedAudio, CodedPicture, DEFAULT_MAX_ENCODERS, EncoderConfig,
    EncoderFactory, VideoEncoder,
};
use idn_open_protocol::shq::Fourcc;
use idn_open_protocol::thin::Thin;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod convert;
mod errors;
mod memory;
mod passthrough;
mod pick;
use crate::Way;

pub use convert::*;
use errors::Errors;
use memory::*;
use on_time::{Facts, HandingOver, OnTime};
pub(crate) use passthrough::*;
use pick::{Pick, fourcc_of};

#[cfg(all(feature = "gpu", target_os = "linux"))]
mod on_gpu;
mod on_time;
mod play_audio;
mod play_control;
mod play_video;

/// How a file plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerConfig {
    /// Start again at the end (a pre-service loop).
    pub looped: bool,
    /// Send H.264/HEVC files' own pictures to IDN inputs that take them (default on).
    pub pass_through: bool,
    /// Offer compressed video at all (the file's own, or the GPU's encode to inputs that
    /// ask for it; default on). Off: SpeedHQ to everyone (testing a SpeedHQ path with a
    /// file).
    pub compressed: bool,
    /// Start paused (on the first picture).
    pub paused: bool,
    /// Remember, per machine, that software decoding beat the hardware decoder for a
    /// codec at a picture size (a 4K download from the GPU can cost more than decoding
    /// on the CPU), and start in software next time instead of measuring again for a
    /// GOP's length (default on; kept in the library's state directory).
    pub remember_decoder: bool,
    /// Where to decode video: automatic (the GPU first, software if the GPU's download
    /// proves slow, as measured), the GPU (its pictures downloaded on helper threads, a
    /// few at once, while the next ones decode) or software. `None` (the default): the
    /// [`Ffmpeg`]'s setting ([`Ffmpeg::set_decoder`], `IDN_DECODER`, else the machine's
    /// in the IDN Node: [`Ffmpeg::decoding`]).
    pub decoder: Option<crate::DecoderChoice>,
    /// What the decoder does while nothing needs the pictures as samples (every receiver
    /// takes the file's own compressed pictures, no tap): see [`IdleDecode`].
    pub idle: IdleDecode,
    /// At most about this many pictures a second as samples (a switcher's program rate):
    /// of a file at twice that or more, the pictures between are decoded (later ones
    /// depend on them) but neither downloaded from the GPU nor converted; receivers
    /// passing the file's own pictures through still get every one. `None` (the
    /// default): every picture. A 4K60 file on a 2160p30 program spent 25 ms a picture
    /// on downloads, fell behind and paused its sound (gaps in the program's sound).
    pub picture_rate: Option<(u32, u32)>,
    /// Send the pictures of a file of 10 bits or more in 10 bits (default on; 12-bit ones
    /// as 10). Off: in 8 bits, as a file of 8 bits always is. 10 bits cost more CPU, memory
    /// and network. A picture with alpha and an RGB one go out in 8 bits. So does an output
    /// described by the application ([`OutputConfig::color_info`]) as 8 bits.
    /// `IDN_PLAYER_10BIT=0` turns it off for the whole program.
    pub ten_bit: bool,
    /// The most memory, MB, the pictures read ahead and waiting for their time take (256 by
    /// default): at it, reading waits for one to be shown, but for two pictures at least,
    /// and while a file with sound has hardly any of it left (one that stores its sound
    /// after its pictures). About 300 ms are read ahead below it; a 2160p picture of 10 bits
    /// takes 25 MB, one of 8 bits 12 MB. Pictures kept on the GPU aren't counted.
    pub read_ahead_mb: u32,
    /// Where in the file it starts (default: at its beginning): as sought there before its
    /// first picture, which isn't shown.
    pub start_at: Duration,
}

/// The default of [`PlayerConfig::read_ahead_mb`]: 300 ms of 2160p60 in 8 bits.
const READ_AHEAD_MB: u32 = 256;

/// A player's decoding while nothing needs its pictures as samples
/// ([`Output::needs_pictures`]): every receiver passes the file's compressed pictures
/// through, and nothing taps the output (a 4K file's
/// download from the GPU and conversion cost about 2.5 cores for nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdleDecode {
    /// Keep decoding but leave the pictures on the GPU (no download, no conversion): a
    /// receiver that then needs them gets them from the next picture. Most of the cost
    /// saved with the GPU decoding; with software decoding the decode itself stays.
    #[default]
    Warm,
    /// Decode and convert every picture, needed or not (as before).
    Always,
    /// Stop decoding: a receiver that then needs pictures waits for the file's next
    /// keyframe (at most about 2.5 s with pass-through).
    Stop,
    /// As `Stop`, but go on decoding for this long after a receiver connects, so one that
    /// needs pictures mostly finds them at once.
    StopAfter(Duration),
}

impl Default for PlayerConfig {
    fn default() -> Self {
        PlayerConfig {
            looped: false,
            pass_through: true,
            compressed: true,
            paused: false,
            remember_decoder: true,
            decoder: None,
            idle: IdleDecode::Warm,
            picture_rate: None,
            ten_bit: true,
            read_ahead_mb: READ_AHEAD_MB,
            start_at: Duration::ZERO,
        }
    }
}

/// What a player is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerState {
    Playing,
    Paused,
    /// At the end (not looping): the last picture stays on.
    Ended,
    /// The file can't be read. A looped one ([`PlayerConfig::looped`]) is opened again
    /// until it can, and is then playing again; any other has ended.
    Failed(String),
}

/// A player's status, from [`FilePlayer::status`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerStatus {
    pub state: PlayerState,
    /// Where it is in the file.
    pub position: Duration,
    /// The file's length, if it says.
    pub duration: Option<Duration>,
    /// The video, e.g. `"h264 1920x1080"`; `None` for sound only.
    pub video: Option<String>,
    /// IDN inputs can get the file's own pictures; if not, why.
    pub pass_through: Result<Codec, String>,
    /// The video decoder in use, once a picture came out: codec and the GPU decoder
    /// ("VA-API", "NVDEC", "D3D11VA") or "software".
    pub decoder: Option<String>,
    /// Average time to decode and convert a picture, in milliseconds.
    pub decode_ms: f64,
    /// How far presentation was pushed back to keep sound and picture together when
    /// pictures came out of the decoder after their time (the decoder's own latency).
    pub shifted: Duration,
    /// Pictures of a file with sound sent without their planes (their coded data still
    /// to receivers passing it through) because they came over four frames late: the
    /// sound kept its time.
    pub late_pictures: u64,
    /// Times the decoder rested until a keyframe to keep up with the sound (a file with
    /// sound whose pictures came out over four frames late).
    pub caught_up: u64,
    /// Failures to decode or convert a picture or to hand it over, also those not logged: a
    /// video nothing here decodes is said once.
    pub video_errors: u64,
    /// What its clock runs at: `"site"` (the site clock's rate, while this machine's is
    /// usable) or `"own"` (this machine's).
    pub paced_by: &'static str,
}

enum Cmd {
    Pause,
    Resume,
    Seek(Duration),
}

impl PlayerStatus {
    /// As a file begins, paused or playing: nothing decoded or sent yet.
    fn first(
        paused: bool,
        duration_us: Option<i64>,
        video: Option<String>,
        pass_through: Result<Codec, String>,
    ) -> Self {
        PlayerStatus {
            state: if paused {
                PlayerState::Paused
            } else {
                PlayerState::Playing
            },
            position: Duration::ZERO,
            duration: duration_us.map(|us| Duration::from_micros(us as u64)),
            video,
            pass_through,
            decoder: None,
            decode_ms: 0.0,
            shifted: Duration::ZERO,
            late_pictures: 0,
            caught_up: 0,
            video_errors: 0,
            paced_by: "own",
        }
    }
}

struct Control {
    cmds: Mutex<VecDeque<Cmd>>,
    status: Mutex<PlayerStatus>,
    /// (The file's own flag: it ends a wait on the network too, so a stop doesn't wait for
    /// a server gone quiet.)
    stop: Arc<AtomicBool>,
    /// The application's GPU ([`FilePlayer::use_gpu`]): pictures the GPU decodes kept
    /// there while only this process's inputs on that GPU take them (§E.27).
    #[cfg(feature = "gpu")]
    gpu: Mutex<Option<idn_open_protocol::gpu::GpuHandIn>>,
    /// What decoding the next packet does first: hang, or end by a fault.
    #[cfg(test)]
    fault: Mutex<Option<fn()>>,
}

impl Control {
    /// A player's control as it begins with `status`; `stop` is its file's own flag.
    fn new(status: PlayerStatus, stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Control {
            cmds: Mutex::default(),
            status: Mutex::new(status),
            stop,
            #[cfg(feature = "gpu")]
            gpu: Mutex::new(None),
            #[cfg(test)]
            fault: Mutex::default(),
        })
    }
}

/// A media file opened, for [`FilePlayer::play`]: what an address may be waited for is
/// over, and nothing plays or is sent yet.
pub struct MediaFile {
    path: String,
    demux: Demuxer,
    video: Option<usize>,
    audio: Option<usize>,
    pass: Result<PassThrough, String>,
}

impl MediaFile {
    /// How long each of its pictures shows, on average; zero: not known, or it has none.
    pub fn picture_length(&self) -> Duration {
        let rate = self.video.map(|v| self.demux.streams[v].frame_rate);
        match rate {
            Some((n, d)) if n > 0 && d > 0 => Duration::from_secs_f64(f64::from(d) / f64::from(n)),
            _ => Duration::ZERO,
        }
    }

    /// Opens `path` and reads what it holds; whether its own pictures can go out as they
    /// are is looked at when `cfg` has pass-through (the rest of `cfg` isn't used here).
    pub fn open(path: impl AsRef<Path>, cfg: &PlayerConfig) -> io::Result<Self> {
        MediaFile::open_until(path, cfg, Default::default())
    }

    /// As [`MediaFile::open`], a network address waited for no longer once `stop` is set: for
    /// one this side listens at ([`waits_for_caller`]), which is waited at as long as it
    /// takes. (What plays the file then stops by the same flag: not set it once it is open.)
    pub fn open_until(
        path: impl AsRef<Path>,
        cfg: &PlayerConfig,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let path = path.as_ref().to_string_lossy().into_owned();
        let mut demux = Demuxer::open_until(&path, stop)?;
        // (Read a little before it plays: not waited for longer than the opening.)
        demux.set_read_timeout(Some(address_wait()));
        let video = demux.streams.iter().position(|s| s.video);
        let audio = demux.streams.iter().position(|s| !s.video);
        if video.is_none() && audio.is_none() {
            // (An address may hold a login or a key: hidden, as in the opening's errors.)
            let shown = crate::mux::redact(&path);
            return Err(io::Error::other(format!("{shown}: no video or audio")));
        }
        let pass = match video {
            // (Looked at by reading on, and a caller's stream comes once.)
            Some(_) if demux.read_once() => Err("a caller's stream".to_owned()),
            Some(v) if cfg.pass_through && cfg.compressed => pass_through(&mut demux, v),
            Some(_) => Err("off".to_owned()),
            None => Err("no video".to_owned()),
        };
        demux.rewind()?;
        limit_reads(&mut demux);
        Ok(MediaFile {
            path,
            demux,
            video,
            audio,
            pass,
        })
    }

    /// Its path or address, as opened.
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// Whether `path` is an address this side listens at (`tcp://0.0.0.0:9000?listen=1`): opening
/// it waits for its sender, as long as it takes.
pub fn waits_for_caller(path: &str) -> bool {
    path.contains("://") && crate::ffi::listens(path)
}

/// How long a player's thread, or a list's or one of its items', has to end when it is
/// stopped. One that doesn't is left then (it reads a file on a share whose server is gone,
/// say): it sends nothing more, and ends when what holds it does.
const STOP_WAIT: Duration = Duration::from_secs(3);

/// What plays from an address waits no longer for its next bytes than for its opening: a
/// server gone without a word is then a file that can't be read, not one that plays on
/// with its last picture. (Not a caller's stream, which may be quiet, nor a file here.)
fn limit_reads(demux: &mut Demuxer) {
    let limit = (!demux.read_once()).then(address_wait);
    demux.set_read_timeout(limit);
}

/// Waits for the thread `t` of what was just stopped, [`STOP_WAIT`] at most.
fn wait_stopped(t: std::thread::JoinHandle<()>) {
    let _rests = steps::rests();
    if !idn_common::worker::join_within(t, STOP_WAIT) {
        idn_open_protocol::log::log(
            "player: stopped, but it doesn't end (its file, its decoder or the graphics driver \
             doesn't answer): left to end by itself",
        );
    }
}

/// A file playing as an output. Dropping it stops the output.
pub struct FilePlayer {
    out: Arc<Output>,
    ctl: Arc<Control>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FilePlayer {
    /// Opens `path` and starts an output for it (`out_cfg`, whose frame rate becomes
    /// the file's). With pass-through, the output offers the file's codec besides the
    /// GPU's (`out_cfg.codec`'s policy is kept).
    pub fn open(
        publisher: &Publisher,
        out_cfg: OutputConfig,
        path: impl AsRef<Path>,
        ff: Arc<Ffmpeg>,
        cfg: PlayerConfig,
    ) -> io::Result<Self> {
        Self::play(publisher, out_cfg, MediaFile::open(path, &cfg)?, ff, cfg)
    }

    /// Starts an output for `file`, opened before (with the same pass-through as `cfg` has),
    /// as [`open`](Self::open) does: no address is waited for here.
    pub fn play(
        publisher: &Publisher,
        mut out_cfg: OutputConfig,
        file: MediaFile,
        ff: Arc<Ffmpeg>,
        mut cfg: PlayerConfig,
    ) -> io::Result<Self> {
        let MediaFile {
            demux,
            video,
            audio,
            pass,
            ..
        } = file;
        if let Some(v) = video {
            let (n, d) = demux.streams[v].frame_rate;
            if n > 0 && d > 0 {
                out_cfg.frame_rate = (n as u32, d as u32);
            }
        }
        // The file's colour, so receivers convert (and tone-map HDR) as it was made.
        // (A description of the application's own stands.)
        let own_colour = out_cfg.color_info.is_none();
        let stream = video.map(|v| stream_description(&demux.streams[v]));
        if let Some(d) = &stream {
            describe(d, &mut out_cfg.color);
        }
        let policy = out_cfg.codec.as_ref().map(|c| c.policy).unwrap_or_default();
        let mbps = out_cfg.codec.as_ref().map_or(8.0, |c| c.mbps_1080p);
        let max_encoders = out_cfg.codec.as_ref().map(|c| c.max_encoders);
        out_cfg.codec = cfg.compressed.then(|| CodecOutput {
            encoder: Arc::new(WithFileCodec {
                gpu: ff.clone(),
                file: pass.as_ref().ok().map(|p| p.codec),
            }),
            policy,
            mbps_1080p: mbps,
            ndi: None,
            fixed: false,
            max_encoders: max_encoders.unwrap_or(DEFAULT_MAX_ENCODERS),
        });
        let out = Arc::new(Output::new(publisher, out_cfg)?);
        cfg.ten_bit = may_send_ten(&out, cfg.ten_bit, own_colour);
        if own_colour {
            out.set_bits(stream.map_or(8, |d| sent_bits(d.format, cfg.ten_bit)));
        }
        let vinfo = video.map(|v| {
            let s = &demux.streams[v];
            format!("{} {}x{}", codec_name(s.codec_id), s.width, s.height)
        });
        let codec = pass.as_ref().map(|p| p.codec).map_err(Clone::clone);
        let mut status = PlayerStatus::first(cfg.paused, demux.duration_us, vinfo, codec);
        // (Said so before its first picture too: whoever starts it again asks for this place.)
        status.position = cfg.start_at;
        let ctl = Control::new(status, demux.stop_flag());
        if !cfg.start_at.is_zero() {
            ctl.cmds.lock_ok().push_back(Cmd::Seek(cfg.start_at));
        }
        let (o, c) = (out.clone(), ctl.clone());
        let thread = std::thread::Builder::new()
            .name("idn-file-player".into())
            .spawn(move || {
                let _on = steps::enter(c.stop.clone());
                let mut p = Play::new(demux, video, audio, pass.ok(), o, c.clone(), cfg, ff);
                p.describe = own_colour;
                p.comes_back = p.cfg.looped;
                if let Err(e) = p.run() {
                    c.status.lock_ok().state = PlayerState::Failed(e.to_string());
                }
            })?;
        Ok(FilePlayer {
            out,
            ctl,
            thread: Some(thread),
        })
    }

    /// The output the file plays on.
    pub fn output(&self) -> &Arc<Output> {
        &self.out
    }

    /// The application's GPU (its wgpu device): while only this process's inputs on it
    /// take the output's pictures ([`Output::gpu_only`]), pictures decoded on the GPU
    /// (VA-API) stay there, never downloaded (§E.27): in 16 bits a sample those that go out
    /// in 10 ([`PlayerConfig::ten_bit`]), which the output then rounds on this GPU for inputs
    /// that take 8 ([`Output::use_gpu`]: called by the player when the first one comes). A
    /// picture to be turned, or in full range, is downloaded. `None` stops it.
    #[cfg(feature = "gpu")]
    pub fn use_gpu(&self, gpu: Option<idn_open_protocol::gpu::GpuHandIn>) {
        use idn_open_protocol::gpu::device_key;
        let was = std::mem::replace(&mut *self.ctl.gpu.lock_ok(), gpu.clone());
        // (The output may have the one given before, for pictures above 8 bits: it goes along.)
        if let (Some(was), Some(has)) = (was, self.out.gpu())
            && device_key(&was.device) == device_key(&has.device)
        {
            self.out.use_gpu(gpu);
        }
    }

    pub fn pause(&self) {
        self.ctl.cmds.lock_ok().push_back(Cmd::Pause);
    }

    pub fn resume(&self) {
        self.ctl.cmds.lock_ok().push_back(Cmd::Resume);
    }

    /// Jumps to `to` (from the keyframe before it, decoding up to it).
    pub fn seek(&self, to: Duration) {
        self.ctl.cmds.lock_ok().push_back(Cmd::Seek(to));
    }

    pub fn status(&self) -> PlayerStatus {
        self.ctl.status.lock_ok().clone()
    }
}

impl Drop for FilePlayer {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            wait_stopped(t);
        }
    }
}

/// The GPU's codecs, plus the file's own (passed through, never encoded here).
struct WithFileCodec {
    gpu: Arc<Ffmpeg>,
    file: Option<Codec>,
}

/// How a file's compressed pictures become Annex B access units.
pub(crate) struct PassThrough {
    pub(crate) codec: Codec,
    /// NAL length size (MP4/MKV), or `None` when the file is already Annex B (TS).
    pub(crate) length_size: Option<usize>,
    /// The parameter sets, Annex B.
    pub(crate) params: Vec<u8>,
}

/// Something to hand over at its time.
enum Item {
    Video(Sent),
    /// A picture kept on the GPU (§E.27).
    #[cfg(all(feature = "gpu", target_os = "linux"))]
    VideoGpu(on_gpu::Kept),
    /// Decoded sound, with the file's own AAC frame when it has one (§E.19.2).
    Audio(AudioBlock, Option<CodedAudio>),
}

/// The playing state (on the player's thread).
struct Play {
    demux: Demuxer,
    vstream: Option<StreamInfo>,
    astream: Option<StreamInfo>,
    vdec: Option<FileDecoder>,
    /// The FFmpeg handle (its hardware device), to reopen the video decoder.
    ff: Arc<Ffmpeg>,
    /// The video's codec as FFmpeg names it (`h264`), for the decoder's log lines.
    vname: String,
    /// Which decoder, the GPU's or software: the network decoders' measured choice,
    /// started on what this machine measured before ([`Pick`]).
    pick: Pick,
    /// The way the choice moved to, taken at the next keyframe (a decoder starts at one).
    want: Option<Way>,
    /// The process's CPU at the last picture out of the decoder.
    cpu_mark: Duration,
    /// How decoding the file's video went, and what is said of its errors.
    errors: Errors,
    /// Pictures decoded since the decoder was (re)opened.
    decoded: u32,
    /// Pictures decoded since the file started playing, whatever decoder: a switch of
    /// decoders (the decoder trial) doesn't make the file start again. (`decoded` alone
    /// decided it: after the trial's switch back, the new decoder's first pictures pushed
    /// the whole input's clock back, sound and pictures gone for about 3 s.)
    played: u64,
    /// After a switch: the previous decoder, kept until its output reaches the switch
    /// keyframe's time, so the pictures before it (the leading pictures of an open GOP,
    /// which the new decoder skips) still come out. Without this ~5 frames were lost at
    /// the switch.
    retiring: Option<(FileDecoder, i64)>,
    /// The trial's hardware decoder, kept (flushed) while software is measured, for the
    /// switch back: a new one set up its GPU context on this thread (the program's
    /// sound stopped for up to a second).
    parked_hw: Option<FileDecoder>,
    adec: Option<FileDecoder>,
    pass: Option<PassThrough>,
    out: Arc<Output>,
    ctl: Arc<Control>,
    cfg: PlayerConfig,
    scaler: Option<Scaler>,
    /// The picture the decoded frame is converted into (kept between frames).
    scaled: Option<Frame>,
    /// Download target for GPU frames converted on this thread.
    sw: Frame,
    /// Pictures the GPU decodes converted there (made when first wanted).
    #[cfg(all(feature = "gpu", target_os = "linux"))]
    va: Option<on_gpu::ToGpu>,
    /// What was last said about keeping pictures on the GPU.
    #[cfg(all(feature = "gpu", target_os = "linux"))]
    va_said: Option<bool>,
    /// With the GPU chosen: downloads and conversions on helper threads (the pool the
    /// network decoders use too), by media time; a picture isn't handed over while an
    /// earlier one is still on its way.
    downloads: Option<play_video::PlayerDownloads>,
    /// The first picture at the helpers as last looked at ([`Play::gets_on`]).
    at_helpers: Option<i64>,
    resampler: Option<Resampler>,
    /// What waits for its time, and the clock: handed over by a thread of its own.
    due: Arc<OnTime>,
    /// Where the output's sound has got to on the sound clock's timeline: a list's items, one
    /// after another on its output, have one between them.
    places: Arc<Mutex<Places>>,
    coded: crate::coded::CodedByPts<CodedPicture>,
    /// Pictures above `PlayerConfig::picture_rate`, left out.
    thin: Option<Thin>,
    /// AAC frames waiting for their decoded sound, by time (µs), when the file's sound
    /// is AAC with its AudioSpecificConfig (§E.19.2).
    coded_audio: crate::coded::CodedByPts<CodedAudio>,
    aac_config: Option<Vec<u8>>,
    /// Looping: the file's times are continued, each pass offset by its duration, so
    /// the clock never restarts and the seam shows no gap.
    loop_offset: i64,
    /// The latest video time queued (µs, offset included): the pass's end when the
    /// file has no duration.
    last_video_t: i64,
    /// The latest sound's time queued (µs, offset included): far behind the pictures', the
    /// file's sound is over.
    last_audio_t: i64,
    /// The memory of the last picture queued with its planes: what one still at the
    /// download helpers is taken to need.
    picture_bytes: usize,
    /// After a seek: drop media before this time (µs).
    skip_until: i64,
    paused: bool,
    at_end: bool,
    /// Whether anything needs the pictures as samples, checked at most every 100 ms;
    /// receivers last seen (a new one starts `StopAfter`'s grace) and until when.
    needs: (bool, Instant),
    receivers: usize,
    grace_until: Option<Instant>,
    /// Not decoding (`IdleDecode::Stop`/`StopAfter`): starts again at a keyframe.
    stopped: bool,
    /// Resting to catch up with the sound ([`Play::picture_late`]).
    catch_up: Catch,
    /// This pass's pictures, and the last one; a file whose pass is one picture and no
    /// sound (a still) keeps it and sends it again each period, not decoded again.
    pass_pictures: usize,
    /// This pass began at the file's start, not at a seek's place.
    from_start: bool,
    last_picture: Option<Sent>,
    still: Option<Sent>,
    /// The output is still to be described as the first decoded picture says
    /// ([`Play::say_colour`]).
    describe: bool,
    /// A read error doesn't end it: the file is opened again ([`Play::lost`]).
    comes_back: bool,
    /// The file can't be read now.
    away: Option<Away>,
    /// The waits before opening it again, from the start after each whole pass.
    away_waits: Backoff,
}

/// A looped file that can't be read, on a network share that went away, say.
#[derive(Debug, Clone, Copy)]
struct Away {
    /// When to open it again.
    again: Instant,
    /// Where it then starts (µs from the file's start).
    at: i64,
}

/// The first wait before a looped file that couldn't be read is opened again, and the
/// longest.
const AWAY_FIRST: Duration = Duration::from_millis(500);
const AWAY_MOST: Duration = Duration::from_secs(10);

/// Decoding behind a file's sound ([`Play::picture_late`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Catch {
    No,
    /// Rest from the next packet (the decoder's held pictures dropped).
    Wanted,
    /// Not decoding until a keyframe; the compressed pictures go as they are.
    Resting,
}

/// A decoder choice remembered for such files on this machine (`memory.rs`): `true`
/// software.
struct Remembered(bool);

impl Play {
    #[allow(clippy::too_many_arguments)]
    fn new(
        demux: Demuxer,
        video: Option<usize>,
        audio: Option<usize>,
        pass: Option<PassThrough>,
        out: Arc<Output>,
        ctl: Arc<Control>,
        cfg: PlayerConfig,
        ff: Arc<Ffmpeg>,
    ) -> Self {
        let mut demux = demux;
        let take = |i: Option<usize>, d: &mut Demuxer| i.map(|i| d.streams.swap_remove(i));
        // Indices shift with swap_remove: take the higher one first.
        let (vstream, astream) = match (video, audio) {
            (Some(v), Some(a)) if v > a => {
                let vs = take(Some(v), &mut demux);
                (vs, take(Some(a), &mut demux))
            }
            (v, a) => {
                let a2 = take(a, &mut demux);
                (take(v, &mut demux), a2)
            }
        };
        let make = Make {
            rotation: vstream.as_ref().map_or(0, |s| s.rotation),
            ten_bit: cfg.ten_bit,
        };
        let range = vstream
            .as_ref()
            .map_or(ff::AVColorRange::AVCOL_RANGE_UNSPECIFIED, |s| s.color_range);
        let choice = cfg.decoder.unwrap_or_else(|| ff.decoding());
        let device = ff
            .hw_decode
            .as_deref()
            .filter(|_| choice != crate::DecoderChoice::Software);
        let vname = vstream
            .as_ref()
            .map_or_else(|| "video".to_owned(), |s| codec_name(s.codec_id));
        let what = crate::decoded_by(&vname);
        // Automatic, with a GPU decoder: the way this machine measured before for such a
        // file, if it remembers one (software, or not).
        let memory = vstream
            .as_ref()
            .filter(|_| {
                choice == crate::DecoderChoice::Auto && cfg.remember_decoder && device.is_some()
            })
            .and_then(|s| {
                let key = decoder_key(s, cfg.ten_bit);
                Some((remembered(&key)?, key))
            });
        let start_software = memory.as_ref().is_some_and(|m| m.0);
        let vdec = vstream.as_ref().and_then(|s| {
            FileDecoder::open(s, device.filter(|_| !start_software))
                .or_else(|_| FileDecoder::open(s, None))
                .map_err(|e| idn_open_protocol::log::log(&format!("player: video decoder: {e}")))
                .ok()
        });
        let on_gpu = vdec.as_ref().is_some_and(|d| d.uses_device());
        // The choice, as the network decoders': the GPU first, measured against software
        // when automatic; else fixed. (A remembered way is kept and watched.)
        let pick = match &memory {
            Some((software, key)) if *software || on_gpu => {
                let way = if *software { Way::Software } else { Way::Gpu };
                idn_open_protocol::log::log(&format!(
                    "player: {vname} decoder: {way}, as measured before on this machine ({key})"
                ));
                Pick::remembered(way, what)
            }
            _ => {
                if vdec.is_some() {
                    idn_open_protocol::log::log(&format!(
                        "player: {}",
                        crate::line_opened(&vname, on_gpu, choice, ff.hw_decode.as_deref())
                    ));
                }
                match (choice, on_gpu) {
                    (crate::DecoderChoice::Auto, true) => Pick::measured(what),
                    (_, true) => Pick::fixed(Way::Gpu, what),
                    (_, false) => Pick::fixed(Way::Software, what),
                }
            }
        };
        let adec = astream
            .as_ref()
            .and_then(|s| FileDecoder::open(s, None).ok());
        // AAC with its configuration (MP4, MKV): passed through too (§E.19.2).
        let aac_config = astream
            .as_ref()
            .filter(|s| {
                cfg.pass_through
                    && s.codec_id == ff::AVCodecID::AV_CODEC_ID_AAC
                    && !s.extradata.is_empty()
            })
            .map(|s| s.extradata.clone());
        let paused = cfg.paused;
        // Download helpers whenever the GPU decodes, the automatic choice too (without
        // them its 4K60 pictures came 51% late and it moved to software decoding).
        // (Helpers that won't start: downloaded on this thread, as without them.)
        let downloads = match vstream.as_ref().filter(|_| device.is_some()) {
            Some(_) => {
                let what = format!("player: {vname} (GPU)");
                play_video::start_downloads(make, range, what)
                    .map_err(|e| {
                        idn_open_protocol::log::log(&format!(
                            "player: no download helpers ({e}); pictures downloaded here"
                        ))
                    })
                    .ok()
            }
            None => None,
        };
        let thin = cfg.picture_rate.and_then(Thin::new);
        let start_us = demux.start_us;
        Play {
            demux,
            vstream,
            astream,
            vdec,
            ff,
            vname,
            pick,
            want: None,
            cpu_mark: Duration::ZERO,
            errors: Errors::default(),
            decoded: 0,
            played: 0,
            retiring: None,
            parked_hw: None,
            adec,
            pass,
            due: OnTime::new(out.timecode_now(), paused, start_us),
            places: Arc::default(),
            out,
            ctl,
            cfg,
            scaler: None,
            scaled: None,
            sw: Frame::new().expect("an AVFrame"),
            #[cfg(all(feature = "gpu", target_os = "linux"))]
            va: None,
            #[cfg(all(feature = "gpu", target_os = "linux"))]
            va_said: None,
            downloads,
            at_helpers: None,
            resampler: None,
            coded: crate::coded::CodedByPts::new(32),
            thin,
            coded_audio: crate::coded::CodedByPts::new(64),
            aac_config,
            loop_offset: 0,
            last_video_t: 0,
            last_audio_t: start_us,
            picture_bytes: 0,
            skip_until: 0,
            paused,
            at_end: false,
            needs: (true, Instant::now()),
            receivers: 0,
            grace_until: None,
            stopped: false,
            catch_up: Catch::No,
            pass_pictures: 0,
            from_start: true,
            last_picture: None,
            still: None,
            describe: false,
            comes_back: false,
            away: None,
            away_waits: Backoff::new(AWAY_FIRST, AWAY_MOST),
        }
    }

    fn us(tb: (i32, i32), t: i64) -> i64 {
        (t as i128 * 1_000_000 * tb.0 as i128 / tb.1.max(1) as i128) as i64
    }

    fn run(&mut self) -> io::Result<()> {
        // The pictures and the sound go out on a thread of their own: a read that takes long
        // (a share, a disk waking up) holds back none of what is decoded.
        let file = Facts {
            period: self.vstream.as_ref().map_or(33_333, |s| {
                1_000_000 * s.frame_rate.1.max(1) as i64 / s.frame_rate.0.max(1) as i64
            }),
            sound: self.astream.is_some(),
            looped: self.cfg.looped,
        };
        let out = HandingOver::start(
            self.due.clone(),
            self.out.clone(),
            self.places.clone(),
            self.ctl.clone(),
            file,
        )?;
        while !self.ctl.stop.load(Ordering::Relaxed) {
            if out.gone() && !self.ctl.stop.load(Ordering::Relaxed) {
                return Err(io::Error::other("the thread that hands it over ended"));
            }
            if self.gets_on() {
                steps::step();
            }
            self.open_again()?;
            self.commands()?;
            // Read ahead, a packet at a time (the commands and the finished downloads looked
            // at between two): about 300 ms of media decoded and waiting, and a few pictures
            // on their way to the download helpers at most (each holds a GPU surface).
            // Warm and idle: less read ahead, so a receiver that comes to need pictures
            // waits behind fewer queued without them (300 ms of them was the 0.5 s a
            // SpeedHQ receiver waited for its first picture).
            let read_ahead = if self.warm_idle() { 80_000 } else { 300_000 };
            let mut read = false;
            if self.away.is_none()
                && self.ahead() < read_ahead
                && self.due.state.lock_ok().queue.len() < 64
                && !self.downloads_full()
                && (self.pictures_fit() || self.sound_short())
            {
                match self.read_on() {
                    Ok(on) => read = on,
                    Err(e) => self.lost(e, 0)?,
                }
            }
            // (The GPU's pictures reach the queue only from the download helpers: paused too,
            // or a player started paused never showed one.)
            self.collect_downloads(None);
            if read {
                continue;
            }
            if self.paused {
                self.wait_for_room(Duration::from_millis(20));
                continue;
            }
            // Read ahead as far as it goes: the clock starts with the first item.
            let waiting = {
                let mut g = self.due.state.lock_ok();
                if g.first
                    && let Some(&(t, _)) = g.queue.keys().next()
                {
                    g.start_at(t);
                    g.first = false;
                    self.due.changed.notify_all();
                }
                !g.queue.is_empty() || g.sending
            };
            // Pictures at the helpers are taken as they are done.
            if self.downloads.as_ref().is_some_and(|d| !d.is_empty()) {
                self.collect_downloads(Some(Duration::from_millis(5)));
                continue;
            }
            // (Away: the output keeps its last picture.)
            if waiting || self.away.is_some() {
                self.wait_for_room(Duration::from_millis(20));
                continue;
            }
            if self.at_end {
                if self.cfg.looped {
                    match self.loop_around() {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => {
                            self.lost(e, 0)?;
                            continue;
                        }
                    }
                }
                self.ctl.status.lock_ok().state = PlayerState::Ended;
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(())
    }

    /// Whether another turn is a step done: not while the same picture stays at the download
    /// helpers, whose graphics driver may never give it back.
    fn gets_on(&mut self) -> bool {
        let first = self.downloads.as_ref().and_then(|d| d.first_key());
        let was = std::mem::replace(&mut self.at_helpers, first);
        first.is_none() || first != was
    }

    /// Waits until something was handed over, `most` at most.
    fn wait_for_room(&self, most: Duration) {
        drop(
            self.due
                .room
                .wait_timeout_ok(self.due.state.lock_ok(), most),
        );
    }

    /// Media time now (µs), once the clock started.
    fn now_media(&self) -> i64 {
        self.due.state.lock_ok().now_media()
    }

    /// Whether the clock runs: started, and not paused.
    fn running(&self) -> bool {
        !self.paused && self.due.state.lock_ok().started
    }

    /// The next packet, a looped file's from its start again after the last. `false` at
    /// the end.
    fn read_on(&mut self) -> io::Result<bool> {
        if self.at_end && (!self.cfg.looped || !self.loop_around()?) {
            return Ok(false);
        }
        self.read_one()?;
        Ok(true)
    }

    fn read_one(&mut self) -> io::Result<()> {
        let Some(p) = self.demux.read()? else {
            self.at_end = true;
            self.drain_decoders();
            return Ok(());
        };
        #[cfg(test)]
        {
            let fault = *self.ctl.fault.lock_ok();
            if let Some(f) = fault {
                f();
            }
        }
        let is_video = self.vstream.as_ref().is_some_and(|s| s.index == p.stream);
        let is_audio = self.astream.as_ref().is_some_and(|s| s.index == p.stream);
        if is_video {
            self.on_video_packet(&p);
        } else if is_audio {
            self.on_audio_packet(&p);
        }
        Ok(())
    }

    /// Whether anything needs the pictures as samples (see [`IdleDecode`]); `true` with
    /// `Always`, without pass-through, and within `StopAfter`'s grace after a receiver
    /// connects.
    fn needed(&mut self) -> bool {
        if self.cfg.idle == IdleDecode::Always || self.pass.is_none() {
            return true;
        }
        if self.needs.1.elapsed() >= Duration::from_millis(100) {
            let n = self.out.receivers();
            if n > self.receivers
                && let IdleDecode::StopAfter(d) = self.cfg.idle
            {
                self.grace_until = Some(Instant::now() + d);
            }
            self.receivers = n;
            self.needs = (self.out.needs_pictures(), Instant::now());
        }
        self.needs.0 || self.grace_until.is_some_and(|g| Instant::now() < g)
    }

    /// Warm and nothing needing the pictures (as last checked).
    fn warm_idle(&self) -> bool {
        self.cfg.idle == IdleDecode::Warm && self.pass.is_some() && !self.needs.0
    }
}

#[cfg(test)]
mod tests;
