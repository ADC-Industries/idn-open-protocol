//! Gateways out (R.12): an output's pictures and sound streamed live to platforms
//! (RTMP(S), SRT) and recorded to files (MP4, MKV), with the GPU.
//!
//! Destinations with the same settings share one encode; a
//! destination can have an encoder of its own instead. Each destination connects,
//! writes and reconnects on its own thread, so a slow or dead server never holds up the
//! others or the output.
//!
//! ```no_run
//! # fn run(out: &idn_open_protocol::api::Output) -> std::io::Result<()> {
//! use idn_ffmpeg::gateway::{Container, Destination, Gateway};
//! use std::sync::Arc;
//!
//! let gw = Arc::new(Gateway::new(Arc::new(idn_ffmpeg::Ffmpeg::probe())));
//! gw.add(Destination::Rtmp("rtmp://a.rtmp.youtube.com/live2/KEY".into()))?;
//! gw.add(Destination::File("/srv/recordings/service.mp4".into(), Container::Mp4))?;
//! let _tap = gw.attach(out); // keep it: dropping it stops the feed
//! # Ok(()) }
//! ```
//!
//! A recording never writes over a file that is there: with `service.mp4` taken it goes to
//! `service (2).mp4` ([`Destination::File`]); where it went is in its status
//! ([`DestinationStatus::target`]).

use crate::Ffmpeg;
use crate::ffi::{self, Frame, Params, Scaler};
use crate::mux::{AacEncoder, FILL_MOST_S, Muxer, StreamSpec, redact};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Output, Samples, Tap, TappedFrame};
use idn_open_protocol::codec::{Codec, EncoderConfig, VideoEncoder};
use idn_sound::time::Clock;
use std::collections::VecDeque;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod adapt;
mod deep;
mod dest;
mod easing;
mod group;
mod numbered;
mod part;
mod picture;
mod queue;
mod sharing;
mod start;
pub use deep::Bits;
pub(crate) use deep::{as_422, same_colours, widened};
use picture::{Made, Picture, Step};
pub use sharing::EncodeStatus;
use sharing::{Asked, Fed};
pub use start::{FileStart, StartClock, TimecodeBase};

/// Where a gateway sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// A streaming platform or server: `rtmp://` or `rtmps://` URL with the stream key
    /// (YouTube, Facebook, Vimeo, Restream, any RTMP server).
    Rtmp(String),
    /// An SRT listener: `srt://host:port?…` (streamid, passphrase, latency as the
    /// platform says). Sent as MPEG-TS.
    Srt(String),
    /// A recording into a new file: this one, or, when the name is taken (an earlier
    /// recording's, a folder's, an empty file's), the first of "NAME (2).EXT", "NAME (3).EXT"…
    /// that is free. The name is taken when the file is opened, with its first picture; from
    /// then on [`DestinationStatus::target`] says which it is.
    File(PathBuf, Container),
    /// A recording into this very file, which the caller made for it (empty, by
    /// [`take_file`]: its name is known before the first picture). What is in it is written
    /// over.
    MadeFile(PathBuf, Container),
}

/// The file for a recording that is to go to `path`, made here, empty: `path`, or its first
/// numbered name that is free ([`idn_common::fsutil::take_new_file`]). A device or a pipe at
/// `path` is given as it is (nothing there can be lost).
pub fn take_file(path: &Path) -> io::Result<PathBuf> {
    if std::fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir()) {
        return Ok(path.to_path_buf());
    }
    idn_common::fsutil::take_new_file(path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// The file format of a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Fragmented MP4: opens in every editor; a crash loses at most the last fragment.
    Mp4,
    /// Matroska.
    Mkv,
}

impl Destination {
    fn format(&self) -> &'static str {
        match self {
            Destination::Rtmp(_) => "flv",
            Destination::Srt(_) => "mpegts",
            Destination::File(_, c) | Destination::MadeFile(_, c) => match c {
                Container::Mp4 => "mp4",
                Container::Mkv => "matroska",
            },
        }
    }

    fn url(&self) -> String {
        match self {
            Destination::Rtmp(u) | Destination::Srt(u) => u.clone(),
            Destination::File(p, _) | Destination::MadeFile(p, _) => {
                p.to_string_lossy().into_owned()
            }
        }
    }

    /// The muxer's and connection's options; `via`: the local address to send from.
    fn options(&self, via: Option<IpAddr>) -> Vec<(&'static str, String)> {
        match self {
            Destination::File(_, Container::Mp4) | Destination::MadeFile(_, Container::Mp4) => {
                vec![(
                    "movflags",
                    "frag_keyframe+empty_moov+default_base_moof".into(),
                )]
            }
            Destination::Rtmp(_) => {
                let mut o = vec![("flvflags", "no_duration_filesize".into())];
                // FFmpeg's TCP (under RTMP and RTMPS) binds to it.
                if let Some(a) = via {
                    o.push(("local_addr", a.to_string()));
                }
                o
            }
            _ => Vec::new(),
        }
    }

    /// What a file says of its start, by FFmpeg's names. `creation_time`: whole seconds in an
    /// MP4 (its header holds no more), so its `date` has the rest; to the µs in Matroska.
    /// `timecode`: a timecode track in an MP4, a tag in Matroska.
    fn tags(&self, start: &FileStart) -> Vec<(&'static str, String)> {
        let (Destination::File(_, container) | Destination::MadeFile(_, container)) = self else {
            return Vec::new();
        };
        let mut tags = vec![("creation_time", start.utc(6))];
        if *container == Container::Mp4 {
            tags.push(("date", start.utc(3)));
        }
        if !start.timecode.is_empty() {
            tags.push(("timecode", start.timecode.clone()));
        }
        tags
    }

    /// Whether it is a recording, not a stream.
    pub fn is_file(&self) -> bool {
        matches!(self, Destination::File(..) | Destination::MadeFile(..))
    }

    /// For status and logs: the URL with stream keys hidden.
    pub fn describe(&self) -> String {
        redact(&self.url())
    }
}

/// How a gateway encodes for its destinations.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSettings {
    /// Video codec (H.264 by default: every platform and player takes it, and a platform or a
    /// file's later player doesn't say what else it does). Video of 10 bits ([`bits`](Self::bits))
    /// is HEVC then: hardly anything plays H.264 of 10.
    pub codec: Codec,
    /// Bits a sample. [`Bits::Auto`], the default: 10 where the pictures have more than 8,
    /// in this codec, else HEVC, else 8 bits; but 8 for an H.264 stream over RTMP, which most
    /// platforms take nothing else by.
    pub bits: Bits,
    /// Fit the picture inside this size (keeping its shape); `None`: the output's size.
    pub size: Option<(usize, usize)>,
    /// Video bit rate in Mbit/s (default 6, a good 1080p30 platform rate).
    pub video_mbps: f64,
    /// AAC bit rate in kbit/s (default 160).
    pub audio_kbps: u32,
    /// Keyframe interval (default 2 s, what platforms ask for).
    pub keyframe_interval: Duration,
    /// Stereo AAC tracks to write (1–8; default 1). One: the sound's first two channels,
    /// as always. More: channels 1–2, 3–4, … each its own track (a missing channel is
    /// silence) — a recording's stems for editing. Streams take only the first track.
    pub audio_tracks: u8,
    /// A stop of the output (neither pictures nor sound for over half a second, where
    /// its sound was coming until then) taken out of the time line: the recording or
    /// stream carries on a picture after the last, shorter than the event by the stop
    /// (default on; `gateway.cut_stops`). Off: the stop stays, as a
    /// stretch with nothing in it. A jump of the clock alone is taken out either way.
    pub cut_stops: bool,
    /// A recording gets an encoder of its own, with settings made for a file: a rate that
    /// follows the picture around [`video_mbps`](Self::video_mbps) (up to twice as much where
    /// a picture needs it), better modes, a look ahead where the encoder has one, and key
    /// frames [`recording_keyframe`](Self::recording_keyframe) apart. Off (the default; site
    /// option `gateway.recording_own_encoder`): it takes the encode of the streams with the
    /// same settings, made for live viewers, and costs nothing beside them. Streams ignore
    /// it, and so does [`Gateway::record`] (a stream as it is sent).
    pub own_recording: bool,
    /// The time between key frames of such a recording (default 4 s;
    /// `gateway.recording_keyframe_s`). A crash loses at most that much of an MP4.
    pub recording_keyframe: Duration,
    /// A recording: the most that waits in memory while its disk is slow or stalled, in
    /// megabytes (default 256, over five minutes at 6 Mbit/s; `gateway.file_buffer_mb`).
    /// Past it the file ends with what was waiting, and the recording goes on in a new
    /// one once the disk caught up ([`DestinationStatus::disk_cuts`]).
    pub file_buffer_mb: u32,
    /// A recording: how long finishing its file may take at the end, the MP4's index
    /// among it (default 60 s; `gateway.file_finish_s`). Past it the recording is
    /// [`State::Failed`].
    pub file_finish: Duration,
    /// Sound that says its numbers: numbers far from where the sound before them ended are
    /// followed once blocks have agreed on them for this long (default 250 ms;
    /// `gateway.sound_step_ms`). Until then such blocks are left out
    /// ([`DestinationStatus::sound_left_out`]): one wrong number costs its own block only.
    pub sound_step: Duration,
    /// Sound that says its numbers, by a clock whose name isn't this machine's any more (a
    /// site's clock led by another machine: the two learn of it seconds apart): it is still
    /// placed by them for this long, while they go on from those before (default 30 s;
    /// `gateway.sound_carry_s`). After that, or with 0, by its timestamps until the names
    /// agree again; so too once they have lain more than 20 ms elsewhere beside its timestamps
    /// than before for a second: the clock that took over shows another time.
    pub sound_carry: Duration,
}

impl StreamSettings {
    /// Fills in what the site sets for this device (`options/1`, §E.20): `gateway.codec`
    /// (`auto`: the default), `gateway.bits`,
    /// `gateway.video_mbps`, `gateway.audio_kbps`, `gateway.keyframe_s`,
    /// `gateway.cut_stops`, `gateway.recording_own_encoder`, `gateway.recording_keyframe_s`,
    /// `gateway.file_buffer_mb`, `gateway.file_finish_s`,
    /// `gateway.sound_step_ms`, `gateway.sound_carry_s`. Call it first, then set the user's
    /// own values: local wins.
    pub fn apply_site(&mut self, site: &idn_open_protocol::trust::Resolved) {
        if let Some(c) = site.get("gateway.codec").and_then(Codec::from_name) {
            self.codec = c;
        }
        if let Some(b) = site.get("gateway.bits").and_then(Bits::from_name) {
            self.bits = b;
        }
        if let Some(m) = site.f64("gateway.video_mbps").filter(|m| *m > 0.0) {
            self.video_mbps = m;
        }
        if let Some(k) = site.f64("gateway.audio_kbps").filter(|k| *k > 0.0) {
            self.audio_kbps = k as u32;
        }
        if let Some(d) = site
            .f64("gateway.keyframe_s")
            .filter(|s| *s > 0.0)
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
        {
            self.keyframe_interval = d;
        }
        if let Some(c) = site.bool("gateway.cut_stops") {
            self.cut_stops = c;
        }
        if let Some(own) = site.bool("gateway.recording_own_encoder") {
            self.own_recording = own;
        }
        if let Some(d) = site
            .f64("gateway.recording_keyframe_s")
            .filter(|s| *s > 0.0)
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
        {
            self.recording_keyframe = d;
        }
        if let Some(mb) = site.f64("gateway.file_buffer_mb").filter(|m| *m >= 1.0) {
            self.file_buffer_mb = mb as u32;
        }
        if let Some(d) = site
            .f64("gateway.file_finish_s")
            .filter(|s| *s > 0.0)
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
        {
            self.file_finish = d;
        }
        if let Some(d) = site
            .f64("gateway.sound_step_ms")
            .filter(|ms| *ms >= 0.0)
            .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
        {
            self.sound_step = d;
        }
        if let Some(d) = site
            .f64("gateway.sound_carry_s")
            .filter(|s| *s >= 0.0)
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
        {
            self.sound_carry = d;
        }
    }

    /// The same encode as `other`'s: what only says how a file is written aside, and what is
    /// for recordings with an encoder of their own (they share none).
    fn same_encode(&self, other: &StreamSettings) -> bool {
        *self
            == StreamSettings {
                own_recording: self.own_recording,
                recording_keyframe: self.recording_keyframe,
                file_buffer_mb: self.file_buffer_mb,
                file_finish: self.file_finish,
                ..other.clone()
            }
    }
}

impl Default for StreamSettings {
    fn default() -> Self {
        StreamSettings {
            codec: Codec::H264,
            bits: Bits::Auto,
            size: None,
            video_mbps: 6.0,
            audio_kbps: 160,
            keyframe_interval: Duration::from_secs(2),
            audio_tracks: 1,
            cut_stops: true,
            own_recording: false,
            recording_keyframe: Duration::from_secs(4),
            file_buffer_mb: 256,
            file_finish: Duration::from_secs(60),
            sound_step: Duration::from_millis(250),
            sound_carry: Duration::from_secs(30),
        }
    }
}

/// How [`Gateway::add_opts`] adds a destination, besides its encode settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AddOptions {
    /// An encoder of its own (else one shared by the destinations with equal settings).
    pub own_encoder: bool,
    /// A stream whose bit rate follows its connection (G4): lowered step by step while
    /// the upload can't keep up, down to this many Mbit/s, raised again after a minute of
    /// good sending, never above the settings' rate. It has an encoder of its own (a
    /// recording beside it keeps its full rate). Recordings ignore it.
    pub adaptive_floor_mbps: Option<f64>,
    /// The local address to send from (RTMP, RTMPS): a stream's own internet connection,
    /// say the backup ingest on a second line. SRT goes the system's way (FFmpeg's SRT
    /// can't choose).
    pub via: Option<IpAddr>,
}

/// A destination's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Opening the connection or file.
    Connecting,
    /// Sending (or recording).
    Live,
    /// The connection failed; trying again shortly. Or `"no encoder"`: no video encoder
    /// works, so a stream or recording gets no pictures (one that was live too); opened
    /// again each second, over with the first picture encoded.
    Retrying(String),
    /// A recording that couldn't be written, or whose file couldn't be finished (a full
    /// disk: an MP4 without its index); it won't be tried again.
    Failed(String),
    /// Removed and finished.
    Done,
}

/// One destination's status, from [`Gateway::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationStatus {
    /// The id [`Gateway::add`] returned.
    pub id: u64,
    /// The destination, stream keys hidden. A recording: the path of its (first) file as it is
    /// written, from its first picture on (until then the one asked for): not the one asked for
    /// when that name was taken ([`Destination::File`]).
    pub target: String,
    /// What it is doing.
    pub state: State,
    /// The encode it is fed from ([`EncodeStatus::id`]): the same for those that share one.
    /// 0: none any more.
    pub encode: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Times it had to connect again.
    pub reconnects: u32,
    /// Packets dropped because it was too slow (then it restarts on a keyframe).
    pub dropped: u64,
    /// A recording: times packets began to be left out because the disk couldn't keep up
    /// ([`StreamSettings::file_buffer_mb`]). The file ends there, and a new one begins once
    /// the disk caught up; what came between the two is missing (counted in `dropped`).
    pub disk_cuts: u32,
    /// Pictures its encoder skipped because it couldn't keep up (every destination of
    /// that encode misses them), and whether any were skipped in the last 10 s.
    pub skipped_pictures: u64,
    pub skipping: bool,
    /// How far its sound is still to be moved to meet its time stamps, µs (above zero later,
    /// below earlier; every destination of that encode alike): after a step of them it is
    /// brought there by 1 ms a second. 0: it is in its place.
    pub sound_move_us: i32,
    /// Blocks of its sound left out because their number was far from the sound before them
    /// ([`StreamSettings::sound_step`]; every destination of that encode alike), and times
    /// such numbers stayed and were followed: each leaves up to that long of silence.
    pub sound_left_out: u64,
    pub sound_moved: u32,
    /// A recording paused ([`Gateway::set_paused`]): nothing written until resumed.
    pub paused: bool,
    /// Its bit rate follows its connection ([`AddOptions::adaptive_floor_mbps`]).
    pub adaptive: bool,
    /// The video bit rate asked for, and the one encoded now (lower while adapting),
    /// kbit/s.
    pub target_kbps: u32,
    pub video_kbps: u32,
    /// What it sent over the last seconds, kbit/s (sound and pictures).
    pub sent_kbps: u32,
    /// How long the oldest packet waiting has waited, ms: over a second, the connection
    /// can't keep up.
    pub lag_ms: u32,
    /// The local address it sends from, if one was chosen.
    pub via: Option<IpAddr>,
    /// A recording: when its (first) file starts, once its first picture came. Each later part
    /// says its own in its file.
    pub start: Option<FileStart>,
}

/// Feeds any number of destinations from one or more shared encodes.
pub struct Gateway {
    ff: Arc<Ffmpeg>,
    groups: Arc<Mutex<Vec<Arc<Group>>>>,
    /// Recordings stopped: their files being finished, and those that couldn't be.
    stopped: Arc<Mutex<Vec<Arc<Dest>>>>,
    default: Mutex<StreamSettings>,
    /// Ctrl+C or a service stop closes the destinations (trailers written) before the
    /// process ends, when `shutdown::install` is in effect: a recording stopped that way
    /// lost its last second and ended mid-sample.
    _on_signal: idn_open_protocol::shutdown::Registration,
    /// The output attached sends HDR (R.24): its transfer, for 10-bit encoders.
    hdr: Arc<Mutex<Option<idn_open_protocol::color::Transfer>>>,
    /// An output is attached, and it is SDR.
    sdr: AtomicBool,
    /// Its pictures have more than 8 bits (as it says, then as the latest had).
    deep: AtomicBool,
    /// The rate the sound came at last (0: none yet): streams and recordings share an
    /// encode at 48 kHz, and a group opens its AAC encoder at it.
    rate: Arc<AtomicU32>,
    /// Whether the sound's numbers are by the clock its stamps are.
    names: Mutex<numbered::Names>,
    /// What its recordings' timecodes count from.
    starts: Arc<StartClock>,
}

impl Gateway {
    /// A gateway encoding with `ff`'s GPU (it has no destinations yet).
    pub fn new(ff: Arc<Ffmpeg>) -> Self {
        Self::with_start_clock(ff, Arc::default())
    }

    /// As [`new`](Self::new), its recordings' timecodes counted from `starts`: given to several
    /// gateways, their files line up. (By their stamps: a switcher's program that shows an
    /// input through a scene or virtual shot, drawn ahead, can show it 1–2 pictures behind
    /// the input's own file.)
    pub fn with_start_clock(ff: Arc<Ffmpeg>, starts: Arc<StartClock>) -> Self {
        let groups: Arc<Mutex<Vec<Arc<Group>>>> = Arc::default();
        let stopped: Arc<Mutex<Vec<Arc<Dest>>>> = Arc::default();
        let on_signal = {
            let (groups, stopped) = (groups.clone(), stopped.clone());
            // Within the shutdown hooks' time (2 s): a recording's queue and trailer take
            // well under a second; a stalled network destination is not waited for.
            idn_open_protocol::shutdown::register(move || {
                close_groups(&groups, &stopped, Duration::from_millis(1500));
            })
        };
        Gateway {
            ff,
            groups,
            stopped,
            default: Mutex::default(),
            _on_signal: on_signal,
            hdr: Arc::default(),
            sdr: AtomicBool::new(false),
            deep: AtomicBool::new(false),
            rate: Arc::default(),
            names: Mutex::default(),
            starts,
        }
    }

    /// The program's sound rate, when it is known before its first sound (else the
    /// machine's, until sound comes).
    pub fn set_rate(&self, hz: u32) {
        self.rate.store(hz, Ordering::Relaxed);
    }

    /// The sound's rate: as it last came, else as set; `None` before either.
    fn sound_rate(&self) -> Option<u32> {
        Some(self.rate.load(Ordering::Relaxed)).filter(|&hz| hz > 0)
    }

    /// The settings [`add`](Self::add) uses.
    pub fn set_default_settings(&self, s: StreamSettings) {
        *self.default.lock_ok() = s;
    }

    /// The settings [`add`](Self::add) uses (for [`add_opts`](Self::add_opts) with them).
    pub fn default_settings(&self) -> StreamSettings {
        self.default.lock_ok().clone()
    }

    /// Adds a destination with the default settings, sharing their encode. Returns its id.
    pub fn add(&self, dest: Destination) -> io::Result<u64> {
        let s = self.default.lock_ok().clone();
        self.add_with(dest, s, false)
    }

    /// Adds a destination with its own settings. Destinations with equal settings share
    /// one encode, a recording the stream's too, unless `own_encoder` (then it gets an
    /// encoder of its own). One that joins an encode starts on its next keyframe, asked for
    /// at once.
    pub fn add_with(
        &self,
        dest: Destination,
        settings: StreamSettings,
        own_encoder: bool,
    ) -> io::Result<u64> {
        self.add_opts(
            dest,
            settings,
            AddOptions {
                own_encoder,
                ..AddOptions::default()
            },
        )
    }

    /// Adds a destination with its own settings and options (an adaptive bit rate, the
    /// connection to send from). Returns its id.
    pub fn add_opts(
        &self,
        dest: Destination,
        settings: StreamSettings,
        opts: AddOptions,
    ) -> io::Result<u64> {
        let adaptive = opts.adaptive_floor_mbps.filter(|_| !dest.is_file());
        // A recording encoded as a file is, not as a stream.
        let at_leisure = settings.own_recording && dest.is_file();
        let own_encoder = opts.own_encoder || adaptive.is_some() || at_leisure;
        let target = (settings.video_mbps * 1e6) as u64;
        if !self.ff.file_codecs().contains(&settings.codec) {
            return Err(io::Error::other(format!(
                "no {} encoder on this machine",
                settings.codec.name()
            )));
        }
        // An H.264 stream over RTMP stays H.264 (8 bits, SDR) for an output that is HDR or
        // above 8 bits: FLV ingests (most platforms) don't take the HEVC it would become.
        let sdr_only = settings.codec == Codec::H264 && matches!(dest, Destination::Rtmp(_));
        let streams = !dest.is_file();
        let asked = Asked {
            settings: &settings,
            file: !streams,
            own: own_encoder,
            sdr_only,
        };
        let fed = Fed {
            at_48k: self.sound_rate() == Some(48_000),
            sdr: self.sdr.load(Ordering::Relaxed)
                && (settings.bits == Bits::Eight || !self.deep.load(Ordering::Relaxed)),
        };
        let d = Dest::new(dest, adaptive, opts.via, target, &settings, &self.starts);
        let id = d.id;
        let mut groups = self.groups.lock_ok();
        groups.retain(|g| !g.stop.load(Ordering::Relaxed));
        let group = loop {
            let found = groups.iter().find(|g| g.serves(&asked, fed)).cloned();
            match found {
                Some(g) => {
                    // Joined under its `dests` lock: an idle group ends only under that
                    // lock too, so it either sees this destination or is skipped here.
                    let mut ds = g.dests.lock_ok();
                    if g.stop.load(Ordering::Relaxed) {
                        drop(ds);
                        groups.retain(|x| !Arc::ptr_eq(x, &g));
                        continue;
                    }
                    ds.push(d.clone());
                    g.joined(&asked);
                    break g.clone();
                }
                None => {
                    let g = Arc::new(Group {
                        id: sharing::next_encode(),
                        settings: settings.clone(),
                        own: own_encoder,
                        at_leisure,
                        leaving: Mutex::default(),
                        streams: AtomicBool::new(streams),
                        files: AtomicBool::new(!streams),
                        rate: self.rate.clone(),
                        sdr_only: AtomicBool::new(sdr_only),
                        bitrate: AtomicU64::new(target),
                        input: Mutex::default(),
                        ready: Condvar::new(),
                        dests: Mutex::new(vec![d.clone()]),
                        params: Mutex::default(),
                        keyframe: AtomicBool::new(true),
                        stop: AtomicBool::new(false),
                        skipped: AtomicU64::new(0),
                        last_skip: Mutex::new(None),
                        started: Instant::now(),
                        heard_sound: AtomicBool::new(false),
                        sound_move_us: AtomicI32::new(0),
                        sound_left_out: AtomicU64::new(0),
                        sound_moved: AtomicU32::new(0),
                        hdr: self.hdr.clone(),
                    });
                    groups.push(g.clone());
                    let (ff, g2) = (self.ff.clone(), g.clone());
                    let started = std::thread::Builder::new()
                        .name("idn-gateway-encode".into())
                        .spawn(move || g2.encode_loop(ff));
                    if let Err(e) = started {
                        // (Left there, later destinations joined an encode that never ran.)
                        g.stop.store(true, Ordering::Relaxed);
                        groups.retain(|x| !Arc::ptr_eq(x, &g));
                        return Err(e);
                    }
                    break g;
                }
            }
        };
        drop(groups);
        start_writer(d, group)?;
        Ok(id)
    }

    /// Records what destination `of` (a stream) is sent, as its encoder makes it: the same
    /// packets, no encode of its own — every one of them, also what the stream skipped to
    /// stay live, and across its changes of rate (the new parameter sets in band). From
    /// the next keyframe (asked for at once). Returns the recording's id; it stops when
    /// removed, or when its stream's encoder ends. Into a new file, as [`Destination::File`].
    pub fn record(&self, of: u64, path: PathBuf, container: Container) -> io::Result<u64> {
        self.record_to(of, Destination::File(path, container))
    }

    /// As [`record`](Self::record), to the recording `to` ([`Destination::File`] or
    /// [`Destination::MadeFile`]; a stream is refused).
    pub fn record_to(&self, of: u64, to: Destination) -> io::Result<u64> {
        if !to.is_file() {
            return Err(idn_common::err::invalid_input(
                "a stream is recorded to a file",
            ));
        }
        let g = self
            .groups
            .lock_ok()
            .iter()
            .find(|g| {
                !g.stop.load(Ordering::Relaxed) && g.dests.lock_ok().iter().any(|d| d.id == of)
            })
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such stream"))?;
        let d = Dest::new(
            to,
            None,
            None,
            g.bitrate.load(Ordering::Relaxed),
            &g.settings,
            &self.starts,
        );
        let id = d.id;
        {
            // As in `add_opts`: an encode that ended meanwhile takes nobody.
            let mut ds = g.dests.lock_ok();
            if g.stop.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "the stream ended"));
            }
            ds.push(d.clone());
        }
        g.keyframe.store(true, Ordering::Relaxed);
        start_writer(d, g)?;
        Ok(id)
    }

    /// Auto-split a file destination into parts: a new file (`name-2.mp4`, `name-3.mp4`, …)
    /// every `every_s` seconds and/or every `every_mb` megabytes (0 = off for that limit).
    /// A part ends at the first keyframe past the limit, so it can run a little past it;
    /// the next part starts on that keyframe, with the sound packet it falls in, and
    /// nothing is lost between parts. A number whose file is there already is passed over,
    /// never written over. Streams (RTMP/SRT) ignore this.
    pub fn set_split(&self, id: u64, every_s: u64, every_mb: u64) {
        for g in self.groups.lock_ok().iter() {
            for d in g.dests.lock_ok().iter() {
                if d.id == id {
                    d.split_s.store(every_s, Ordering::Relaxed);
                    d.split_mb.store(every_mb, Ordering::Relaxed);
                }
            }
        }
    }

    /// Pauses a file destination (a recording) or resumes it. Paused, nothing is written;
    /// resumed, it goes on in the same file from the next keyframe (asked for at once), its
    /// time carrying on from where it stopped — the file has no gap, the paused part is
    /// simply not in it (sound and pictures resume together). Streams ignore this.
    pub fn set_paused(&self, id: u64, paused: bool) {
        for g in self.groups.lock_ok().iter() {
            for d in g.dests.lock_ok().iter() {
                if d.id == id && d.target.is_file() {
                    d.paused.store(paused, Ordering::Relaxed);
                    d.status.lock_ok().paused = paused;
                    if !paused {
                        g.keyframe.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Stops a destination: a recording is finished properly (its last packets written
    /// and the file closed). It leaves [`status`](Self::status) at once, and comes back
    /// there as [`State::Failed`] if its file couldn't be finished, until removed again.
    pub fn remove(&self, id: u64) {
        self.stopped.lock_ok().retain(|d| d.id != id || !d.ended());
        for g in self.groups.lock_ok().iter() {
            let mut ds = g.dests.lock_ok();
            if let Some(i) = ds.iter().position(|d| d.id == id) {
                let d = ds.remove(i);
                // (Another recording of the same encode goes on: its encoder can't end.)
                if ds.is_empty() {
                    g.stop_last(&d, &self.stopped);
                } else {
                    stop_dest(&d, &self.stopped);
                }
            }
        }
    }

    /// Recordings stopped whose files aren't finished yet.
    pub fn finishing(&self) -> usize {
        self.stopped.lock_ok().iter().filter(|d| !d.ended()).count()
    }

    /// The recordings stopped whose files aren't finished yet ([`finishing`](Self::finishing)
    /// counts them): after a [`close`](Self::close), those it left.
    pub fn unfinished(&self) -> Vec<DestinationStatus> {
        let stopped = self.stopped.lock_ok();
        let left = stopped.iter().filter(|d| !d.ended());
        left.map(|d| d.status()).collect()
    }

    /// Encodes running: one per distinct settings (plus each own-encoder destination).
    pub fn encodes(&self) -> usize {
        self.groups
            .lock_ok()
            .iter()
            .filter(|g| !g.stop.load(Ordering::Relaxed) && !g.dests.lock_ok().is_empty())
            .count()
    }

    /// The encodes running ([`encodes`](Self::encodes) counts them), each with the
    /// destinations that share it.
    pub fn encoders(&self) -> Vec<EncodeStatus> {
        let groups = self.groups.lock_ok();
        groups.iter().filter_map(|g| g.encode_status()).collect()
    }

    /// All destinations' status, and that of the recordings stopped whose files couldn't be
    /// finished.
    pub fn status(&self) -> Vec<DestinationStatus> {
        let mut out: Vec<DestinationStatus> = self
            .groups
            .lock_ok()
            .iter()
            .flat_map(|g| {
                let skipped = g.skipped.load(Ordering::Relaxed);
                let skipping = g
                    .last_skip
                    .lock_ok()
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(10));
                g.dests
                    .lock_ok()
                    .iter()
                    .map(|d| DestinationStatus {
                        encode: g.id,
                        skipped_pictures: skipped,
                        skipping,
                        sound_move_us: g.sound_move_us.load(Ordering::Relaxed),
                        sound_left_out: g.sound_left_out.load(Ordering::Relaxed),
                        sound_moved: g.sound_moved.load(Ordering::Relaxed),
                        ..d.status()
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        {
            let mut stopped = self.stopped.lock_ok();
            stopped.retain(|d| !d.done());
            out.extend(stopped.iter().filter(|d| d.ended()).map(|d| d.status()));
        }
        out.sort_by_key(|s| s.id);
        out
    }

    /// Takes one frame (from [`Output::tap`], or pictures from an input to record it).
    /// Returns at once.
    ///
    /// Sound that says where it lies on the sample timeline ([`TappedFrame::account`]) is
    /// placed by that alone, exact to the sample: missing numbers are silence, numbers that
    /// were there already are left out, and so is a block whose number can't be right
    /// ([`StreamSettings::sound_step`]). That takes numbers of the clock this machine
    /// stamps pictures by, or that were by it until a moment ago
    /// ([`StreamSettings::sound_carry`]); other sound goes by its timestamp.
    pub fn send(&self, f: &TappedFrame) {
        let clock = || idn_open_protocol::node::clock::sound_clock().map(|c| c.clock);
        self.send_at(f, clock, Instant::now());
    }

    /// As [`send`](Self::send), `f` stamped by the clock `stamps` and come at `now`.
    fn send_at(&self, f: &TappedFrame, stamps: impl FnOnce() -> Option<Clock>, now: Instant) {
        if !f.audio.is_empty() && f.sample_rate >= 8000 {
            self.rate.store(f.sample_rate, Ordering::Relaxed);
        }
        let groups = self.groups.lock_ok();
        if groups.is_empty() {
            return;
        }
        if !f.planes.is_empty() {
            self.deep.store(deep::is_deep(f), Ordering::Relaxed);
        }
        // One copy, shared by every encode: its sound and captions copied once, not once
        // per group; what they make from its picture too.
        let made: Arc<Made> = Arc::default();
        let mut f = f.clone();
        let len = f.audio.first().map_or(0, |c| c.len());
        // (Nothing to place: nothing is learned from it.)
        f.account = f.account.filter(|_| len > 0);
        let named = f.account.map_or(numbered::Named::Other, |a| {
            let mut names = self.names.lock_ok();
            names.look(&a, (f.sample_rate, len), (f.timestamp, stamps()), now)
        });
        let by_number = |g: &Arc<Group>| named.placed(g.settings.sound_carry);
        // Without its number, for those that don't go by it (mostly none, or all).
        let by_stamp = (f.account.is_some() && !groups.iter().all(by_number)).then(|| {
            let mut f = f.clone();
            f.account = None;
            let made = made.clone();
            Arc::new(Picture { f, made })
        });
        let f = Arc::new(Picture { f, made });
        for g in groups.iter() {
            let by_stamp = by_stamp.as_ref().filter(|_| !by_number(g));
            g.push(by_stamp.unwrap_or(&f).clone());
        }
    }

    /// Feeds this gateway everything `out` sends, until the returned tap is dropped.
    pub fn attach(self: &Arc<Self>, out: &Output) -> Tap {
        self.attach_by(out, |gateway, f| gateway.send(f))
    }

    /// As [`attach`](Self::attach), the pictures `out` sends and none of its sound: for a
    /// recording whose sound comes another way ([`send`](Self::send)), several tracks of it.
    pub fn attach_pictures(self: &Arc<Self>, out: &Output) -> Tap {
        self.attach_by(out, |gateway, f| {
            if f.planes.is_empty() {
                return;
            }
            if f.audio.is_empty() {
                return gateway.send(f);
            }
            let mut picture = f.clone();
            picture.audio.clear();
            gateway.send(&picture);
        })
    }

    /// Takes what `out` sends, as it is best taken by the encoders here, and has `give` hand
    /// it on, until the returned tap is dropped.
    fn attach_by(
        self: &Arc<Self>,
        out: &Output,
        give: impl Fn(&Gateway, &TappedFrame) + Send + Sync + 'static,
    ) -> Tap {
        let me = Arc::downgrade(self);
        // An HDR output (R.24): recorded and streamed in 10 bits, BT.2100.
        let info = out.color_info();
        let t = idn_open_protocol::color::Transfer::from_name(&info.transfer);
        let sdr = t == idn_open_protocol::color::Transfer::Sdr;
        *self.hdr.lock_ok() = (!sdr).then_some(t);
        self.sdr.store(sdr, Ordering::Relaxed);
        self.deep.store(info.bits > 8, Ordering::Relaxed);
        // Pictures wanted only while something is recorded or streamed: meanwhile a
        // program composed on the GPU stays there for receivers that take it there
        // (the switcher read every 2160p picture back for nothing).
        let groups = Arc::downgrade(&self.groups);
        let wanted = move || {
            groups
                .upgrade()
                .is_some_and(|g| g.lock_ok().iter().any(|g| !g.dests.lock_ok().is_empty()))
        };
        let send = move |f: &TappedFrame| {
            if let Some(g) = me.upgrade() {
                give(&g, f);
            }
        };
        // Pictures on the application's GPU, where the output has them there, with all the bits
        // they were sent with: drawn into the encoder there (read back only where the encoder
        // can't take them). Each says which GPU it is on: another may be given while it waits
        // for its encoder.
        #[cfg(feature = "gpu")]
        {
            out.tap_gpu_precise_while(wanted, send)
        }
        #[cfg(not(feature = "gpu"))]
        out.tap_while(wanted, send)
    }
}

impl Gateway {
    /// Stops every destination and waits (at most `timeout`) for each to finish: queued
    /// packets written, recordings closed with their trailer. Dropping the gateway does
    /// the same with a 3 s wait. After it, [`status`](Self::status) has the recordings whose
    /// files couldn't be finished, and [`unfinished`](Self::unfinished) those whose files
    /// still weren't.
    pub fn close(&self, timeout: Duration) {
        close_groups(&self.groups, &self.stopped, timeout);
    }
}

/// Starts the thread that writes for `d`, a destination of `g`; when it can't be, `d` is
/// taken out again. (It stayed, never ended, and each later close waited for it.)
fn start_writer(d: Arc<Dest>, g: Arc<Group>) -> io::Result<()> {
    let (d2, g2) = (d.clone(), g.clone());
    std::thread::Builder::new()
        .name("idn-gateway-write".into())
        .spawn(move || d2.write_loop(&g2))
        .map(|_| ())
        .inspect_err(|_| g.dests.lock_ok().retain(|x| x.id != d.id))
}

/// Tells a destination taken out of its group to stop; a recording still being written is
/// kept in `stopped`, to say if its file couldn't be finished.
fn stop_dest(d: &Arc<Dest>, stopped: &Mutex<Vec<Arc<Dest>>>) {
    keep_stopped(d, stopped);
    d.end();
}

/// Keeps `d`, a recording still being written, in `stopped`.
fn keep_stopped(d: &Arc<Dest>, stopped: &Mutex<Vec<Arc<Dest>>>) {
    if d.target.is_file() && !d.ended() {
        let mut s = stopped.lock_ok();
        s.retain(|d| !d.done());
        s.push(d.clone());
    }
}

/// Stops every destination of `groups` and waits up to `timeout` for their files and
/// streams to be finished (trailers written), and for the files of the recordings `stopped`
/// before.
fn close_groups(
    groups: &Mutex<Vec<Arc<Group>>>,
    stopped: &Mutex<Vec<Arc<Dest>>>,
    timeout: Duration,
) {
    let dests: Vec<Arc<Dest>> = {
        let groups = groups.lock_ok();
        let mut all = Vec::new();
        for g in groups.iter() {
            // Each destination's stop before its group's: a destination that sees only
            // its group's takes it for the encoding failing under it.
            // (One whose encoder still holds pictures ends once it gave them.)
            for d in g.dests.lock_ok().drain(..) {
                g.stop_last(&d, stopped);
                all.push(d);
            }
            if !g.at_leisure {
                g.stop.store(true, Ordering::Relaxed);
            }
            g.ready.notify_all();
        }
        all
    };
    let end = Instant::now() + timeout;
    while Instant::now() < end
        && (dests.iter().any(|d| !d.ended()) || stopped.lock_ok().iter().any(|d| !d.ended()))
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    for g in groups.lock_ok().iter() {
        g.end();
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.close(Duration::from_secs(3));
    }
}

/// An encoded packet for the destinations: video (90 kHz) or audio (samples) times.
struct Pkt {
    /// When it was made: its wait in a destination's queue tells how that one keeps up.
    made: Instant,
    video: bool,
    /// Sound: its track (0 the first).
    track: usize,
    data: Vec<u8>,
    pts: i64,
    key: bool,
    /// A picture's own stamp (100 ns since 1970, UTC); sound: 0.
    stamp: i64,
}

/// What the muxers need, made when the encoders open; `version` changes with them.
struct Streams {
    video: Params,
    audio: Params,
    /// The second and later sound tracks' parameters.
    extra_audio: Vec<Params>,
    audio_rate: u32,
    /// The pictures' rate.
    frame_rate: (u32, u32),
    version: u64,
}

/// One encode (video and audio) and the destinations it feeds.
struct Group {
    /// [`EncodeStatus::id`].
    id: u64,
    settings: StreamSettings,
    own: bool,
    /// A recording's own encoder, with settings made for a file
    /// ([`StreamSettings::own_recording`]): it may hold pictures back.
    at_leisure: bool,
    /// Its recordings stopped, still to be given the pictures its encoder holds
    /// ([`Group::stop_last`]).
    leaving: Mutex<Vec<Arc<Dest>>>,
    /// It has streams (sound at 48 kHz, §N.40) and/or recordings (sound at the session's
    /// rate): both only while the sound is at 48 kHz (a stream starting
    /// during a recording flipped the group's rate and split the file).
    streams: AtomicBool,
    files: AtomicBool,
    /// The gateway's sound rate (as it last came).
    rate: Arc<AtomicU32>,
    /// The video bit rate to encode at, bit/s: the settings', or lower while an adaptive
    /// stream's connection can't keep up.
    bitrate: AtomicU64,
    /// Frames waiting to be encoded, each shared with the gateway's other groups.
    input: Mutex<VecDeque<Arc<Picture>>>,
    ready: Condvar,
    dests: Mutex<Vec<Arc<Dest>>>,
    params: Mutex<Option<Arc<Streams>>>,
    keyframe: AtomicBool,
    stop: AtomicBool,
    /// Pictures dropped from `input` because the encoder fell behind, and the last time.
    skipped: AtomicU64,
    last_skip: Mutex<Option<Instant>>,
    /// When it started, and whether the source's own sound has come (not silence put in).
    started: Instant,
    heard_sound: AtomicBool,
    /// How far the sound is still to be moved, µs ([`DestinationStatus::sound_move_us`]).
    sound_move_us: AtomicI32,
    /// [`DestinationStatus::sound_left_out`] and [`DestinationStatus::sound_moved`].
    sound_left_out: AtomicU64,
    sound_moved: AtomicU32,
    /// The output's HDR transfer, when it sends HDR (R.24).
    hdr: Arc<Mutex<Option<idn_open_protocol::color::Transfer>>>,
    /// 8 bits (SDR) even for an HDR output: an H.264 stream over RTMP is among its
    /// destinations.
    sdr_only: AtomicBool,
}

const VIDEO_TB: (i32, i32) = (1, 90_000);
/// A group's video encoder, its size and its bit rate.
type OpenEncoder = (Box<dyn VideoEncoder>, (usize, usize), u64);
/// Frames waiting to be encoded: the newest pictures win; audio is never dropped
/// while the encoder keeps up.
const MAX_WAITING_PICTURES: usize = 3;
/// Frames of any kind waiting, at most: an encoder that can't open must not let audio
/// pile up without end.
const MAX_WAITING: usize = 256;
/// Packets waiting for a stream before it is called too slow, and for a recording whose file
/// isn't open yet.
const MAX_QUEUED: usize = 600;
/// The longest a stream's packet may wait before the stream skips to the next keyframe.
const STREAM_MAX_WAIT: Duration = Duration::from_secs(3);
/// A stream's connection, a write to it: given up after this long.
const STREAM_IO_WAIT: Duration = Duration::from_secs(10);
/// A recording's file isn't given up for a slow disk: its write ends when the disk takes it
/// (it can't be broken off), and one that took longer than a limit was an error for the
/// packet after it, the recording over. What waits meanwhile has its own limit.
const FILE_IO_WAIT: Duration = Duration::from_secs(24 * 3600);

/// An AAC-LC frame's samples (each sound packet's length).
const AAC_FRAME: i64 = 1024;

use easing::Easing;
use queue::Queue;

// Parameter sets with start codes (the group's check; one copy in `h264`).
use crate::h264::annex_b;

/// The smallest side a picture made smaller is encoded at (hardware encoders take no less).
const LEAST_SIDE: usize = 16;

/// The size a `w` × `h` picture is encoded at: inside `max` (shape kept, never larger, each
/// side [`LEAST_SIDE`] at least). With no `max`, rounded down to even (4:2:0 encoders refuse
/// odd sizes).
pub(crate) fn fit(w: usize, h: usize, max: Option<(usize, usize)>) -> (usize, usize) {
    let least = if max.is_some() { LEAST_SIDE } else { 0 };
    idn_open_protocol::scale::fit_within((w, h), max, least)
}

/// Scales `planes` (laid out as `layout`) to `w` × `h` (swscale), keeping the layout;
/// `scaler` and `scaled` are kept between pictures.
pub(crate) fn scale_planes(
    planes: &[idn_open_protocol::shq::Plane],
    layout: idn_open_protocol::shq::Fourcc,
    w: usize,
    h: usize,
    scaler: &mut Option<Scaler>,
    scaled: &mut Option<Frame>,
) -> io::Result<Vec<idn_open_protocol::shq::Plane>> {
    let fmt = ffi::planar_format(layout);
    let src = Frame::view(planes, fmt)?;
    // The destination buffers are kept between pictures (a 4 MB allocation per frame
    // otherwise).
    if scaled
        .as_ref()
        .is_none_or(|d| d.size() != (w, h) || d.format() != fmt)
    {
        *scaled = Some(Frame::alloc(w, h, fmt)?);
    }
    let dst = scaled.as_ref().unwrap();
    Scaler::run(scaler, src.as_ref(), dst)?;
    let (cw, ch) = layout.plane_sizes(w, h)[1];
    Ok(vec![
        dst.to_plane(0, w, h),
        dst.to_plane(1, cw, ch),
        dst.to_plane(2, cw, ch),
    ])
}

fn log(m: &str) {
    idn_open_protocol::log::log(m);
}

/// One destination: its packet queue and the thread writing it.
struct Dest {
    id: u64,
    target: Destination,
    /// A recording: its first file, when that isn't the one asked for (its name was taken).
    first: Mutex<Option<PathBuf>>,
    queue: Mutex<Queue>,
    /// A recording: the most its queue holds, bytes, and how long finishing its file may
    /// take.
    file_buffer: usize,
    file_finish: Duration,
    ready: Condvar,
    status: Mutex<DestinationStatus>,
    stop: AtomicBool,
    /// Packets were dropped: nothing more until a keyframe (a decoder would show
    /// garbage from the gap on).
    need_key: AtomicBool,
    /// Recordings: the part number (a new file per encoder change, R12 review).
    part: AtomicU64,
    /// Auto-split a recording into parts: a new part every `split_s` seconds and/or every
    /// `split_mb` megabytes (0 = off). The new part starts on the keyframe past the limit.
    split_s: AtomicU64,
    split_mb: AtomicU64,
    /// A recording paused: packets dropped until resumed, then one file goes on.
    paused: AtomicBool,
    /// No video encoder works: no pictures come ([`State::Retrying`] with
    /// [`NO_ENCODER`]), whatever the state of its own file or connection.
    no_encoder: AtomicBool,
    /// The local address to send from.
    via: Option<IpAddr>,
    /// A recording: what its files' timecodes count from.
    counting: Option<Arc<start::Counting>>,
    /// Packets were dropped for slowness since the writer last looked (adaptive rate).
    slow: AtomicBool,
    /// The send meter: since when, the bytes written then, and when it last wrote.
    meter: Mutex<(Instant, u64, Instant)>,
    /// An adaptive stream's rate control (the writer's).
    adapt: Option<Mutex<Adapt>>,
}

/// The reason shown while no video encoder works.
const NO_ENCODER: &str = "no encoder";

/// The wait before a stream's next try after `failures` failed ones: 1, 2, 3, then 5 s
/// (a platform's viewers wait; 30 s was too long, G4).
fn retry_after(failures: usize) -> Duration {
    Duration::from_secs([1, 2, 3, 5][failures.min(3)])
}

/// An adaptive stream's rate control (G4): down a quarter when packets have waited over
/// [`Adapt::HIGH`] for [`Adapt::HOLD`] (and the last change has had [`Adapt::SETTLE`] to
/// show), halved when the queue overflowed; up a quarter (not past the rate asked) after
/// [`Adapt::UP_AFTER`] of waits under [`Adapt::LOW`]. Never under the floor.
#[derive(Debug)]
struct Adapt {
    target: u64,
    floor: u64,
    now: u64,
    high_since: Option<Instant>,
    good_since: Instant,
    changed: Instant,
}

/// `c` resampled to `m` samples, linearly (a block eased a thousandth in length).
fn stretch(c: &[f32], m: usize) -> Vec<f32> {
    let n = c.len();
    if n < 2 || m < 2 {
        return c.iter().copied().cycle().take(m).collect();
    }
    let step = (n - 1) as f64 / (m - 1) as f64;
    (0..m)
        .map(|j| {
            let x = j as f64 * step;
            let k = (x as usize).min(n - 2);
            let t = (x - k as f64) as f32;
            c[k] + (c[k + 1] - c[k]) * t
        })
        .collect()
}

#[cfg(test)]
mod stretch_tests;

#[cfg(test)]
mod adapt_tests;

#[cfg(test)]
mod testing;

#[cfg(test)]
mod settings_tests;
