//! A render's sound finished into a file: the desk's pass leaves raw float sound
//! ([`RawWriter`], no length limit); [`measure`] reads its loudness and true peak;
//! [`finish`] applies one gain, the fades and a limiter only where the peak asks for one,
//! and writes a WAV or encodes it through the media worker (FFmpeg in a process of its own,
//! `idn_common::media_worker`), with tags and chapters.

use super::{Fades, Format, Target};
use idn_common::media_worker::{SoundAbout, SoundChapter, SoundWriter};
/// The limiter, the chapters as comments, dB: shared with IDN Voice's exports
/// (`idn_dsp::finish`).
pub use idn_dsp::finish::Chapter;
#[cfg(test)]
use idn_dsp::finish::clock;
use idn_dsp::finish::{Limiter, chapter_comments, db, lin};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

/// Frames read or written at a time.
const CHUNK: usize = 8192;

/// Raw sound on disk: interleaved 32-bit float, little-endian, no header.
#[derive(Debug, Clone, PartialEq)]
pub struct Raw {
    pub path: PathBuf,
    pub rate: u32,
    pub channels: usize,
    pub frames: u64,
}

impl Raw {
    /// Its length in seconds.
    pub fn seconds(&self) -> f64 {
        self.frames as f64 / f64::from(self.rate.max(1))
    }
}

/// Raw sound being written by the desk's pass.
pub struct RawWriter {
    out: BufWriter<File>,
    raw: Raw,
    buf: Vec<u8>,
}

impl RawWriter {
    pub fn create(path: &Path, rate: u32, channels: usize) -> io::Result<RawWriter> {
        Ok(RawWriter {
            out: BufWriter::with_capacity(1 << 18, File::create(path)?),
            raw: Raw {
                path: path.to_owned(),
                rate,
                channels: channels.max(1),
                frames: 0,
            },
            buf: Vec::new(),
        })
    }

    /// The first `n` frames of each of `ch` (one slice per channel; a channel not given
    /// is silent) appended.
    pub fn write(&mut self, ch: &[&[f32]], n: usize) -> io::Result<()> {
        self.buf.clear();
        for t in 0..n {
            for c in 0..self.raw.channels {
                let x = ch.get(c).and_then(|c| c.get(t)).copied().unwrap_or(0.0);
                self.buf.extend_from_slice(&x.to_le_bytes());
            }
        }
        self.out.write_all(&self.buf)?;
        self.raw.frames += n as u64;
        Ok(())
    }

    /// Frames written so far.
    pub fn frames(&self) -> u64 {
        self.raw.frames
    }

    /// Flushed: what was written.
    pub fn done(mut self) -> io::Result<Raw> {
        self.out.flush()?;
        Ok(self.raw)
    }
}

/// Raw sound read in chunks of frames, interleaved.
struct RawReader {
    file: BufReader<File>,
    channels: usize,
    left: u64,
    bytes: Vec<u8>,
}

impl RawReader {
    fn open(raw: &Raw) -> io::Result<RawReader> {
        Ok(RawReader {
            file: BufReader::with_capacity(1 << 18, File::open(&raw.path)?),
            channels: raw.channels,
            left: raw.frames,
            bytes: Vec::new(),
        })
    }

    /// The next frames (up to [`CHUNK`]) into `out`, interleaved: how many frames.
    fn next(&mut self, out: &mut Vec<f32>) -> io::Result<usize> {
        let n = (CHUNK as u64).min(self.left) as usize;
        self.bytes.resize(n * self.channels * 4, 0);
        self.file.read_exact(&mut self.bytes)?;
        out.clear();
        out.extend(
            self.bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
        self.left -= n as u64;
        Ok(n)
    }
}

/// Taps a phase of the true-peak meter's 4× interpolator, and its phases.
const TP_TAPS: usize = 12;
const TP_PHASES: usize = 4;

/// The interpolator's coefficients: a windowed sinc, a row a phase (row 0 is the sample
/// itself).
fn tp_filter() -> [[f32; TP_TAPS]; TP_PHASES] {
    let mut h = [[0f32; TP_TAPS]; TP_PHASES];
    let half = TP_TAPS as f64 / 2.0;
    for (p, row) in h.iter_mut().enumerate() {
        for (k, c) in row.iter_mut().enumerate() {
            // The tap's distance from the point interpolated, in input samples.
            let t = k as f64 - (half - 1.0) - p as f64 / TP_PHASES as f64;
            let sinc = if t.abs() < 1e-9 {
                1.0
            } else {
                (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t)
            };
            // (Hann over the taps' span.)
            let w = 0.5 + 0.5 * (std::f64::consts::PI * t / half).cos();
            *c = (sinc * w.max(0.0)) as f32;
        }
    }
    h
}

/// A true-peak meter (BS.1770's way: the peak of the sound interpolated four times), for
/// one channel.
struct TruePeak {
    h: [[f32; TP_TAPS]; TP_PHASES],
    /// The last [`TP_TAPS`] samples, oldest first (kept twice over, so a window of them
    /// is always one slice).
    hist: [f32; 2 * TP_TAPS],
    at: usize,
    peak: f32,
}

impl TruePeak {
    fn new() -> TruePeak {
        TruePeak {
            h: tp_filter(),
            hist: [0.0; 2 * TP_TAPS],
            at: 0,
            peak: 0.0,
        }
    }

    fn take(&mut self, x: f32) {
        self.hist[self.at] = x;
        self.hist[self.at + TP_TAPS] = x;
        self.at = (self.at + 1) % TP_TAPS;
        let w = &self.hist[self.at..self.at + TP_TAPS];
        for row in &self.h {
            let y: f32 = row.iter().zip(w).map(|(c, s)| c * s).sum();
            self.peak = self.peak.max(y.abs());
        }
    }
}

/// What [`measure`] read: integrated loudness (LUFS; −144 for silence), the true peak
/// and the sample peak (dBFS; −144 for silence).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub lufs: f32,
    pub true_peak: f32,
    pub peak: f32,
}

/// The loudness and peaks of `raw` (mono counts as the same sound on both sides, as it
/// plays; more than two channels: the first two). `Interrupted` once `cancel` is set.
pub fn measure(raw: &Raw, cancel: &AtomicBool) -> io::Result<Measured> {
    let mut r = RawReader::open(raw)?;
    let mut meter = crate::dsp::Loudness::at(raw.rate);
    let sides = raw.channels.min(2);
    let mut tp: Vec<TruePeak> = (0..sides).map(|_| TruePeak::new()).collect();
    let mut peak = 0f32;
    let (mut x, mut l, mut rt) = (Vec::new(), Vec::new(), Vec::new());
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = r.next(&mut x)?;
        if n == 0 {
            break;
        }
        l.clear();
        rt.clear();
        for f in x.chunks_exact(raw.channels) {
            l.push(f[0]);
            rt.push(f[sides - 1]);
            for (m, &s) in tp.iter_mut().zip(f) {
                m.take(s);
                peak = peak.max(s.abs());
            }
        }
        meter.take(&l, &rt);
    }
    let true_peak = tp.iter().map(|m| m.peak).fold(peak, f32::max);
    Ok(Measured {
        lufs: meter.integrated(),
        true_peak: db(true_peak),
        peak: db(peak),
    })
}

/// What to do to a render's sound: [`Plan::of`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    /// One gain over all of it, dB.
    pub gain_db: f32,
    /// The limiter's ceiling for sample peaks, dBFS; `None`: no limiter (the peak stays
    /// under the target without one).
    pub ceiling_db: Option<f32>,
}

impl Plan {
    /// Nothing changed.
    pub const AS_IT_IS: Plan = Plan {
        gain_db: 0.0,
        ceiling_db: None,
    };

    /// For sound measured as `m` to reach `target`: the gain to its loudness (none for
    /// silence), and a limiter only if the true peak would then pass the target's; its
    /// ceiling lower by what the true peak stood above the sample peak, so the true peak
    /// stays under too.
    pub fn of(m: Measured, target: Target) -> Plan {
        let Some(gain_db) = idn_dsp::finish::gain_to(m.lufs, target.lufs, 40.0) else {
            return Plan::AS_IT_IS;
        };
        let over = m.true_peak + gain_db > target.true_peak;
        let between = (m.true_peak - m.peak).clamp(0.0, 3.0);
        Plan {
            gain_db,
            ceiling_db: over.then_some(target.true_peak - between - 0.1),
        }
    }
}

/// `plan` for `raw` made sure of: the sound is run through it (gain, `fades`, limiter)
/// and its true peak read; while that is over `target`'s, the limiter's ceiling goes
/// down by what it is over. (The ceiling is for sample peaks, and limiting sharp peaks
/// changes what stands between the samples: clicks came out 0.7 dB over.) A plan with
/// no limiter is as it was.
pub fn fit(
    raw: &Raw,
    mut plan: Plan,
    target: Target,
    fades: Fades,
    cancel: &AtomicBool,
) -> Result<Plan, String> {
    for _ in 0..FIT_TRIES {
        let Some(ceiling) = plan.ceiling_db else {
            break;
        };
        let job = Job {
            plan,
            fades,
            format: Format::Wav { float: true },
            tags: &[],
            chapters: &[],
        };
        let mut tp: Vec<TruePeak> = (0..raw.channels).map(|_| TruePeak::new()).collect();
        processed(raw, &job, cancel, &|_| {}, &mut |x| {
            for f in x.chunks_exact(raw.channels) {
                for (m, &s) in tp.iter_mut().zip(f) {
                    m.take(s);
                }
            }
            Ok(())
        })?;
        let over = db(tp.iter().map(|m| m.peak).fold(0.0, f32::max)) - target.true_peak;
        if over <= 0.0 {
            break;
        }
        plan.ceiling_db = Some(ceiling - over - 0.05);
    }
    Ok(plan)
}

/// How often [`fit`] lowers the ceiling at most.
const FIT_TRIES: usize = 4;

/// What [`finish`] makes of a render's raw sound.
#[derive(Debug, Clone)]
pub struct Job<'a> {
    pub plan: Plan,
    pub fades: Fades,
    pub format: Format,
    pub tags: &'a [(String, String)],
    pub chapters: &'a [Chapter],
}

/// The longest an encoder may leave the sound given to it untaken: one that takes nothing
/// for so long hangs (its disk doesn't answer), and is given up. A slow one goes on: each
/// piece taken counts from the start again.
const ENCODER_STILL: Duration = Duration::from_secs(120);
/// How often an encoder that is waited for is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(2);
/// How long an encoder told to stop is waited for: its worker is killed, but one its disk
/// holds may not end, and is left behind, its thread ending when the disk does.
const STOPPED_WAIT: Duration = Duration::from_secs(5);
/// Pieces of sound ([`CHUNK`] frames) that wait for an encoder at most.
const WAITING_MOST: usize = 8;

/// What an [`Encoder`]'s thread is given: a piece of sound, or `None` for its end.
type Piece = Option<Vec<f32>>;

/// An encoder: a media worker of its own, given its sound by a thread of its own at a low
/// priority (a worker or a disk that hangs holds that thread only), a piece at a time. One
/// that breaks has failed, nothing more.
struct Encoder {
    /// `None`: told all, or given up.
    input: Option<SyncSender<Piece>>,
    done: Receiver<io::Result<()>>,
    /// Ends what it does once set.
    stop: Arc<AtomicBool>,
    /// How it ended was received, or is waited for no longer.
    ended: bool,
    /// Sound (interleaved) until there is a piece of it, and how long that is.
    piece: Vec<f32>,
    piece_len: usize,
}

impl Encoder {
    /// `raw`'s sound (its rate, channels and length; not its file) into `part` by `job`.
    fn open(raw: &Raw, part: &Path, job: &Job) -> Result<Encoder, String> {
        let format = job.format.encoder().ok_or("a WAV has no encoder")?;
        let (rate, channels, limit) = (raw.rate, raw.channels, encode_limit(raw.seconds()));
        let (part, about) = (part.to_owned(), about(job, raw.seconds()));
        Encoder::start(channels, move |input, stop| {
            let mut w = SoundWriter::create(&part, format, rate, channels, &about, stop)?;
            for piece in input {
                match piece {
                    Some(x) => w.write(&x)?,
                    None => return w.finish(limit),
                }
            }
            // (Its input gone without the end: given up.)
            Err(io::ErrorKind::Interrupted.into())
        })
    }

    /// `work` on the encoder's thread, given the pieces and its stop flag.
    fn start(
        channels: usize,
        work: impl FnOnce(Receiver<Piece>, Arc<AtomicBool>) -> io::Result<()> + Send + 'static,
    ) -> Result<Encoder, String> {
        let (input, pieces) = std::sync::mpsc::sync_channel(WAITING_MOST);
        let (tell, done) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("idn-mixer-encode".into())
            .spawn(move || {
                idn_common::rt::background_this_thread();
                let work = std::panic::AssertUnwindSafe(|| work(pieces, flag));
                let r = std::panic::catch_unwind(work)
                    .unwrap_or_else(|_| Err(io::Error::other("it broke on this sound")));
                let _ = tell.send(r);
            })
            .map_err(|e| format!("the encoder's thread: {e}"))?;
        Ok(Encoder {
            input: Some(input),
            done,
            stop,
            ended: false,
            piece: Vec::new(),
            piece_len: CHUNK * channels.max(1),
        })
    }

    /// Interleaved sound appended. Waits while the encoder is behind, until `cancel` is set.
    fn write(&mut self, x: &[f32], cancel: &AtomicBool) -> Result<(), String> {
        self.piece.extend_from_slice(x);
        if self.piece.len() < self.piece_len {
            return Ok(());
        }
        let next = Vec::with_capacity(self.piece.capacity());
        let piece = std::mem::replace(&mut self.piece, next);
        self.give(Some(piece), cancel)
    }

    /// `piece` handed over.
    fn give(&mut self, mut piece: Piece, cancel: &AtomicBool) -> Result<(), String> {
        let until = Instant::now() + ENCODER_STILL;
        loop {
            if cancel.load(Ordering::Relaxed) {
                self.give_up();
                return Err("cancelled".into());
            }
            let Some(input) = &self.input else {
                return Err("ffmpeg was stopped".into());
            };
            match input.try_send(piece) {
                Ok(()) => return Ok(()),
                // (It has ended: it says why.)
                Err(TrySendError::Disconnected(_)) => return Err(self.why()),
                Err(TrySendError::Full(p)) => piece = p,
            }
            if Instant::now() > until {
                self.give_up();
                return Err(format!(
                    "ffmpeg took no sound for {} s and was stopped",
                    ENCODER_STILL.as_secs()
                ));
            }
            std::thread::sleep(LOOK_EVERY);
        }
    }

    /// The end told, and the file waited for, `limit` at most (a share may take long to
    /// have it all on its disk), until `cancel` is set.
    fn close(&mut self, limit: Duration, cancel: &AtomicBool) -> Result<(), String> {
        let left = std::mem::take(&mut self.piece);
        if !left.is_empty() {
            self.give(Some(left), cancel)?;
        }
        self.give(None, cancel)?;
        let until = Instant::now() + limit;
        loop {
            match self.done.recv_timeout(LOOK_EVERY) {
                Ok(r) => {
                    self.ended = true;
                    return r.map_err(|e| format!("ffmpeg failed ({e})"));
                }
                Err(RecvTimeoutError::Disconnected) => return Err(self.why()),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if cancel.load(Ordering::Relaxed) {
                self.give_up();
                return Err("cancelled".into());
            }
            if Instant::now() > until {
                self.give_up();
                return Err("ffmpeg took too long to end and was stopped".into());
            }
        }
    }

    /// Why it ended before it was told to.
    fn why(&mut self) -> String {
        let said = self.done.recv_timeout(STOPPED_WAIT);
        self.ended = true;
        match said {
            Ok(Err(e)) => format!("ffmpeg failed ({e})"),
            _ => "ffmpeg ended before the sound did".into(),
        }
    }

    /// Stopped, if it still runs: ended when this returns, or left behind.
    fn give_up(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.input = None;
        if !self.ended {
            let _ = self.done.recv_timeout(STOPPED_WAIT);
            self.ended = true;
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.give_up();
    }
}

/// `raw` finished into `dst` (its ending the format's): gain, fades and limiter by the
/// job's plan, then a WAV or an encoded file. Written under another name and renamed when
/// whole. `progress` is told 0 to 1 as it goes; `cancel` set stops it (`Err("cancelled")`,
/// nothing left behind).
pub fn finish(
    raw: &Raw,
    dst: &Path,
    job: &Job,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Result<(), String> {
    let part = part_of(dst);
    let r = match job.format {
        Format::Wav { float } => to_wav(raw, &part, job, float, cancel, progress),
        _ => to_encoded(raw, dst, &part, job, cancel, progress),
    };
    let r =
        r.and_then(|()| idn_common::fsutil::put_in_place(&part, dst).map_err(|e| said(dst, &e)));
    if r.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    r
}

/// `dst` while it is being written: `<name>.part.<ext>`.
fn part_of(dst: &Path) -> PathBuf {
    let ext = dst.extension().and_then(|e| e.to_str()).unwrap_or("out");
    dst.with_extension(format!("part.{ext}"))
}

fn said(p: &Path, e: &dyn std::fmt::Display) -> String {
    format!("{}: {e}", p.display())
}

/// The sound of `raw` with the plan's gain, the fades and the limiter, a chunk at a time
/// (interleaved) to `sink`.
fn processed(
    raw: &Raw,
    job: &Job,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
    sink: &mut dyn FnMut(&[f32]) -> io::Result<()>,
) -> Result<(), String> {
    let io = |e: io::Error| said(&raw.path, &e);
    let mut r = RawReader::open(raw).map_err(io)?;
    let gain = lin(job.plan.gain_db);
    let mut limiter = job
        .plan
        .ceiling_db
        .map(|c| Limiter::new(c, raw.rate, raw.channels));
    let rate = f64::from(raw.rate);
    let fade_in = ((job.fades.in_s * rate) as u64).min(raw.frames);
    let fade_out = ((job.fades.out_s * rate) as u64).min(raw.frames);
    let (mut x, mut y) = (Vec::new(), Vec::new());
    let mut at = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let n = r.next(&mut x).map_err(io)?;
        if n == 0 {
            break;
        }
        for (k, f) in x.chunks_exact_mut(raw.channels).enumerate() {
            let g = gain * fade_gain(at + k as u64, raw.frames, fade_in, fade_out);
            for s in f {
                *s *= g;
            }
        }
        at += n as u64;
        match &mut limiter {
            Some(l) => {
                y.clear();
                for f in x.chunks_exact(raw.channels) {
                    l.frame(f, &mut y);
                }
                sink(&y).map_err(io)?;
            }
            None => sink(&x).map_err(io)?,
        }
        progress(at as f32 / raw.frames.max(1) as f32);
    }
    if let Some(l) = &mut limiter {
        y.clear();
        l.flush(&mut y);
        sink(&y).map_err(io)?;
    }
    Ok(())
}

/// The fades' gain at frame `t` of `frames`: up over the first `fade_in` frames, down
/// over the last `fade_out`.
fn fade_gain(t: u64, frames: u64, fade_in: u64, fade_out: u64) -> f32 {
    let mut g = 1.0;
    if t < fade_in {
        g *= curve(t as f64 / fade_in as f64);
    }
    if frames.saturating_sub(t) <= fade_out {
        g *= curve(frames.saturating_sub(t + 1) as f64 / fade_out as f64);
    }
    g
}

/// A fade's gain at `x` of its way (0 to 1): a raised cosine.
fn curve(x: f64) -> f32 {
    (0.5 - 0.5 * (std::f64::consts::PI * x.clamp(0.0, 1.0)).cos()) as f32
}

/// An error if sound of `raw`'s shape, `bytes` a sample, is more than one WAV file holds.
fn too_long_for_wav(raw: &Raw, bytes: usize) -> Result<(), String> {
    if raw.frames * raw.channels as u64 * bytes as u64 > idn_common::wav::MAX_DATA {
        return Err(format!(
            "too long for one WAV file ({:.1} h at this rate): choose a shorter range, 24-bit \
             or FLAC",
            raw.seconds() / 3600.0
        ));
    }
    Ok(())
}

fn to_wav(
    raw: &Raw,
    part: &Path,
    job: &Job,
    float: bool,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Result<(), String> {
    use idn_common::pcm::Pcm;
    let fmt = if float { Pcm::F32 } else { Pcm::I24 };
    too_long_for_wav(raw, fmt.bytes())?;
    let io = |e: io::Error| said(part, &e);
    let mut w =
        idn_common::wav::WavWriter::create(part, fmt, raw.channels as u16, raw.rate).map_err(io)?;
    processed(raw, job, cancel, progress, &mut |x| w.write(x))?;
    w.sync().map_err(io)
}

/// The longest an encoder may take to end its file, for sound of `seconds`: far more than it
/// needs.
fn encode_limit(seconds: f64) -> Duration {
    Duration::from_secs_f64(600.0 + seconds)
}

fn to_encoded(
    raw: &Raw,
    dst: &Path,
    part: &Path,
    job: &Job,
    cancel: &AtomicBool,
    progress: &dyn Fn(f32),
) -> Result<(), String> {
    let mut encoder = Encoder::open(raw, part, job).map_err(|e| of(dst, e))?;
    let mut failed = None;
    // (Encoded as it is made; the last hundredth is the file's end.)
    let r = processed(raw, job, cancel, &|p| progress(0.99 * p), &mut |x| {
        encoder.write(x, cancel).map_err(|e| {
            failed = Some(e);
            io::Error::other("its encoder ended")
        })
    });
    // (The encoder's own words, not those of the sound's reading it ended.)
    failed.map_or(r, |e| Err(of(dst, e)))?;
    encoder
        .close(encode_limit(raw.seconds()), cancel)
        .map_err(|e| of(dst, e))?;
    progress(1.0);
    Ok(())
}

/// `why` the file `dst` failed; a cancel is said as it is.
fn of(dst: &Path, why: String) -> String {
    if why == "cancelled" {
        why
    } else {
        said(dst, &why)
    }
}

/// What the file of `job`, `seconds` long, says of itself: its tags, and its chapters (as
/// the MP3's own, or as comments, the way players read them from FLAC and Ogg files).
fn about(job: &Job, seconds: f64) -> SoundAbout {
    let mut tags: Vec<_> = job
        .tags
        .iter()
        .map(|(k, v)| (k.replace('\r', ""), v.replace('\r', "")))
        .collect();
    let mut chapters = Vec::new();
    if let Format::Mp3 { .. } = job.format {
        chapters = spans(job.chapters, seconds);
    } else {
        for c in chapter_comments(job.chapters, seconds) {
            if let Some((k, v)) = c.split_once('=') {
                tags.push((k.to_owned(), v.to_owned()));
            }
        }
    }
    SoundAbout { tags, chapters }
}

/// Each chapter to the next one's start, the last to `seconds`. Chapters at or past the
/// end are left out.
fn spans(chapters: &[Chapter], seconds: f64) -> Vec<SoundChapter> {
    let ms = |x: f64| (x * 1000.0).round() as i64;
    let inside: Vec<&Chapter> = chapters
        .iter()
        .filter(|c| c.at_s >= 0.0 && c.at_s < seconds)
        .collect();
    inside
        .iter()
        .enumerate()
        .map(|(i, c)| SoundChapter {
            start_ms: ms(c.at_s),
            end_ms: ms(inside.get(i + 1).map_or(seconds, |n| n.at_s)),
            name: c.name.replace('\r', ""),
        })
        .collect()
}

/// Sound written straight into its file as the desk's pass makes it (stems, tracks, and
/// mixes with no loudness target: nothing to measure first, so no raw copy on disk): the
/// fades applied on the way, into a WAV, or to an encoder that encodes as it comes.
pub struct Stream {
    sink: Sink,
    dst: PathBuf,
    part: PathBuf,
    channels: usize,
    /// The frames it will get in all, and how many it has.
    frames: u64,
    at: u64,
    /// All of them, seconds.
    seconds: f64,
    fade_in: u64,
    fade_out: u64,
    buf: Vec<f32>,
}

enum Sink {
    Wav(Box<idn_common::wav::WavWriter<BufWriter<File>>>),
    Encoder(Encoder),
}

impl Stream {
    /// For `frames` frames of `channels` at `rate`, into `dst` by `job` (its plan is not
    /// used: nothing was measured).
    pub fn open(
        dst: &Path,
        rate: u32,
        channels: usize,
        frames: u64,
        job: &Job,
    ) -> Result<Stream, String> {
        let part = part_of(dst);
        let shape = Raw {
            path: PathBuf::new(),
            rate,
            channels,
            frames,
        };
        let sink = match job.format {
            Format::Wav { float } => {
                use idn_common::pcm::Pcm;
                let fmt = if float { Pcm::F32 } else { Pcm::I24 };
                too_long_for_wav(&shape, fmt.bytes())?;
                let w = idn_common::wav::WavWriter::create(&part, fmt, channels as u16, rate)
                    .map_err(|e| said(&part, &e))?;
                Sink::Wav(Box::new(w))
            }
            _ => Sink::Encoder(Encoder::open(&shape, &part, job).map_err(|e| of(dst, e))?),
        };
        let per_s = f64::from(rate);
        Ok(Stream {
            sink,
            dst: dst.to_owned(),
            part,
            channels,
            frames,
            at: 0,
            seconds: shape.seconds(),
            fade_in: ((job.fades.in_s * per_s) as u64).min(frames),
            fade_out: ((job.fades.out_s * per_s) as u64).min(frames),
            buf: Vec::new(),
        })
    }

    /// The first `n` frames of each of `ch` (a channel not given is silent) appended. An
    /// encoder that is behind is waited for until `cancel` is set.
    pub fn write(&mut self, ch: &[&[f32]], n: usize, cancel: &AtomicBool) -> Result<(), String> {
        self.buf.clear();
        for t in 0..n {
            let g = fade_gain(self.at + t as u64, self.frames, self.fade_in, self.fade_out);
            for c in 0..self.channels {
                let x = ch.get(c).and_then(|c| c.get(t)).copied().unwrap_or(0.0);
                self.buf.push(x * g);
            }
        }
        self.at += n as u64;
        match &mut self.sink {
            Sink::Wav(w) => w.write(&self.buf).map_err(|e| said(&self.part, &e)),
            Sink::Encoder(e) => e.write(&self.buf, cancel).map_err(|e| of(&self.dst, e)),
        }
    }

    /// All written: the file finished and given its name (`cancel` set: given up).
    pub fn close(mut self, cancel: &AtomicBool) -> Result<(), String> {
        let limit = encode_limit(self.seconds);
        match &mut self.sink {
            Sink::Wav(w) => w.sync().map_err(|e| said(&self.part, &e))?,
            Sink::Encoder(e) => e.close(limit, cancel).map_err(|e| of(&self.dst, e))?,
        }
        idn_common::fsutil::put_in_place(&self.part, &self.dst).map_err(|e| said(&self.dst, &e))?;
        // (Nothing left for `drop` to take away.)
        self.part = PathBuf::new();
        Ok(())
    }
}

impl Drop for Stream {
    /// Its encoder stopped if it still runs (given up before its end), and nothing but
    /// a finished file left behind.
    fn drop(&mut self) {
        if let Sink::Encoder(e) = &mut self.sink {
            e.give_up();
        }
        if !self.part.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

#[cfg(test)]
mod tests;
