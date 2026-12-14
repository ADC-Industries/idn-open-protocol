//! Live streams in (roadmap R.12): contribution encoders over SRT or
//! RIST, IP cameras over RTSP, RTMP (pulled from a server, or as a server that OBS or a
//! phone pushes to: `rtmp://0.0.0.0:1935/live/KEY`), HLS (`.m3u8`, paced by its own
//! times: it comes a segment at a time), MPEG-TS over UDP — whatever the system's FFmpeg
//! opens — each as an IDN source. Pictures go out as they arrive (the stream is the
//! clock); H.264/HEVC without B-frames is passed on as it is to IDN inputs that take it
//! (`codec/1`), and decoded for the others (SpeedHQ); the sound is sent too. The source
//! is announced from the start and stays while the stream comes and goes: the ingest
//! reconnects (or, as an SRT listener, waits for the encoder again) by itself.
//!
//! ```no_run
//! # fn run(p: &idn_open_protocol::api::Publisher, ff: std::sync::Arc<idn_ffmpeg::Ffmpeg>) -> std::io::Result<()> {
//! use idn_ffmpeg::ingest::{Ingest, IngestConfig};
//! use idn_open_protocol::api::OutputConfig;
//! // The encoder in the back of the room calls us on UDP 9000.
//! let i = Ingest::start(p, OutputConfig::new("Lobby encoder"), "srt://0.0.0.0:9000?mode=listener", ff, IngestConfig::default())?;
//! # Ok(()) }
//! ```

use crate::Ffmpeg;
use crate::ffi::{Demuxer, FileDecoder, Frame, ReadPacket, Resampler, Scaler};
use crate::player::{PassThrough, parse_config, to_annex_b};
use ffmpeg_sys_next as ff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{AudioBlock, AudioOptions, Output, OutputConfig, Publisher};
use idn_open_protocol::audio::pace::SiteRate;
use idn_open_protocol::codec::{
    Codec, CodecOutput, CodedAudio, CodedPicture, EncoderConfig, EncoderFactory, VideoEncoder,
};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How to take a stream in.
#[derive(Debug, Clone)]
pub struct IngestConfig {
    /// Pass H.264/HEVC on as it came to IDN inputs that take it (default on).
    pub pass_through: bool,
    /// No data for this long: the stream is over, connect again (default 10 s).
    pub timeout: Duration,
}

impl Default for IngestConfig {
    fn default() -> Self {
        IngestConfig {
            pass_through: true,
            timeout: Duration::from_secs(10),
        }
    }
}

/// How an ingest is doing.
#[derive(Debug, Clone, Default)]
pub struct IngestStatus {
    /// `connecting`, `receiving`, or why it is waiting.
    pub state: String,
    /// The stream's video (`H.264 1920x1080`), once connected.
    pub video: Option<String>,
    /// Passed on as it came, or why not.
    pub pass_through: Option<Result<Codec, String>>,
    /// Pictures sent.
    pub pictures: u64,
    /// Times the stream came back.
    pub reconnects: u64,
    /// A stream handed out at its own times (HLS): what its clock runs at, `"site"` (the
    /// site clock's rate, while this machine's is usable) or `"own"` (this machine's).
    /// `None`: as it arrives (the stream is the clock).
    pub paced_by: Option<&'static str>,
}

/// A stream taken in; stops when dropped.
pub struct Ingest {
    out: Arc<Output>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<IngestStatus>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The GPU's codecs and the ones a stream can bring (offered before the stream is known;
/// a receiver choosing one the stream doesn't have gets the GPU's, else SpeedHQ).
struct WithStreamCodecs(Arc<Ffmpeg>);

impl EncoderFactory for WithStreamCodecs {
    fn codecs(&self) -> Vec<Codec> {
        let mut c = EncoderFactory::codecs(&*self.0);
        for s in [Codec::H264, Codec::Hevc] {
            if !c.contains(&s) {
                c.push(s);
            }
        }
        c
    }

    fn open(&self, cfg: &EncoderConfig) -> io::Result<Box<dyn VideoEncoder>> {
        EncoderFactory::open(&*self.0, cfg)
    }
}

/// Whether `url` is an RTMP address to listen at (a server others push to): its host is
/// `0.0.0.0` or `[::]`, or it asks with `?listen` / `?listen=1` (taken off the address).
fn rtmp_listen(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("rtmp://")) {
        return None;
    }
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let asks = query.split('&').any(|q| q == "listen" || q == "listen=1");
    let any_host = lower.starts_with("rtmp://0.0.0.0") || lower.starts_with("rtmp://[::]");
    (asks || any_host).then(|| {
        let rest: Vec<&str> = query
            .split('&')
            .filter(|q| !q.is_empty() && *q != "listen" && *q != "listen=1")
            .collect();
        if rest.is_empty() {
            base.to_owned()
        } else {
            format!("{base}?{}", rest.join("&"))
        }
    })
}

/// A stream that comes faster than real time and is paced by its own times: HLS and
/// other HTTP(S) streams (a segment or a file's worth arrives at once).
fn paced(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.contains(".m3u8")
}

/// How long an RTMP server waits for a push to finish opening before it listens again (a
/// pusher that connected and said nothing held it until the ingest stopped; bug run
/// 2026-12). The port is closed for a moment between rounds.
const LISTEN_ROUND: Duration = Duration::from_secs(60);

/// FFmpeg's options for a live input at `url`.
fn options(url: &str, timeout: Duration) -> Vec<(&'static str, String)> {
    let us = timeout.as_micros().to_string();
    let mut o = vec![
        ("fflags", "nobuffer".to_owned()),
        ("probesize", "2000000".into()),
        ("analyzeduration", "2000000".into()),
    ];
    let scheme = url.split("://").next().unwrap_or("").to_ascii_lowercase();
    match scheme.as_str() {
        // A listener waits for its caller as long as it takes; reads time out.
        "srt" => {
            if !url.contains("mode=listener") {
                o.push(("timeout", us));
            }
        }
        "rtsp" => {
            o.push(("rtsp_transport", "tcp".into()));
            o.push(("timeout", us));
        }
        // As a server: waits for the one pushing in rounds (`LISTEN_ROUND`).
        "rtmp" if rtmp_listen(url).is_some() => o.push(("listen", "1".into())),
        // A pull that stalls ends.
        "rtmp" | "rtmps" => o.push(("rw_timeout", us)),
        _ => o.push(("rw_timeout", us)),
    }
    o
}

impl Ingest {
    /// Announces `out` and starts taking `url` in.
    pub fn start(
        publisher: &Publisher,
        out: OutputConfig,
        url: &str,
        ff: Arc<Ffmpeg>,
        cfg: IngestConfig,
    ) -> io::Result<Ingest> {
        Ingest::start_in_rounds(publisher, out, url, ff, cfg, LISTEN_ROUND)
    }

    /// As [`Ingest::start`], an RTMP server listening in rounds of `round` (tests: short).
    fn start_in_rounds(
        publisher: &Publisher,
        mut out: OutputConfig,
        url: &str,
        ff: Arc<Ffmpeg>,
        cfg: IngestConfig,
        round: Duration,
    ) -> io::Result<Ingest> {
        let policy = out.codec.as_ref().map(|c| c.policy).unwrap_or_default();
        out.codec = Some(CodecOutput {
            encoder: Arc::new(WithStreamCodecs(ff.clone())),
            policy,
            ..CodecOutput::new(ff)
        });
        let output = Arc::new(Output::new(publisher, out)?);
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(IngestStatus {
            state: "connecting".into(),
            ..Default::default()
        }));
        let thread = {
            let (output, stop, status, url) =
                (output.clone(), stop.clone(), status.clone(), url.to_owned());
            std::thread::Builder::new()
                .name("idn-ingest".into())
                .spawn(move || {
                    let mut first = true;
                    // (Longer after each try that showed nothing, up to a minute; a stream
                    // that ran starts again at 2 s: a dead address was asked every 2 s for
                    // good; a bug run.)
                    let mut backoff = idn_common::backoff::Backoff::new(
                        Duration::from_secs(2),
                        Duration::from_secs(60),
                    );
                    while !stop.load(Ordering::Relaxed) {
                        let pictures_before = status.lock_ok().pictures;
                        if !first {
                            status.lock_ok().reconnects += 1;
                        }
                        first = false;
                        status.lock_ok().state = "connecting".into();
                        let why = match run(&url, &output, &stop, &status, &cfg, round) {
                            Ok(()) => "the stream ended".to_owned(),
                            Err(e) => e.to_string(),
                        };
                        status.lock_ok().state = format!("waiting: {why}");
                        if status.lock_ok().pictures > pictures_before {
                            backoff.reset();
                        }
                        let until = Instant::now() + backoff.next();
                        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                })?
        };
        Ok(Ingest {
            out: output,
            stop,
            status,
            thread: Some(thread),
        })
    }

    pub fn output(&self) -> &Arc<Output> {
        &self.out
    }

    pub fn status(&self) -> IngestStatus {
        self.status.lock_ok().clone()
    }
}

impl Drop for Ingest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Its demuxer is interrupted by `stop` (a listener waiting for its caller too).
        if let Some(t) = self.thread.take() {
            let until = Instant::now() + Duration::from_secs(2);
            while !t.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

/// One connection: until the stream ends, fails or goes quiet.
fn run(
    url: &str,
    out: &Output,
    stop: &Arc<AtomicBool>,
    status: &Mutex<IngestStatus>,
    cfg: &IngestConfig,
    round: Duration,
) -> io::Result<()> {
    let opts = options(url, cfg.timeout);
    let o: Vec<(&str, &str)> = opts.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let listen = rtmp_listen(url);
    // An RTMP server's reads have no timeout of their own: a pusher gone without a word
    // (a laptop asleep) held the read for good and nothing listened again (bug run
    // 2026-12), its first reads (the streams found) too. Waiting for the pusher goes in
    // rounds: one that connected and said nothing held the server too. A round with no
    // push is no reconnect: it listens again at once, quietly.
    let mut demux = match &listen {
        Some(l) => loop {
            let d = Demuxer::listen_until(l, &o, stop.clone(), round, Some(cfg.timeout))?;
            if let Some(d) = d {
                break d;
            }
        },
        None => Demuxer::open_url_until(url, &o, stop.clone(), None)?,
    };
    if listen.is_some() {
        demux.set_read_timeout(Some(cfg.timeout));
    }
    let v = demux.streams.iter().position(|s| s.video);
    let a = demux
        .streams
        .iter()
        .position(|s| !s.video && s.sample_rate > 0);
    if v.is_none() && a.is_none() {
        return Err(io::Error::other("no video or sound in the stream"));
    }
    // `v` and `a` are places in `streams` (only sound and video are listed); a packet
    // names FFmpeg's own stream number, which differs when a subtitle or data stream
    // comes first (a broadcast transport stream's teletext, SCTE-35).
    let (v_idx, a_idx) = (
        v.map(|i| demux.streams[i].index),
        a.map(|i| demux.streams[i].index),
    );
    let mut pass: Option<PassThrough> = None;
    let mut vdec = None;
    if let Some(v) = v {
        let s = &demux.streams[v];
        let (n, d) = s.frame_rate;
        if n > 0 && d > 0 {
            out.set_frame_rate((n as u32, d as u32));
        }
        let codec = match s.codec_id {
            ff::AVCodecID::AV_CODEC_ID_H264 => Ok(Codec::H264),
            ff::AVCodecID::AV_CODEC_ID_HEVC => Ok(Codec::Hevc),
            other => Err(format!("{other:?} is decoded and sent as SpeedHQ")),
        };
        let p = match codec {
            Ok(_) if !cfg.pass_through => Err("off".to_owned()),
            Ok(_) if s.video_delay > 0 => Err("the stream has B-frames".to_owned()),
            Ok(c) => parse_config(c, &s.extradata).map(|(length_size, params)| PassThrough {
                codec: c,
                length_size,
                params,
            }),
            Err(e) => Err(e),
        };
        let mut st = status.lock_ok();
        st.video =
            Some(format!("{:?} {}x{}", s.codec_id, s.width, s.height).replace("AV_CODEC_ID_", ""));
        st.pass_through = Some(p.as_ref().map(|p| p.codec).map_err(Clone::clone));
        drop(st);
        pass = p.ok();
        vdec = Some(FileDecoder::open_live(s)?);
    }
    let mut adec = a.and_then(|a| FileDecoder::open(&demux.streams[a], None).ok());
    // AAC with its configuration: passed on too (§E.19.2); ADTS (TS) has none, decoded only.
    let aac = a
        .map(|a| &demux.streams[a])
        .filter(|s| {
            cfg.pass_through
                && s.codec_id == ff::AVCodecID::AV_CODEC_ID_AAC
                && !s.extradata.is_empty()
        })
        .map(|s| (s.extradata.clone(), s.channels, s.sample_rate));
    status.lock_ok().state = "receiving".into();
    let (mut scaler, mut scaled): (Option<Scaler>, Option<Frame>) = (None, None);
    let mut resampler: Option<Resampler> = None;
    let mut coded = crate::coded::CodedByPts::<CodedPicture>::new(16);
    let mut coded_audio = crate::coded::CodedByPts::<CodedAudio>::new(32);
    let mut last = Instant::now();
    let mut clock = StreamClock::default();
    let tb = |i: Option<usize>| i.map_or((1, 1), |i| demux.streams[i].time_base);
    let (vtb, atb) = (tb(v), tb(a));
    let mut source = if paced(url) {
        Packets::Paced(Pacer::start(demux, stop, [(v_idx, vtb), (a_idx, atb)]))
    } else {
        Packets::Live(demux)
    };
    let mut paced_by = None;
    status.lock_ok().paced_by = None;
    while !stop.load(Ordering::Relaxed) {
        let Some(p) = source.next(stop)? else {
            return Ok(());
        };
        if source.paced_by() != paced_by {
            paced_by = source.paced_by();
            status.lock_ok().paced_by = paced_by;
        }
        if Some(p.stream) == v_idx {
            if let (Some(ps), Some(pts)) = (&pass, p.pts) {
                if p.dts.is_some_and(|d| d != pts) {
                    status.lock_ok().pass_through = Some(Err("the stream has B-frames".into()));
                    pass = None;
                } else if let Some(data) = to_annex_b(&p.data, ps.length_size) {
                    let extra = if p.keyframe {
                        ps.params.clone()
                    } else {
                        Vec::new()
                    };
                    coded.push(
                        pts,
                        CodedPicture {
                            codec: ps.codec,
                            keyframe: p.keyframe,
                            data,
                            extra,
                        },
                    );
                }
            }
            let Some(dec) = vdec.as_mut() else { continue };
            if dec.send(&p).is_err() {
                continue;
            }
            while let Some((frame, ts)) = dec.receive()? {
                let mut planar = crate::player::to_planar(frame, &mut scaler, &mut scaled, None)?;
                planar.coded = ts.and_then(|t| coded.take(t));
                planar.timestamp = Some(clock.stamp(ts, vtb));
                let _ = out.send_planes(planar);
                status.lock_ok().pictures += 1;
                last = Instant::now();
            }
        } else if Some(p.stream) == a_idx {
            if let (Some((config, ch, rate)), Some(pts)) = (&aac, p.pts) {
                coded_audio.push(
                    pts,
                    CodedAudio {
                        data: p.data.clone(),
                        config: config.clone(),
                        samples: 1024,
                        channels: *ch,
                        sample_rate: *rate,
                    },
                );
            }
            let Some(d) = adec.as_mut() else { continue };
            if d.send(&p).is_err() {
                continue;
            }
            while let Ok(Some((f, ts))) = d.receive() {
                let Ok([l, r]) = Resampler::run(&mut resampler, f) else {
                    continue;
                };
                if l.is_empty() {
                    continue;
                }
                let block = AudioBlock::new(48_000, vec![l, r]);
                let coded = ts.and_then(|t| coded_audio.take(t));
                let at = clock.stamp(ts, atb);
                let _ = out.send_audio(
                    block,
                    AudioOptions {
                        timestamp: Some(at),
                        coded,
                        ..Default::default()
                    },
                );
                if v.is_none() {
                    last = Instant::now();
                }
            }
        }
        if last.elapsed() > cfg.timeout {
            return Err(io::Error::other(format!(
                "no pictures for {} s",
                cfg.timeout.as_secs()
            )));
        }
    }
    Ok(())
}

/// Where packets come from: the demuxer as they arrive, or a pacer.
enum Packets {
    Live(Demuxer),
    Paced(Pacer),
}

impl Packets {
    fn next(&mut self, stop: &AtomicBool) -> io::Result<Option<ReadPacket>> {
        match self {
            Packets::Live(d) => d.read(),
            Packets::Paced(p) => p.next(stop),
        }
    }

    /// What the pacer's clock runs at ("site", "own"); `None` as they arrive.
    fn paced_by(&self) -> Option<&'static str> {
        match self {
            Packets::Live(_) => None,
            Packets::Paced(p) => Some(p.clock.source_name()),
        }
    }
}

/// A stream that comes in bursts (HLS: a segment at a time) read ahead on a thread of its
/// own — up to about 30 s — and handed out at its own times, a second behind its first
/// packet, so a segment's download (which happens while the last one plays) doesn't
/// stall the pictures. Its times are kept by a clock that runs at the site clock's rate
/// while this machine's is usable, else at this machine's own ([`SiteRate`]).
struct Pacer {
    rx: std::sync::mpsc::Receiver<io::Result<Option<ReadPacket>>>,
    tbs: [(Option<usize>, (i32, i32)); 2],
    clock: SiteRate,
    /// (the stream's time of the first packet, when it is handed out), µs and a time of
    /// `clock`.
    zero: Option<(i64, Duration)>,
    quit: Arc<AtomicBool>,
}

/// The longest a pacer sleeps between looks at `stop`.
const PACE_STEP: Duration = Duration::from_millis(50);

impl Pacer {
    fn start(
        mut demux: Demuxer,
        stop: &AtomicBool,
        tbs: [(Option<usize>, (i32, i32)); 2],
    ) -> Pacer {
        let (tx, rx) = std::sync::mpsc::sync_channel(3000);
        let quit = Arc::new(AtomicBool::new(stop.load(Ordering::Relaxed)));
        let q = quit.clone();
        let _ = std::thread::Builder::new()
            .name("idn-ingest-read".into())
            .spawn(move || {
                while !q.load(Ordering::Relaxed) {
                    let r = demux.read();
                    let end = !matches!(r, Ok(Some(_)));
                    if tx.send(r).is_err() || end {
                        break;
                    }
                }
            });
        Pacer {
            rx,
            tbs,
            clock: SiteRate::new(),
            zero: None,
            quit,
        }
    }

    fn next(&mut self, stop: &AtomicBool) -> io::Result<Option<ReadPacket>> {
        let p = loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => break r?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Ok(None),
            }
        };
        let Some(p) = p else { return Ok(None) };
        let tb = self
            .tbs
            .iter()
            .find(|(i, _)| *i == Some(p.stream))
            .map(|(_, tb)| *tb);
        if let (Some(tb), Some(t)) = (tb, p.dts.or(p.pts)) {
            let us = (t as i128 * tb.0 as i128 * 1_000_000 / tb.1.max(1) as i128) as i64;
            let now = self.clock.elapsed();
            let (t0, at0) = *self.zero.get_or_insert((us, now + Duration::from_secs(1)));
            let due = at0 + Duration::from_micros((us - t0).max(0) as u64);
            if due > now {
                // A jump forward (a new stream, a wrap): start over from here.
                if due - now > Duration::from_secs(5) {
                    self.zero = Some((us, now));
                } else {
                    // In steps, so a stop is seen (a dropped ingest waited up to 5 s, past
                    // its Drop's wait: bug run 2026-12).
                    while !stop.load(Ordering::Relaxed) {
                        let left = self.clock.until(due);
                        if left.is_zero() {
                            break;
                        }
                        std::thread::sleep(left.min(PACE_STEP));
                    }
                }
            } else if now - due > Duration::from_secs(5) {
                // Far behind (the network stalled): from here again.
                self.zero = Some((us, now));
            }
        }
        Ok(Some(p))
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

/// The stream's times (each stream's pts in its time base) as timestamps (100 ns since
/// 1970) on one line: the first is now, the rest follow the stream's own clock, so sound
/// and pictures keep the relation the encoder gave them however far apart the container
/// carries them (MPEG-TS often has the sound hundreds of ms away from its pictures: by
/// their arrival the sound was 85–215 ms late).
///
/// The line follows the sender's clock, which runs at its own rate (an encoder's crystal,
/// tens of ppm off ours: a third of a second an hour): where it should be is where the
/// earliest arrivals of the last [`DRIFT_WINDOW`] put it (a packet can come late, never
/// early: the earliest are those the network held least), and it moves there by at most
/// [`DRIFT_SLEW_PPM`] of the time passing. The stamps so stay within the network's jitter
/// of the arrivals, without steps, instead of drifting up to 2 s off before starting
/// over. Arrivals more than [`DRIFT_SNAP`] off the line (a start that came in a burst, a
/// path that changed, a sender over 500 ppm off) move it there at once. Started over at
/// once when the stream's clock jumps (over 2 s off now: a restart, a wrap).
#[derive(Default)]
struct StreamClock {
    /// (the stream's time, the timestamp it was given), 100 ns.
    base: Option<(i64, i64)>,
    /// Where the arrivals put the timestamp of the stream's time `base.0`.
    earliest: Earliest,
    /// When the latest time was stamped (100 ns since 1970).
    last: Option<i64>,
}

/// How long a [`StreamClock`] looks back for its earliest arrivals (100 ns units: 10 s).
const DRIFT_WINDOW: i64 = 100_000_000;
/// The stretches its earliest arrival is kept for (100 ns units: 1 s), of which
/// [`DRIFT_WINDOW`] holds ten.
const DRIFT_BUCKET: i64 = 10_000_000;
/// The fastest a [`StreamClock`] moves its line towards the arrivals (ppm of the time
/// passing: 0.5 ms a second).
const DRIFT_SLEW_PPM: i64 = 500;
/// The arrivals further from the line than this (100 ns units: 50 ms) move it there at
/// once: not drift, which the slewing keeps well within it.
const DRIFT_SNAP: i64 = 500_000;
/// A stream time this far from now (100 ns units: 2 s) is a jump: started over.
const STREAM_JUMP: i64 = 20_000_000;

impl StreamClock {
    fn stamp(&mut self, pts: Option<i64>, tb: (i32, i32)) -> i64 {
        self.stamp_at(pts, tb, idn_open_protocol::api::timestamp_now())
    }

    /// [`StreamClock::stamp`] arrived at `now` (100 ns since 1970).
    fn stamp_at(&mut self, pts: Option<i64>, tb: (i32, i32), now: i64) -> i64 {
        let Some(pts) = pts else { return now };
        // In i128: a stream's pts is whatever it says (an extreme one must not overflow).
        let t = pts as i128 * tb.0 as i128 * 10_000_000 / tb.1.max(1) as i128;
        let t = t.clamp(i64::MIN as i128 / 4, i64::MAX as i128 / 4) as i64;
        match self.base {
            Some((s, b))
                if (b as i128 + t as i128 - s as i128 - now as i128).abs()
                    < STREAM_JUMP as i128 =>
            {
                // Within 2 s of now, so none of this overflows: the line that would
                // stamp this packet with its arrival.
                self.earliest.note(now, now - (t - s));
                let passed = self.last.map_or(0, |l| now.saturating_sub(l).max(0));
                let to = self.earliest.least().unwrap_or(b);
                // Further off than drift: the stream's start came in a burst (a server's
                // buffered pictures, late against the rest), or its path changed: there
                // at once.
                let b = if to.abs_diff(b) > DRIFT_SNAP as u64 {
                    to
                } else {
                    slewed_toward(b, to, passed)
                };
                self.base = Some((s, b));
                self.last = Some(now);
                b + t - s
            }
            _ => {
                self.base = Some((t, now));
                self.earliest = Earliest::default();
                self.earliest.note(now, now);
                self.last = Some(now);
                now
            }
        }
    }
}

/// `from` moved towards `to` by at most [`DRIFT_SLEW_PPM`] of `passed` (100 ns units).
fn slewed_toward(from: i64, to: i64, passed: i64) -> i64 {
    let most = passed.saturating_mul(DRIFT_SLEW_PPM) / 1_000_000;
    from.saturating_add(to.saturating_sub(from).clamp(-most, most))
}

/// The least of values noted over the last [`DRIFT_WINDOW`]: one per [`DRIFT_BUCKET`],
/// so it stays small however many packets a stream sends.
#[derive(Default)]
struct Earliest {
    /// (when its stretch began, the least noted in it), oldest first; 100 ns units.
    buckets: std::collections::VecDeque<(i64, i64)>,
}

impl Earliest {
    /// The most stretches kept, should the time noted go back.
    const MAX: usize = (DRIFT_WINDOW / DRIFT_BUCKET) as usize + 2;

    /// `value` noted at `at`.
    fn note(&mut self, at: i64, value: i64) {
        match self.buckets.back_mut() {
            Some((start, least)) if at >= *start && at - *start < DRIFT_BUCKET => {
                *least = (*least).min(value);
            }
            _ => self.buckets.push_back((at, value)),
        }
        while self
            .buckets
            .front()
            .is_some_and(|&(start, _)| at.saturating_sub(start) >= DRIFT_WINDOW)
            || self.buckets.len() > Self::MAX
        {
            self.buckets.pop_front();
        }
    }

    /// The least noted over the window; `None` before anything was.
    fn least(&self) -> Option<i64> {
        self.buckets.iter().map(|&(_, v)| v).min()
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn rtmp_servers_and_paced_streams() {
        assert_eq!(
            rtmp_listen("rtmp://0.0.0.0:1935/live/key").as_deref(),
            Some("rtmp://0.0.0.0:1935/live/key")
        );
        assert_eq!(
            rtmp_listen("rtmp://10.0.0.5/live/key?listen=1").as_deref(),
            Some("rtmp://10.0.0.5/live/key")
        );
        assert_eq!(
            rtmp_listen("rtmp://a.b/live/k?listen&x=1").as_deref(),
            Some("rtmp://a.b/live/k?x=1")
        );
        assert!(rtmp_listen("rtmp://a.rtmp.youtube.com/live2/key").is_none());
        assert!(rtmp_listen("srt://0.0.0.0:9000?mode=listener").is_none());
        assert!(paced("https://cdn.example/live/index.m3u8"));
        assert!(!paced("srt://1.2.3.4:9000"));
    }

    /// A pacer waiting for a packet's time sees a stop within a step (it slept up to 5 s,
    /// past a dropped ingest's wait). Uses the ffmpeg program (skipped without it).
    #[test]
    fn a_waiting_pacer_sees_a_stop() {
        let dir = idn_common::testing::TempDir::new("pacer");
        let file = dir.join("a.ts");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .args(["testsrc2=s=64x36:r=25", "-t", "2", "-c:v", "mpeg2video"])
            .arg(&file)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("no ffmpeg program: skipped");
            return;
        }
        let demux = Demuxer::open(file.to_str().unwrap()).unwrap();
        let (idx, tb) = (demux.streams[0].index, demux.streams[0].time_base);
        let stop = Arc::new(AtomicBool::new(false));
        let mut pacer = Pacer::start(demux, &stop, [(Some(idx), tb), (None, (1, 1))]);
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s.store(true, Ordering::Relaxed);
        });
        // The first packet is handed out a second after it came: the stop cuts that short.
        let t = Instant::now();
        let _ = pacer.next(&stop);
        assert!(
            t.elapsed() < Duration::from_millis(600),
            "{:?}",
            t.elapsed()
        );
    }

    /// An ffmpeg pusher, stopped when the test ends.
    struct Pusher(Option<std::process::Child>);

    impl Drop for Pusher {
        fn drop(&mut self) {
            if let Some(c) = self.0.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn have_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// OBS's part: ffmpeg pushing a test picture to `rtmp://127.0.0.1:{port}/live/test`,
    /// started again whenever it ended (refused between rounds, or cut off by a round's
    /// end mid-handshake), until `ingest` shows pictures or `within` passes.
    fn push_until_received(port: u16, ingest: &Ingest, within: Duration) -> Pusher {
        let mut p = Pusher(None);
        let end = Instant::now() + within;
        while ingest.status().pictures == 0 && Instant::now() < end {
            let ended = match p.0.as_mut() {
                None => true,
                Some(c) => matches!(c.try_wait(), Ok(Some(_))),
            };
            if ended {
                if let Some(c) = p.0.as_mut() {
                    let _ = c.wait();
                }
                p.0 = Some(
                    std::process::Command::new("ffmpeg")
                        .args(["-v", "error", "-re", "-f", "lavfi", "-i"])
                        .args(["testsrc2=s=320x180:r=25", "-t", "15"])
                        .args(["-c:v", "libx264", "-g", "25", "-bf", "0", "-f", "flv"])
                        .arg(format!("rtmp://127.0.0.1:{port}/live/test"))
                        .spawn()
                        .expect("ffmpeg"),
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        p
    }

    /// An RTMP server listening in rounds of `round` at a free port: (the ingest, the port).
    fn rtmp_server(p: &Publisher, round: Duration) -> (Ingest, u16) {
        let port = idn_common::testing::test_port();
        let ingest = Ingest::start_in_rounds(
            p,
            OutputConfig {
                port: idn_common::testing::test_port(),
                ..OutputConfig::new("Pushed")
            },
            &format!("rtmp://127.0.0.1:{port}/live/test?listen=1"),
            Arc::new(Ffmpeg::probe()),
            IngestConfig::default(),
            round,
        )
        .unwrap();
        (ingest, port)
    }

    fn publisher() -> Publisher {
        Publisher::new(idn_open_protocol::api::PublisherConfig {
            mdns: Some(false),
            link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
            ..Default::default()
        })
        .unwrap()
    }

    /// A caller that connects to an RTMP server and says nothing holds it only until the
    /// round ends; the server listens again by itself (no reconnect counted) and the next
    /// push comes through (it waited on the silent one until the ingest stopped; bug run
    /// 2026-12). Uses the ffmpeg program (skipped without it).
    #[test]
    fn an_rtmp_server_listens_again_after_a_silent_caller() {
        if !have_ffmpeg() {
            eprintln!("no ffmpeg program: skipped");
            return;
        }
        let p = publisher();
        let (ingest, port) = rtmp_server(&p, Duration::from_secs(2));
        let start = Instant::now();
        let _silent = loop {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(_) if start.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("connecting: {e}"),
            }
        };
        let _push = push_until_received(port, &ingest, Duration::from_secs(15));
        let st = ingest.status();
        assert!(st.pictures > 0, "no pictures from the push: {st:?}");
        assert_eq!(st.reconnects, 0, "{st:?}");
        assert_eq!(st.state, "receiving");
    }

    /// A push whose open finished inside a round is not cut when the round ends.
    #[test]
    fn a_push_outlasts_its_listen_round() {
        if !have_ffmpeg() {
            eprintln!("no ffmpeg program: skipped");
            return;
        }
        let p = publisher();
        let round = Duration::from_secs(2);
        let (ingest, port) = rtmp_server(&p, round);
        let _push = push_until_received(port, &ingest, Duration::from_secs(15));
        let before = ingest.status().pictures;
        assert!(
            before > 0,
            "no pictures from the push: {:?}",
            ingest.status()
        );
        std::thread::sleep(round + Duration::from_secs(1));
        let st = ingest.status();
        // 25 a second for 3 s: well over 40 when nothing cut it.
        assert!(st.pictures > before + 40, "{before} → {st:?}");
        assert_eq!(st.reconnects, 0, "{st:?}");
        assert_eq!(st.state, "receiving");
    }

    /// A stream's extreme times (anyone may call an SRT listener) neither overflow nor
    /// stamp far from now.
    #[test]
    fn extreme_stream_times_dont_overflow() {
        let mut c = StreamClock::default();
        let now = idn_open_protocol::api::timestamp_now();
        for (pts, tb) in [
            (i64::MAX, (i32::MAX, 1)),
            (i64::MIN, (i32::MAX, 1)),
            (i64::MAX, (1, 0)),
            (0, (-5, -7)),
            (1, (1, 90_000)),
        ] {
            let t = c.stamp(Some(pts), tb);
            assert!((t - now).abs() < 50_000_000, "{pts} {tb:?}: {t}");
        }
    }

    /// The least of the last 10 s, a stretch of 1 s at a time: late values don't move
    /// it, old ones are forgotten, and it stays small whatever times it is given.
    #[test]
    fn the_earliest_arrivals_are_the_least_of_the_last_ten_seconds() {
        let mut e = Earliest::default();
        assert_eq!(e.least(), None);
        e.note(0, 1_000);
        e.note(5_000_000, 4_000_000); // 400 ms late
        assert_eq!(e.least(), Some(1_000));
        e.note(15_000_000, 900);
        assert_eq!(e.least(), Some(900));
        // 10.5 s on: the first second forgotten, 1.5 s's still counted.
        e.note(105_000_000, 2_000);
        assert_eq!(e.least(), Some(900));
        e.note(116_000_000, 3_000);
        assert_eq!(e.least(), Some(2_000));
        // Times going back (a clock stepping): still a few stretches only.
        for k in 0..1000 {
            e.note(50_000_000 - k * 20_000_000, k);
        }
        assert!(e.buckets.len() <= Earliest::MAX, "{}", e.buckets.len());
    }

    #[test]
    fn the_line_moves_at_most_500_ppm() {
        let s = 10_000_000; // 1 s
        assert_eq!(slewed_toward(0, 1_000_000, s), 5_000);
        assert_eq!(slewed_toward(0, -1_000_000, s), -5_000);
        assert_eq!(slewed_toward(0, 100, s), 100);
        assert_eq!(slewed_toward(7, 1_000_000, 0), 7);
        assert_eq!(slewed_toward(i64::MAX - 1, i64::MAX, i64::MAX), i64::MAX);
    }

    /// A sender 300 ppm off this machine (fast or slow), its packets 5 ms on the way and
    /// every 7 s held 400 ms and let through at once, for an hour, its first in such a
    /// burst: the stamps of packets on time keep within a few ms of their arrival (by the
    /// first anchor alone, they ran over a second off), and never go back.
    #[test]
    fn a_drifting_sender_is_followed_within_its_jitter() {
        let start = 17_650_000_000_000_000i64;
        for ppm in [300i64, -300, 0] {
            let mut c = StreamClock::default();
            let (mut early, mut late) = (0i64, 0i64);
            let mut prev: Option<i64> = None;
            let mut first_base = None;
            for k in 0..180_000i64 {
                let sent = k * 200_000; // 20 ms apart, 100 ns units
                let stream = sent + sent * ppm / 1_000_000;
                let pts = stream * 9 / 1000; // 90 kHz
                let burst = sent % 70_000_000 < 4_000_000;
                let arrive = if burst {
                    sent - sent % 70_000_000 + 4_000_000
                } else {
                    sent
                } + 50_000;
                let now = start + arrive;
                let stamp = c.stamp_at(Some(pts), (1, 90_000), now);
                let base = c.base.map(|b| b.0);
                assert_eq!(*first_base.get_or_insert(base), base, "never started over");
                // After the first burst: within the snap of the arrivals, and rising.
                if burst || sent < 100_000_000 {
                    continue;
                }
                let lateness = now - stamp;
                assert!(lateness.abs() < 550_000, "{ppm} ppm at {k}: {lateness}");
                if let Some(p) = prev {
                    assert!(stamp > p, "{ppm} ppm: back at {k}: {p} {stamp}");
                }
                prev = Some(stamp);
                // Once the line has slewed onto the arrivals (the first burst left it
                // up to 50 ms off; at 0.2 ms a second at worst).
                if sent >= 3_000_000_000 {
                    early = early.min(lateness);
                    late = late.max(lateness);
                }
            }
            assert!(
                early > -50_000 && late < 200_000,
                "{ppm} ppm: on time arrives {early}..{late} (100 ns) after its stamp"
            );
        }
    }

    /// A jump in the stream's time (a restart) starts the line over at once: that
    /// packet is stamped with its arrival.
    #[test]
    fn a_jump_in_the_streams_time_starts_over() {
        let start = 17_650_000_000_000_000i64;
        let mut c = StreamClock::default();
        for k in 0..100i64 {
            c.stamp_at(Some(k * 3_600), (1, 90_000), start + k * 400_000);
        }
        let now = start + 100 * 400_000;
        assert_eq!(c.stamp_at(Some(90_000 * 3_600), (1, 90_000), now), now);
        let next = c.stamp_at(Some(90_000 * 3_600 + 3_600), (1, 90_000), now + 400_000);
        assert!((next - now - 400_000).abs() < 1_000, "{}", next - now);
    }
}
