//! A render's sound finished into a file: the desk's pass leaves raw float sound
//! ([`RawWriter`], no length limit); [`measure`] reads its loudness and true peak;
//! [`finish`] applies one gain, the fades and a limiter only where the peak asks for one,
//! and writes a WAV or has the `ffmpeg` program encode it, with tags and chapters.

use super::{Fades, Format, Target};
use idn_common::ffmpeg::Program;
use idn_common::sync::LockOk as _;
/// The limiter, the chapters as comments, dB: shared with IDN Voice's exports
/// (`idn_dsp::finish`).
pub use idn_dsp::finish::Chapter;
#[cfg(test)]
use idn_dsp::finish::clock;
use idn_dsp::finish::{Limiter, chapter_comments, db, lin};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
            ffmpeg: None,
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
    /// The `ffmpeg` program, for the encoded formats.
    pub ffmpeg: Option<&'a Path>,
}

/// The longest an encoder may leave the sound given to it untaken: one that takes nothing
/// for so long hangs (its disk doesn't answer), and is stopped. A slow one goes on: each
/// piece taken counts from the start again.
const ENCODER_STILL: Duration = Duration::from_secs(120);
/// How often [`Watch::run`] looks.
const WATCH_EVERY: Duration = Duration::from_millis(100);
/// How long a stopped encoder is waited for: one its disk holds may never end.
const KILLED_WAIT: Duration = Duration::from_secs(5);

/// An encoder as [`Watch`] sees it: its program, and until when the piece it is given now
/// must be taken (`None`: it is given none).
struct Watched {
    child: Mutex<Child>,
    until: Mutex<Option<Instant>>,
    /// Stopped by the watch: it hung.
    hung: AtomicBool,
}

/// Watches the encoders of an export's [`Stream`]s from a thread of its own: writing to one
/// that hangs waits without an end, so only another thread can stop it (a cancel had no
/// effect, and the desk's stop waited for ever).
#[derive(Default)]
pub struct Watch {
    of: Mutex<Vec<Arc<Watched>>>,
    ended: AtomicBool,
}

/// Ends a [`Watch`]'s thread when dropped.
pub struct WatchEnd<'a>(&'a Watch);

impl Drop for WatchEnd<'_> {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::Relaxed);
    }
}

impl Watch {
    /// The watch's thread ends once this is dropped.
    pub fn ending(&self) -> WatchEnd<'_> {
        WatchEnd(self)
    }

    /// The watch's thread: until [`ending`](Self::ending)'s is dropped. Each encoder is
    /// stopped once `cancel` is set, or when it hangs.
    pub fn run(&self, cancel: &AtomicBool) {
        while !self.ended.load(Ordering::Relaxed) {
            std::thread::sleep(WATCH_EVERY);
            let cancelled = cancel.load(Ordering::Relaxed);
            for w in self.of.lock_ok().iter() {
                let late = w.until.lock_ok().is_some_and(|t| Instant::now() > t);
                if late {
                    w.hung.store(true, Ordering::Relaxed);
                }
                if late || cancelled {
                    let _ = w.child.lock_ok().kill();
                }
            }
        }
    }

    fn add(&self, child: Child) -> Arc<Watched> {
        let w = Arc::new(Watched {
            child: Mutex::new(child),
            until: Mutex::new(None),
            hung: AtomicBool::new(false),
        });
        self.of.lock_ok().push(w.clone());
        w
    }
}

impl Watched {
    /// Its end waited for, `limit` at most (`None`: it is still there).
    fn ended_within(&self, limit: Duration) -> io::Result<Option<ExitStatus>> {
        let end = Instant::now() + limit;
        loop {
            // (Not held while it is waited for: the watch stops it.)
            if let Some(s) = self.child.lock_ok().try_wait()? {
                return Ok(Some(s));
            }
            if Instant::now() > end {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Why it stopped, for `dst`: `why`, unless the watch stopped it.
    fn stopped(&self, dst: &Path, why: &str) -> String {
        if self.hung.load(Ordering::Relaxed) {
            format!(
                "{}: ffmpeg took no sound for {} s and was stopped",
                dst.display(),
                ENCODER_STILL.as_secs()
            )
        } else {
            format!("{}: {why}", dst.display())
        }
    }
}

/// `raw` finished into `dst` (its ending the format's): gain, fades and limiter by the
/// job's plan, then a WAV written here or the encoded file made by `ffmpeg`. Written
/// under another name and renamed when whole. `progress` is told 0 to 1 as it goes;
/// `cancel` set stops it (`Err("cancelled")`, nothing left behind).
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

/// `dst` while it is being written: `<name>.part.<ext>` (its ending kept: `ffmpeg`
/// chooses some containers by it).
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

/// The longest `ffmpeg` may take for sound of `seconds`: far more than it needs.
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
    let ffmpeg = job.ffmpeg.ok_or_else(|| Program::Ffmpeg.missing())?;
    // The sound as it will be, raw, beside the file; and its tags and chapters.
    let sound = dst.with_extension("part.f32");
    let meta = dst.with_extension("part.ffmeta");
    let clean = || {
        let _ = std::fs::remove_file(&sound);
        let _ = std::fs::remove_file(&meta);
    };
    let r = (|| {
        let io = |e: io::Error| said(&sound, &e);
        let mut out = BufWriter::with_capacity(1 << 18, File::create(&sound).map_err(io)?);
        let mut bytes = Vec::new();
        // (The first 70%: the sound; the rest: the encoder.)
        processed(raw, job, cancel, &|p| progress(0.7 * p), &mut |x| {
            bytes.clear();
            for s in x {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            out.write_all(&bytes)
        })?;
        out.flush().map_err(io)?;
        drop(out);
        std::fs::write(&meta, ffmeta(job.tags, job.chapters, raw.seconds()))
            .map_err(|e| said(&meta, &e))?;
        let cmd = encoder(ffmpeg, encode_args(raw, Some(&sound), &meta, part, job));
        run(cmd, encode_limit(raw.seconds()), cancel)?;
        progress(1.0);
        Ok(())
    })();
    clean();
    r
}

/// The `ffmpeg` program with `args`: out of the way of live work (a long encode in the
/// background), and with none of IDN's secrets in its environment.
fn encoder(ffmpeg: &Path, args: Vec<std::ffi::OsString>) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args);
    idn_common::cmd::gently(&mut cmd);
    idn_common::supervisor::scrub_secrets(&mut cmd);
    cmd
}

/// The most of an encoder's words kept.
const SAID_MOST: u64 = 64 * 1024;

/// Runs `cmd` to its end: an error with what it said if it fails, takes longer than
/// `limit`, or `cancel` is set (it is stopped then). It ends with the desk, even killed: one
/// left running wrote on into the file the same export, asked for again, was writing.
fn run(mut cmd: Command, limit: Duration, cancel: &AtomicBool) -> Result<(), String> {
    let r = idn_common::cmd::run_until(&mut cmd, limit, cancel, SAID_MOST).map_err(|e| match e
        .kind()
    {
        io::ErrorKind::Interrupted => "cancelled".to_owned(),
        io::ErrorKind::TimedOut => "ffmpeg took too long and was stopped".to_owned(),
        _ => Program::Ffmpeg.not_started(&e),
    })?;
    if r.status.success() {
        return Ok(());
    }
    let last = r.err.lines().rev().find(|l| !l.trim().is_empty());
    Err(format!(
        "ffmpeg failed ({}): {}",
        r.status,
        last.unwrap_or("no message")
    ))
}

/// A value in an `ffmetadata` file: `=`, `;`, `#`, `\` and line ends escaped.
fn meta_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '=' | ';' | '#' | '\\' | '\n' => {
                out.push('\\');
                out.push(c);
            }
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Tags and chapters as an `ffmetadata` file; each chapter to the next one's start, the
/// last to `seconds`. Chapters at or past the end are left out.
fn ffmeta(tags: &[(String, String)], chapters: &[Chapter], seconds: f64) -> String {
    let mut s = String::from(";FFMETADATA1\n");
    for (k, v) in tags {
        s.push_str(&format!("{}={}\n", meta_text(k), meta_text(v)));
    }
    let ms = |x: f64| (x * 1000.0).round() as u64;
    let inside: Vec<&Chapter> = chapters
        .iter()
        .filter(|c| c.at_s >= 0.0 && c.at_s < seconds)
        .collect();
    for (i, c) in inside.iter().enumerate() {
        let end = inside.get(i + 1).map_or(seconds, |n| n.at_s);
        s.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n",
            ms(c.at_s),
            ms(end),
            meta_text(&c.name)
        ));
    }
    s
}

/// `ffmpeg`'s arguments: the raw sound (`sound`; `None`: on its standard input) and the
/// metadata file in, `part` out in the job's format. `raw` says the sound's rate,
/// channels and length.
fn encode_args(
    raw: &Raw,
    sound: Option<&Path>,
    meta: &Path,
    part: &Path,
    job: &Job,
) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = Vec::new();
    let mut add = |s: &str| a.push(s.into());
    for s in ["-hide_banner", "-y", "-loglevel", "error"] {
        add(s);
    }
    for s in ["-f", "f32le", "-ar", &raw.rate.to_string(), "-ac"] {
        add(s);
    }
    add(&raw.channels.to_string());
    add("-i");
    a.push(sound.map_or("pipe:0".into(), Into::into));
    let mut add = |s: &str| a.push(s.into());
    for s in ["-f", "ffmetadata", "-i"] {
        add(s);
    }
    a.push(meta.into());
    let mut add = |s: &str| a.push(s.into());
    for s in ["-map", "0:a", "-map_metadata", "1", "-map_chapters", "1"] {
        add(s);
    }
    match job.format {
        Format::Mp3 { kbps } => {
            for s in ["-c:a", "libmp3lame", "-b:a", &format!("{kbps}k")] {
                add(s);
            }
            // (MP3 goes to 48 kHz: a 96 kHz desk's export at 48.)
            if raw.rate > 48_000 {
                add("-ar");
                add("48000");
            }
            for s in ["-id3v2_version", "3", "-f", "mp3"] {
                add(s);
            }
        }
        Format::Opus { kbps } => {
            // (Opus is 48 kHz inside.)
            for s in [
                "-c:a",
                "libopus",
                "-b:a",
                &format!("{kbps}k"),
                "-ar",
                "48000",
            ] {
                add(s);
            }
            // The Ogg writer's own chapter comments round the seconds up from half a
            // second on (a chapter at 13.891 s written as 14.891): written here instead.
            add("-map_chapters");
            add("-1");
            for c in chapter_comments(job.chapters, raw.seconds()) {
                add("-metadata");
                add(&c);
            }
            add("-f");
            add("opus");
        }
        Format::Flac => {
            for s in [
                "-c:a",
                "flac",
                "-sample_fmt",
                "s32",
                "-bits_per_raw_sample",
                "24",
            ] {
                add(s);
            }
            // The FLAC writer leaves chapters out: as comments, the way players (and
            // ffmpeg itself) read them.
            for c in chapter_comments(job.chapters, raw.seconds()) {
                add("-metadata");
                add(&c);
            }
            add("-f");
            add("flac");
        }
        Format::Wav { .. } => {}
    }
    a.push(part.into());
    a
}

/// Sound written straight into its file as the desk's pass makes it (stems, tracks, and
/// mixes with no loudness target: nothing to measure first, so no raw copy on disk): the
/// fades applied on the way, into a WAV, or to an `ffmpeg` that encodes as it comes.
pub struct Stream {
    sink: Sink,
    dst: PathBuf,
    part: PathBuf,
    meta: Option<PathBuf>,
    channels: usize,
    /// The frames it will get in all, and how many it has.
    frames: u64,
    at: u64,
    /// All of them, seconds.
    seconds: f64,
    fade_in: u64,
    fade_out: u64,
    buf: Vec<f32>,
    bytes: Vec<u8>,
}

enum Sink {
    Wav(Box<idn_common::wav::WavWriter<BufWriter<File>>>),
    Encoder(Option<ChildStdin>, Arc<Watched>),
}

impl Stream {
    /// For `frames` frames of `channels` at `rate`, into `dst` by `job` (its plan is not
    /// used: nothing was measured). Its encoder is one of `watch`'s.
    pub fn open(
        dst: &Path,
        rate: u32,
        channels: usize,
        frames: u64,
        job: &Job,
        watch: &Watch,
    ) -> Result<Stream, String> {
        let part = part_of(dst);
        let shape = Raw {
            path: PathBuf::new(),
            rate,
            channels,
            frames,
        };
        let (sink, meta) = match job.format {
            Format::Wav { float } => {
                use idn_common::pcm::Pcm;
                let fmt = if float { Pcm::F32 } else { Pcm::I24 };
                too_long_for_wav(&shape, fmt.bytes())?;
                let w = idn_common::wav::WavWriter::create(&part, fmt, channels as u16, rate)
                    .map_err(|e| said(&part, &e))?;
                (Sink::Wav(Box::new(w)), None)
            }
            _ => {
                let ffmpeg = job.ffmpeg.ok_or_else(|| Program::Ffmpeg.missing())?;
                let meta = dst.with_extension("part.ffmeta");
                std::fs::write(&meta, ffmeta(job.tags, job.chapters, shape.seconds()))
                    .map_err(|e| said(&meta, &e))?;
                let mut cmd = encoder(ffmpeg, encode_args(&shape, None, &meta, &part, job));
                cmd.stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let started = idn_common::supervisor::spawn_owned_as_is(&mut cmd);
                let mut child = started.map_err(|e| {
                    let _ = std::fs::remove_file(&meta);
                    Program::Ffmpeg.not_started(&e)
                })?;
                (
                    Sink::Encoder(child.stdin.take(), watch.add(child)),
                    Some(meta),
                )
            }
        };
        let per_s = f64::from(rate);
        Ok(Stream {
            sink,
            dst: dst.to_owned(),
            part,
            meta,
            channels,
            frames,
            at: 0,
            seconds: shape.seconds(),
            fade_in: ((job.fades.in_s * per_s) as u64).min(frames),
            fade_out: ((job.fades.out_s * per_s) as u64).min(frames),
            buf: Vec::new(),
            bytes: Vec::new(),
        })
    }

    /// The first `n` frames of each of `ch` (a channel not given is silent) appended.
    pub fn write(&mut self, ch: &[&[f32]], n: usize) -> Result<(), String> {
        self.buf.clear();
        for t in 0..n {
            let g = fade_gain(self.at + t as u64, self.frames, self.fade_in, self.fade_out);
            for c in 0..self.channels {
                let x = ch.get(c).and_then(|c| c.get(t)).copied().unwrap_or(0.0);
                self.buf.push(x * g);
            }
        }
        self.at += n as u64;
        let r = match &mut self.sink {
            Sink::Wav(w) => w.write(&self.buf),
            Sink::Encoder(input, watched) => {
                self.bytes.clear();
                for s in &self.buf {
                    self.bytes.extend_from_slice(&s.to_le_bytes());
                }
                *watched.until.lock_ok() = Some(Instant::now() + ENCODER_STILL);
                let r = match input {
                    Some(i) => i.write_all(&self.bytes),
                    None => Err(io::ErrorKind::BrokenPipe.into()),
                };
                *watched.until.lock_ok() = None;
                r
            }
        };
        r.map_err(|e| match &self.sink {
            Sink::Wav(_) => said(&self.part, &e),
            Sink::Encoder(_, w) => w.stopped(&self.dst, &format!("ffmpeg stopped ({e})")),
        })
    }

    /// All written: the file finished and given its name.
    pub fn close(mut self) -> Result<(), String> {
        let r = match &mut self.sink {
            Sink::Wav(w) => w.sync().map_err(|e| said(&self.part, &e)),
            Sink::Encoder(input, w) => {
                // (Its input closed: it writes the file's end and leaves. A share may take
                // long to have it all on its disk.)
                drop(input.take());
                match w.ended_within(encode_limit(self.seconds)) {
                    Ok(Some(s)) if s.success() => Ok(()),
                    Ok(Some(s)) => Err(w.stopped(&self.dst, &format!("ffmpeg failed ({s})"))),
                    Ok(None) => Err(format!(
                        "{}: ffmpeg took too long to end and was stopped",
                        self.dst.display()
                    )),
                    Err(e) => Err(format!("ffmpeg: {e}")),
                }
            }
        };
        let r = r.and_then(|()| {
            idn_common::fsutil::put_in_place(&self.part, &self.dst).map_err(|e| said(&self.dst, &e))
        });
        if r.is_ok() {
            // (Nothing left for `drop` to take away.)
            self.part = PathBuf::new();
        }
        r
    }
}

impl Drop for Stream {
    /// Its encoder stopped if it still runs (given up before its end), and nothing but
    /// a finished file left behind.
    fn drop(&mut self) {
        if let Sink::Encoder(input, w) = &mut self.sink {
            drop(input.take());
            let _ = w.child.lock_ok().kill();
            let _ = w.ended_within(KILLED_WAIT);
        }
        if let Some(m) = self.meta.take() {
            let _ = std::fs::remove_file(m);
        }
        if !self.part.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

#[cfg(test)]
mod tests;
