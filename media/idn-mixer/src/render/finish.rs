//! A render's sound finished into a file: the desk's pass leaves raw float sound
//! ([`RawWriter`], no length limit); [`measure`] reads its loudness and true peak;
//! [`finish`] applies one gain, the fades and a limiter only where the peak asks for one,
//! and writes a WAV or has the `ffmpeg` program encode it, with tags and chapters.

use super::{Fades, Format, Target};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

fn db(x: f32) -> f32 {
    if x > 1e-7 { 20.0 * x.log10() } else { -144.0 }
}

fn lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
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
        if m.lufs <= -70.0 {
            return Plan::AS_IT_IS;
        }
        let gain_db = (target.lufs - m.lufs).clamp(-40.0, 40.0);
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

/// The limiter's look-ahead and release, seconds.
const LOOK_S: f64 = 0.005;
const RELEASE_S: f64 = 0.100;

/// A look-ahead limiter over all channels together: frames go in, and come out `look`
/// frames later with no sample over the ceiling, the gain moving smoothly to each peak
/// before it comes.
struct Limiter {
    ceiling: f32,
    look: usize,
    channels: usize,
    /// The frames waiting, interleaved.
    delay: VecDeque<f32>,
    /// The gain each frame asks for, after the release (never more than it asks).
    release: f32,
    last: f32,
    /// The lowest asked over the last `look + 1` frames: (frame number, gain), rising.
    mins: VecDeque<(u64, f32)>,
    /// Those lows over the last `look` frames, and their sum.
    lows: VecDeque<f32>,
    sum: f64,
    /// Frames in, and out.
    n: u64,
    out: u64,
}

impl Limiter {
    fn new(ceiling_db: f32, rate: u32, channels: usize) -> Limiter {
        let look = ((LOOK_S * f64::from(rate)) as usize).max(1);
        Limiter {
            ceiling: lin(ceiling_db),
            look,
            channels,
            delay: VecDeque::with_capacity((look + CHUNK) * channels),
            release: (1.0 - (-1.0 / (RELEASE_S * f64::from(rate))).exp()) as f32,
            last: 1.0,
            mins: VecDeque::new(),
            lows: VecDeque::with_capacity(look + 1),
            sum: 0.0,
            n: 0,
            out: 0,
        }
    }

    /// One frame in; one out into `out` once `look` frames are in.
    fn frame(&mut self, f: &[f32], out: &mut Vec<f32>) {
        let peak = f.iter().fold(0f32, |m, x| m.max(x.abs()));
        let ask = if peak > self.ceiling {
            self.ceiling / peak
        } else {
            1.0
        };
        // Back up slowly after a peak; down at once (the window below smooths that).
        let g = ask.min(self.last + (1.0 - self.last) * self.release);
        self.last = g;
        while self.mins.back().is_some_and(|&(_, m)| m >= g) {
            self.mins.pop_back();
        }
        self.mins.push_back((self.n, g));
        while self
            .mins
            .front()
            .is_some_and(|&(k, _)| k + (self.look as u64) < self.n)
        {
            self.mins.pop_front();
        }
        let low = self.mins.front().map_or(1.0, |&(_, m)| m);
        self.lows.push_back(low);
        self.sum += f64::from(low);
        if self.lows.len() > self.look
            && let Some(old) = self.lows.pop_front()
        {
            self.sum -= f64::from(old);
        }
        self.delay.extend(f.iter().copied());
        self.n += 1;
        if self.n > self.look as u64 {
            let gain = (self.sum / self.lows.len() as f64) as f32;
            for _ in 0..self.channels {
                let x = self.delay.pop_front().unwrap_or(0.0);
                out.push(x * gain);
            }
            self.out += 1;
        }
    }

    /// The frames still waiting, out.
    fn flush(&mut self, out: &mut Vec<f32>) {
        let silent = vec![0f32; self.channels];
        let all = self.n;
        while self.out < all {
            self.frame(&silent, out);
        }
    }
}

/// A chapter: where it starts in the file (seconds) and its name.
#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub at_s: f64,
    pub name: String,
}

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
    let r = r.and_then(|()| std::fs::rename(&part, dst).map_err(|e| said(dst, &e)));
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

/// Said when an encoded format is asked for and the program isn't there.
const NO_FFMPEG: &str =
    "this format needs the ffmpeg program in IDN's programs folder (or on the PATH)";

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
    let ffmpeg = job.ffmpeg.ok_or(NO_FFMPEG)?;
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
        let mut cmd = Command::new(ffmpeg);
        cmd.args(encode_args(raw, Some(&sound), &meta, part, job))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // (Out of the way of live work: a long encode in the background.)
        idn_common::cmd::gently(&mut cmd);
        run(cmd, encode_limit(raw.seconds()), cancel)?;
        progress(1.0);
        Ok(())
    })();
    clean();
    r
}

/// Runs `cmd` to its end: an error with what it said if it fails, takes longer than
/// `limit`, or `cancel` is set (it is stopped then).
fn run(mut cmd: Command, limit: Duration, cancel: &AtomicBool) -> Result<(), String> {
    let mut child = cmd.spawn().map_err(|e| format!("ffmpeg: {e}"))?;
    // (Its errors read as they come: a full pipe would stop it.)
    let said = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = e.by_ref().take(64 * 1024).read_to_end(&mut s);
            let _ = io::copy(&mut e, &mut io::sink());
            String::from_utf8_lossy(&s).into_owned()
        })
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => {}
            Err(e) => break Err(format!("ffmpeg: {e}")),
        }
        let cancelled = cancel.load(Ordering::Relaxed);
        if cancelled || start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break Err(if cancelled {
                "cancelled".to_owned()
            } else {
                "ffmpeg took too long and was stopped".to_owned()
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = said.and_then(|t| t.join().ok()).unwrap_or_default();
    match status? {
        s if s.success() => Ok(()),
        s => {
            let last = text.lines().rev().find(|l| !l.trim().is_empty());
            Err(format!(
                "ffmpeg failed ({s}): {}",
                last.unwrap_or("no message")
            ))
        }
    }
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

/// `HH:MM:SS.mmm`, as chapter comments give a time.
fn clock(seconds: f64) -> String {
    let ms = (seconds.max(0.0) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// The chapters inside `seconds` of sound as comments (`CHAPTERnnn=HH:MM:SS.mmm`,
/// `CHAPTERnnnNAME=…`), the way players and `ffmpeg` read them from FLAC and Ogg files.
fn chapter_comments(chapters: &[Chapter], seconds: f64) -> Vec<String> {
    chapters
        .iter()
        .filter(|c| c.at_s >= 0.0 && c.at_s < seconds)
        .enumerate()
        .flat_map(|(i, c)| {
            [
                format!("CHAPTER{:03}={}", i + 1, clock(c.at_s)),
                format!("CHAPTER{:03}NAME={}", i + 1, c.name),
            ]
        })
        .collect()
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
    fade_in: u64,
    fade_out: u64,
    buf: Vec<f32>,
    bytes: Vec<u8>,
}

enum Sink {
    Wav(Box<idn_common::wav::WavWriter<BufWriter<File>>>),
    Encoder(std::process::Child),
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
                let ffmpeg = job.ffmpeg.ok_or(NO_FFMPEG)?;
                let meta = dst.with_extension("part.ffmeta");
                std::fs::write(&meta, ffmeta(job.tags, job.chapters, shape.seconds()))
                    .map_err(|e| said(&meta, &e))?;
                let mut cmd = Command::new(ffmpeg);
                cmd.args(encode_args(&shape, None, &meta, &part, job))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                idn_common::cmd::gently(&mut cmd);
                let child = cmd.spawn().map_err(|e| {
                    let _ = std::fs::remove_file(&meta);
                    format!("ffmpeg: {e}")
                })?;
                (Sink::Encoder(child), Some(meta))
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
            Sink::Encoder(child) => {
                self.bytes.clear();
                for s in &self.buf {
                    self.bytes.extend_from_slice(&s.to_le_bytes());
                }
                match child.stdin.as_mut() {
                    Some(i) => i.write_all(&self.bytes),
                    None => Err(io::ErrorKind::BrokenPipe.into()),
                }
            }
        };
        r.map_err(|e| match &self.sink {
            Sink::Wav(_) => said(&self.part, &e),
            Sink::Encoder(_) => format!("{}: ffmpeg stopped ({e})", self.dst.display()),
        })
    }

    /// All written: the file finished and given its name.
    pub fn close(mut self) -> Result<(), String> {
        let r = match &mut self.sink {
            Sink::Wav(w) => w.sync().map_err(|e| said(&self.part, &e)),
            Sink::Encoder(child) => {
                // (Its input closed: it writes the file's end and leaves.)
                drop(child.stdin.take());
                match child.wait() {
                    Ok(s) if s.success() => Ok(()),
                    Ok(s) => Err(format!("{}: ffmpeg failed ({s})", self.dst.display())),
                    Err(e) => Err(format!("ffmpeg: {e}")),
                }
            }
        };
        let r = r
            .and_then(|()| std::fs::rename(&self.part, &self.dst).map_err(|e| said(&self.dst, &e)));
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
        if let Sink::Encoder(child) = &mut self.sink {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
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
