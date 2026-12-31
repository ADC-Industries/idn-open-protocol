//! Media files read and made in a program of their own, the media worker: a library's
//! facts, thumbnails and preview copies, the sound transcripts are made of, and the desk's
//! MP3, Opus and FLAC exports. FFmpeg runs there and nowhere else: a file that crashes a decoder, or takes all its memory, ends
//! the worker and is a failed file, never the end of the program that asked.
//!
//! This is the asking side; it needs no FFmpeg. The worker's side is
//! `idn_ffmpeg::media::worker` (`main_with`), a call a host puts in an executable of its
//! own; `idn-codec media-worker` is one.
//!
//! # The program
//!
//! Found anew for each job, the first there is of:
//! 1. `IDN_MEDIA_WORKER`, a program started with the one argument `media-worker`
//!    ([`ARGUMENT`]);
//! 2. what this program was given with [`set_program`];
//! 3. `idn-codec` in IDN's programs folder ([`crate::paths::set_programs_dir`]), never on
//!    the `PATH`, with `media-worker`. (A host program that carries IDN's helpers doesn't
//!    carry this one: it gives a worker of its own with 2.)
//!
//! With none, or one that is no media worker, everything here is refused with
//! [`Code::NoMediaWorker`]; nothing is ever done in this process instead.
//!
//! # The worker
//!
//! One process a job, at the lowest priority. Its standard input is the job on one line
//! ([`Job`], JSON), then, for [`Job::Sound`], the sound ([`read_piece`]); it is held open
//! until the worker has ended, and a worker whose input closes gives its job up (this
//! program died). Facts, a thumbnail and what it can make ([`Able`]) come on its standard
//! output; copies and sound go into the file the job names. A file's sound ([`Job::Listen`],
//! [`SoundReader`]) comes on its standard output as it is decoded, no faster than it is
//! taken: a line ([`SoundHead`], or a refusal as [`Refusal::wire`]), then the sound
//! ([`put_piece`]). It ends with 0, with [`FAILED`]
//! and the reason as the last line of its standard error, or with [`NOT_THE_JOB`]. Past
//! its time limit, or once its stop flag is set, it is killed.

use crate::code::{Code, Refusal};
use crate::paths::{self, Helper};
use crate::sync::LockOk as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The argument that makes `idn-codec` (or a program of the same shape) a media worker.
pub const ARGUMENT: &str = "media-worker";
/// The version of the jobs and answers, in the worker's [`Able`].
pub const PROTOCOL: u32 = 2;
/// A worker's exit status when its job failed: why is the last line of its errors.
pub const FAILED: u8 = 3;
/// A worker's exit status when it was given no job it knows.
pub const NOT_THE_JOB: u8 = 2;

/// How often a worker is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(20);
/// How long a worker has to say what it can make.
const ABLE_LIMIT: Duration = Duration::from_secs(15);
/// How long a killed worker is waited for: one its disk holds is left to end by itself.
const KILLED_WAIT: Duration = Duration::from_secs(5);
/// How long the output is still read once the worker has ended.
const DRAIN: Duration = Duration::from_secs(2);
/// The most of a worker's output, and of its errors, taken.
const OUTPUT_MOST: u64 = 4 << 20;
/// The longest job line, and the longest piece of sound, bytes.
const JOB_MOST: u64 = 16 << 20;
/// Samples sent in one piece at most.
const PIECE_MOST: usize = 1 << 18;
/// The longest first line of a file's sound, bytes.
const HEAD_MOST: u64 = 64 << 10;
/// Pieces of a file's sound read ahead of whoever takes it.
const PIECES_AHEAD: usize = 2;
/// How long a file's next sound is waited for when nobody says ([`listen`]): a slow share,
/// a disk spinning up.
const LISTEN_LIMIT: Duration = Duration::from_secs(120);

/// What starts every refusal for want of a worker: what its text's code is known by.
pub(crate) const SAID: &str = "no media worker: ";
/// The refusal of a file without sound: [`Code::Unsupported`], said as text alone too.
pub const NO_SOUND: &str = "the file has no sound";
/// What starts the refusal of a file that is damaged or no media: [`Code::Unsupported`], said
/// as text alone too, with why after it.
pub const UNREADABLE: &str = "the file can't be read";

/// What a sound file is made as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SoundFormat {
    /// MP3 at a constant bit rate; sound above 48 kHz made 48 kHz.
    Mp3 { kbps: u32 },
    /// Opus in Ogg, 48 kHz.
    Opus { kbps: u32 },
    /// FLAC, 24 bits a sample, at the sound's own rate.
    Flac,
}

/// A chapter of a file: from and to, ms, and its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundChapter {
    pub start_ms: i64,
    pub end_ms: i64,
    pub name: String,
}

/// What a sound file says of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundAbout {
    /// Its tags (`title`, `artist`, …).
    pub tags: Vec<(String, String)>,
    /// An MP3's chapters. (Opus and FLAC files have theirs as tags, `CHAPTER001=…`: FFmpeg
    /// writes none into a FLAC file, and rounds an Ogg file's wrongly.)
    pub chapters: Vec<SoundChapter>,
}

/// What is asked of a file's sound: mono, every channel in it, sample 0 at `from_ms` of the
/// file's own time (silence where its sound starts later, as a video's may).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listen {
    pub path: PathBuf,
    /// Which of its sound streams, from 0.
    pub stream: usize,
    /// The part of it wanted, ms from the file's start; `to_ms` `None`: to the sound's end.
    pub from_ms: u64,
    pub to_ms: Option<u64>,
    /// Samples a second, 8000 to 192 000.
    pub rate: u32,
}

impl Listen {
    /// All of the first sound stream of the file at `path`.
    pub fn whole(path: &Path, rate: u32) -> Listen {
        Listen {
            path: path.to_owned(),
            stream: 0,
            from_ms: 0,
            to_ms: None,
            rate,
        }
    }
}

/// What a worker says before a file's sound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundHead {
    /// How long the part asked for is, ms, as far as the file says: for the progress (an
    /// MP3 without an index only guesses).
    pub length_ms: Option<u64>,
}

/// What a worker is started for: one line on its standard input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "job", rename_all = "snake_case")]
pub enum Job {
    /// To say what it can make ([`Able`]).
    Can,
    /// What the file at `path` is (JSON).
    Facts { path: PathBuf },
    /// The picture at `at_ms` in it (JPEG).
    Thumbnail { path: PathBuf, at_ms: u64 },
    /// A preview copy of `from` written into `to`.
    Copy {
        from: PathBuf,
        to: PathBuf,
        height: u32,
        kbps: u32,
        sound_kbps: u32,
    },
    /// The sound that follows, encoded into `to`.
    Sound {
        to: PathBuf,
        format: SoundFormat,
        rate: u32,
        channels: usize,
        about: SoundAbout,
    },
    /// The sound of a file, decoded.
    Listen(Listen),
}

impl Job {
    /// As its line. (A path that isn't text can't be sent.)
    fn line(&self) -> io::Result<Vec<u8>> {
        let mut l = serde_json::to_vec(self).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("the file's name: {e}"))
        })?;
        l.push(b'\n');
        Ok(l)
    }

    /// The job a worker's input starts with.
    pub fn read(input: &mut impl BufRead) -> io::Result<Job> {
        let mut l = Vec::new();
        input.take(JOB_MOST).read_until(b'\n', &mut l)?;
        serde_json::from_slice(&l).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("not a job of mine: {e}"),
            )
        })
    }

    /// The file it writes, if it does.
    pub fn makes(&self) -> Option<&Path> {
        match self {
            Job::Copy { to, .. } | Job::Sound { to, .. } => Some(to),
            _ => None,
        }
    }
}

/// What a worker says it can make: each `None`, or why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Able {
    /// [`PROTOCOL`]: what tells a media worker from any other program.
    pub media_worker: u32,
    /// Preview copies.
    pub copy: Option<String>,
    pub mp3: Option<String>,
    pub opus: Option<String>,
    pub flac: Option<String>,
}

/// `sound` (interleaved floats) as a piece of a worker's input or output, in place of what
/// `into` had: a `u32` of its bytes and the samples, little-endian. A length of 0 is the end.
pub fn put_piece(sound: &[f32], into: &mut Vec<u8>) {
    into.clear();
    into.reserve(4 + 4 * sound.len());
    into.extend_from_slice(&((4 * sound.len()) as u32).to_le_bytes());
    for s in sound {
        into.extend_from_slice(&s.to_le_bytes());
    }
}

/// The next piece of a [`Job::Sound`]'s or a [`Job::Listen`]'s sound into `sound`; `false`: its end. An input
/// that closes before that is an `UnexpectedEof` error.
pub fn read_piece(input: &mut impl Read, sound: &mut Vec<f32>) -> io::Result<bool> {
    sound.clear();
    let mut n = [0u8; 4];
    input.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n);
    if n == 0 {
        return Ok(false);
    }
    if u64::from(n) > JOB_MOST || !n.is_multiple_of(4) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a piece of sound that can't be one",
        ));
    }
    let mut b = vec![0u8; n as usize];
    input.read_exact(&mut b)?;
    sound.extend(b.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
    Ok(true)
}

/// The program given with [`set_program`], and the arguments before its own.
static PROGRAM: OnceLock<(PathBuf, Vec<String>)> = OnceLock::new();

/// The media worker of this program is from now `program before…`: an executable that
/// calls `idn_ffmpeg::media::worker::main_with` with what follows `before` (nothing does).
/// A host whose own executable has the call gives itself, with an argument it knows it by.
/// Once; `false` when one was given already.
///
/// ```no_run
/// let me = std::env::current_exe().unwrap();
/// idn_common::media_worker::set_program(me, vec!["--media-worker".into()]);
/// ```
pub fn set_program(program: PathBuf, before: Vec<String>) -> bool {
    PROGRAM.set((program, before)).is_ok()
}

/// A refusal for want of a worker.
fn no_worker(why: impl std::fmt::Display) -> io::Error {
    Code::NoMediaWorker.io(format!("{SAID}{why}"))
}

/// Whether `e` is a refusal for want of a worker: no fault of the file's.
pub fn is_missing(e: &io::Error) -> bool {
    crate::code::code_of(e) == Code::NoMediaWorker
}

/// The program to start (see the module).
fn program() -> io::Result<Helper> {
    program_from(
        crate::switches::value("IDN_MEDIA_WORKER"),
        PROGRAM.get(),
        paths::find_program(CODEC, false),
        paths::helper(CODEC).env,
    )
}

/// IDN's own program that is a media worker.
const CODEC: &str = "idn-codec";

/// [`program`] with what there is given (the tests'): the switch, the program set, `idn-codec`
/// where it is, and what a helper's environment gets.
fn program_from(
    switch: Option<String>,
    given: Option<&(PathBuf, Vec<String>)>,
    codec: Option<PathBuf>,
    env: Vec<(String, String)>,
) -> io::Result<Helper> {
    let own = || vec![ARGUMENT.to_owned()];
    let (program, before) = match (switch, given, codec) {
        (Some(program), _, _) => (program.into(), own()),
        (None, Some(given), _) => given.clone(),
        (None, None, Some(codec)) => (codec, own()),
        (None, None, None) => {
            let folder =
                paths::programs_dir().map_or(String::new(), |d| format!(" ({})", d.display()));
            return Err(no_worker(format_args!(
                "this program was given none, and `{CODEC}` isn't in IDN's programs folder{folder}"
            )));
        }
    };
    Ok(Helper {
        program,
        before,
        env,
    })
}

/// How a worker ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ended {
    /// Its exit status (`None`: a signal ended it), and that in words.
    code: Option<i32>,
    how: String,
    out: Vec<u8>,
    err: String,
}

impl Ended {
    /// Its last words.
    fn said(&self) -> Option<String> {
        let last = self.err.lines().rev().find(|l| !l.trim().is_empty())?;
        Some(last.trim().chars().take(300).collect())
    }
}

/// What a worker that ended gave: its output, or why there is none.
fn outcome(e: Ended) -> io::Result<Vec<u8>> {
    match e.code {
        Some(0) => Ok(e.out),
        Some(c) if c == i32::from(FAILED) => Err(io::Error::other(
            e.said().unwrap_or_else(|| "it failed".into()),
        )),
        Some(c) if c == i32::from(NOT_THE_JOB) => {
            Err(no_worker(e.said().unwrap_or_else(|| e.how.clone())))
        }
        _ => Err(io::Error::other(format!(
            "the media worker broke on this file ({})",
            e.how
        ))),
    }
}

/// A worker that runs (a stand-in in tests).
trait Run: Send {
    /// How it ended, once it has.
    fn ended(&mut self) -> io::Result<Option<Ended>>;
    /// Killed, and gone when this returns, or left to its disk.
    fn kill(&mut self);
}

/// Waits for `run` to end, `limit` at most and until `stopped`: it is then killed, an error
/// that says which (`TimedOut`, `Interrupted`).
fn wait(run: &mut dyn Run, limit: Duration, stopped: &dyn Fn() -> bool) -> io::Result<Ended> {
    let started = Instant::now();
    loop {
        if let Some(e) = run.ended()? {
            return Ok(e);
        }
        if stopped() {
            run.kill();
            return Err(told_to_stop());
        }
        if started.elapsed() >= limit {
            run.kill();
            return Err(too_long(limit));
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

fn told_to_stop() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "ffmpeg: stopped")
}

fn too_long(limit: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "ffmpeg didn't finish within {} s: stopped",
            limit.as_secs_f32()
        ),
    )
}

/// A worker's process, its output and errors read on threads of their own (a full pipe
/// would stop it). Dropped while it runs, it is killed.
struct Process {
    /// `None`: ended and waited for, or left behind.
    child: Option<Child>,
    /// Its output (`true`) and its errors, each once its pipe has closed.
    read: Receiver<(bool, Vec<u8>)>,
}

/// `p` started for `job`, which it has; with it its input, to be held until it has ended.
/// Its output is kept whole, or, for a file's sound, given to `heard` as it comes.
fn start(
    p: &Helper,
    job: &Job,
    heard: Option<SyncSender<Heard>>,
) -> io::Result<(Process, ChildStdin)> {
    let line = job.line()?;
    let mut c = p.command();
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = crate::supervisor::spawn_owned(&mut c)
        .map_err(|e| no_worker(format_args!("{} didn't start: {e}", p.program.display())))?;
    let (tell, read) = channel();
    let taken = |pipe: Option<Box<dyn Read + Send>>, out: bool| {
        let tell = tell.clone();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe.take(OUTPUT_MOST).read_to_end(&mut b);
            }
            let _ = tell.send((out, b));
        });
    };
    match (child.stdout.take(), heard) {
        (Some(out), Some(heard)) => {
            std::thread::spawn(move || hear(out, &heard));
        }
        (out, _) => taken(out.map(|r| Box::new(r) as Box<dyn Read + Send>), true),
    }
    let err = child.stderr.take();
    taken(err.map(|r| Box::new(r) as Box<dyn Read + Send>), false);
    let input = child.stdin.take();
    let process = Process {
        child: Some(child),
        read,
    };
    let mut input = input.ok_or_else(|| io::Error::other("the media worker has no input"))?;
    // (One that ended already doesn't take it: how it ended says why.)
    let _ = input.write_all(&line).and_then(|()| input.flush());
    Ok((process, input))
}

impl Run for Process {
    fn ended(&mut self) -> io::Result<Option<Ended>> {
        let Some(child) = &mut self.child else {
            return Err(io::Error::other("the media worker was left behind"));
        };
        let Some(status) = child.try_wait()? else {
            return Ok(None);
        };
        self.child = None;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let until = Instant::now() + DRAIN;
        for _ in 0..2 {
            let left = until.saturating_duration_since(Instant::now());
            match self.read.recv_timeout(left) {
                Ok((true, b)) => out = b,
                Ok((false, b)) => err = b,
                Err(_) => break,
            }
        }
        Ok(Some(Ended {
            code: status.code(),
            how: status.to_string(),
            out,
            err: String::from_utf8_lossy(&err).into_owned(),
        }))
    }

    fn kill(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.kill();
        let until = Instant::now() + KILLED_WAIT;
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= until {
                // (Held by a disk that doesn't answer: waited for apart.)
                std::thread::spawn(move || child.wait());
                return;
            }
            std::thread::sleep(LOOK_EVERY);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `job` done by the program `p`, however it ended.
fn run(p: &Helper, job: &Job, limit: Duration, stop: &AtomicBool) -> io::Result<Ended> {
    if stop.load(Ordering::Relaxed) {
        return Err(told_to_stop());
    }
    let (mut process, input) = start(p, job, None)?;
    let r = wait(&mut process, limit, &|| stop.load(Ordering::Relaxed));
    // (Its input closed sooner would have ended it.)
    drop(input);
    r
}

/// What a program that was asked [`Job::Can`] says it can make; an error when it is no media
/// worker.
fn able_of(program: &Path, r: io::Result<Ended>) -> io::Result<Able> {
    let not = |why: String| no_worker(format_args!("{} isn't one: {why}", program.display()));
    let e = r.map_err(|e| {
        if is_missing(&e) {
            e
        } else {
            not(e.to_string())
        }
    })?;
    if e.code != Some(0) {
        return Err(not(e.said().unwrap_or_else(|| e.how.clone())));
    }
    match serde_json::from_slice::<Able>(&e.out) {
        Ok(a) if a.media_worker == PROTOCOL => Ok(a),
        Ok(a) => Err(not(format!(
            "it is version {}, this program needs {PROTOCOL}",
            a.media_worker
        ))),
        Err(_) => Err(not("it doesn't answer as one".into())),
    }
}

/// The program to start, and what it can make: asked once a program (one that couldn't say
/// is asked again).
fn able() -> io::Result<(Helper, Able)> {
    static KNOWN: Mutex<Option<(Helper, Able)>> = Mutex::new(None);
    let p = program()?;
    if let Some(known) = KNOWN.lock_ok().as_ref().filter(|(k, _)| *k == p) {
        return Ok(known.clone());
    }
    let never = AtomicBool::new(false);
    let a = able_of(&p.program, run(&p, &Job::Can, ABLE_LIMIT, &never))?;
    *KNOWN.lock_ok() = Some((p.clone(), a.clone()));
    Ok((p, a))
}

/// `job` done by a worker: its output.
fn done(job: &Job, limit: Duration, stop: &AtomicBool) -> io::Result<Vec<u8>> {
    let (p, _) = able()?;
    outcome(run(&p, job, limit, stop)?)
}

/// Whether there is a media worker: it can read files. Why not.
pub fn ready() -> Result<(), String> {
    able().map(|_| ()).map_err(|e| e.to_string())
}

/// What the file at `path` is: `{"duration", "width", "height", "codec", "picture",
/// "alpha", "audio_tracks", "sound_tracks"}`, each `null` where it doesn't say. `picture`: it
/// has a video or a picture (a sound file's cover, whose size is not the item's).
/// `audio_tracks`: how many sound streams [`Listen::stream`] counts; `sound_tracks`: each one's
/// `{"language", "title"}`, `null` when the file says neither of any.
pub fn facts(path: &Path, limit: Duration, stop: &AtomicBool) -> io::Result<Value> {
    let path = path.to_owned();
    let out = done(&Job::Facts { path }, limit, stop)?;
    serde_json::from_slice(&out)
        .map_err(|_| io::Error::other("the media worker's answer can't be read"))
}

/// The picture showing at `at` in the video at `path` (past its end, the last), or the
/// picture it is, or a sound file's cover: a JPEG 320 pixels wide, upright, its shape kept.
pub fn thumbnail(
    path: &Path,
    at: Duration,
    limit: Duration,
    stop: &AtomicBool,
) -> io::Result<Vec<u8>> {
    let job = Job::Thumbnail {
        path: path.to_owned(),
        at_ms: u64::try_from(at.as_millis()).unwrap_or(u64::MAX),
    };
    done(&job, limit, stop)
}

/// Whether preview copies can be made ([`copy`]): there is a worker, and its FFmpeg has an
/// H.264 encoder that runs on the CPU. Why not.
pub fn can_copy() -> Result<(), String> {
    let (_, a) = able().map_err(|e| e.to_string())?;
    a.copy.map_or(Ok(()), Err)
}

/// A preview copy of the video at `from` written into `to` (an MP4): H.264 at most `height`
/// lines, about `kbps`, a keyframe every second, its first sound track as stereo AAC of
/// `sound_kbps`. What is left at `to` when it isn't made is the caller's to remove.
pub fn copy(
    from: &Path,
    to: &Path,
    height: u32,
    kbps: u32,
    sound_kbps: u32,
    limit: Duration,
    stop: &AtomicBool,
) -> io::Result<()> {
    let job = Job::Copy {
        from: from.to_owned(),
        to: to.to_owned(),
        height,
        kbps,
        sound_kbps,
    };
    done(&job, limit, stop).map(|_| ())
}

/// Whether sound files of `format` can be made ([`SoundWriter`]): there is a worker, and its
/// FFmpeg has the encoder. Why not.
pub fn can_make(format: SoundFormat) -> Result<(), String> {
    let (_, a) = able().map_err(|e| e.to_string())?;
    let why = match format {
        SoundFormat::Mp3 { .. } => a.mp3,
        SoundFormat::Opus { .. } => a.opus,
        SoundFormat::Flac => a.flac,
    };
    why.map_or(Ok(()), Err)
}

/// A sound file written by a worker of its own: interleaved float samples in
/// ([`write`](Self::write)), and the file made whole at the end ([`finish`](Self::finish)).
/// Once its stop flag is set the worker is killed, a write that waits for it too. Dropped
/// before the end, the worker is ended and the file left as far as it came: the caller's to
/// remove.
pub struct SoundWriter {
    /// `None`: closed.
    input: Option<Box<dyn Write + Send>>,
    /// How the worker ended, from the thread that watches it.
    done: Receiver<io::Result<Ended>>,
    /// Tells that thread to kill it.
    give_up: Arc<AtomicBool>,
    /// Samples a piece: whole frames.
    most: usize,
    buf: Vec<u8>,
}

impl SoundWriter {
    /// A file at `to` (one there is replaced) for sound of `channels` at `rate`.
    pub fn create(
        to: &Path,
        format: SoundFormat,
        rate: u32,
        channels: usize,
        about: &SoundAbout,
        stop: Arc<AtomicBool>,
    ) -> io::Result<SoundWriter> {
        let (p, _) = able()?;
        let channels = channels.max(1);
        let job = Job::Sound {
            to: to.to_owned(),
            format,
            rate,
            channels,
            about: about.clone(),
        };
        let (process, input) = start(&p, &job, None)?;
        SoundWriter::over(Box::new(process), Box::new(input), channels, stop)
    }

    /// Over a worker that runs, and its input.
    fn over(
        mut run: Box<dyn Run>,
        input: Box<dyn Write + Send>,
        channels: usize,
        stop: Arc<AtomicBool>,
    ) -> io::Result<SoundWriter> {
        let give_up = Arc::new(AtomicBool::new(false));
        let (tell, done) = channel();
        let given_up = give_up.clone();
        std::thread::Builder::new()
            .name("idn-media-worker".into())
            .spawn(move || {
                let over = || given_up.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed);
                let _ = tell.send(wait(&mut *run, Duration::MAX, &over));
            })?;
        Ok(SoundWriter {
            input: Some(input),
            done,
            give_up,
            most: (PIECE_MOST / channels).max(1) * channels,
            buf: Vec::new(),
        })
    }

    /// Whole frames of interleaved sound appended. Waits while the worker is behind.
    pub fn write(&mut self, sound: &[f32]) -> io::Result<()> {
        for piece in sound.chunks(self.most) {
            put_piece(piece, &mut self.buf);
            self.send()?;
        }
        Ok(())
    }

    /// The end: the file made whole and closed by the worker, waited for `limit` at most.
    pub fn finish(mut self, limit: Duration) -> io::Result<()> {
        put_piece(&[], &mut self.buf);
        self.send()?;
        match self.done.recv_timeout(limit) {
            Ok(r) => outcome(r?).map(|_| ()),
            Err(_) => {
                self.end();
                Err(too_long(limit))
            }
        }
    }

    /// What is in `buf` given to the worker.
    fn send(&mut self) -> io::Result<()> {
        let sent = match &mut self.input {
            Some(input) => input.write_all(&self.buf).and_then(|()| input.flush()),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        // (It takes no more: it has ended, and how says why.)
        sent.map_err(|_| self.why())
    }

    /// Why it ended before the sound did.
    fn why(&mut self) -> io::Error {
        let early = || io::Error::other("the media worker ended before the sound did");
        self.input = None;
        match self.done.recv_timeout(KILLED_WAIT) {
            Ok(r) => r.and_then(outcome).err().unwrap_or_else(early),
            Err(_) => early(),
        }
    }

    /// Ended when this returns, or left behind.
    fn end(&mut self) {
        self.give_up.store(true, Ordering::Relaxed);
        self.input = None;
        let _ = self.done.recv_timeout(KILLED_WAIT + LOOK_EVERY);
    }
}

impl Drop for SoundWriter {
    fn drop(&mut self) {
        self.end();
    }
}

/// What comes on a worker's output for [`Job::Listen`].
enum Heard {
    /// Its first line.
    Head(Vec<u8>),
    Sound(Vec<f32>),
    /// The sound's end. (An output that closes without it: the worker failed.)
    End,
}

/// A worker's `out` told to `tell` until its end, or until nobody takes it.
fn hear(out: ChildStdout, tell: &SyncSender<Heard>) {
    let mut out = BufReader::new(out);
    let mut head = Vec::new();
    if out
        .by_ref()
        .take(HEAD_MOST)
        .read_until(b'\n', &mut head)
        .is_err()
        || !head.ends_with(b"\n")
        || tell.send(Heard::Head(head)).is_err()
    {
        return;
    }
    loop {
        let mut sound = Vec::new();
        match read_piece(&mut out, &mut sound) {
            Ok(true) => {
                if tell.send(Heard::Sound(sound)).is_err() {
                    return;
                }
            }
            Ok(false) => {
                let _ = tell.send(Heard::End);
                return;
            }
            Err(_) => return,
        }
    }
}

/// A file's sound ([`Listen`]) decoded by a worker of its own and read as it comes, a second
/// or two ahead: never the whole of it in memory. Dropped, or once its stop flag is set, the
/// worker is killed.
pub struct SoundReader {
    run: Box<dyn Run>,
    /// Held open: a worker whose input closes gives up. (Dropped after `run` was killed.)
    _input: Box<dyn Write + Send>,
    heard: Receiver<Heard>,
    head: SoundHead,
    rate: u32,
    limit: Duration,
    stop: Arc<AtomicBool>,
    /// The piece being taken, and how much of it was.
    piece: Vec<f32>,
    at: usize,
    ended: bool,
}

impl SoundReader {
    /// The sound `what` asks for, opened: refused with [`Code::NoMediaWorker`] without a
    /// worker, [`Code::Unsupported`] for a file it can't read or one without sound
    /// ([`NO_SOUND`]), [`Code::BadRequest`] for a stream the file hasn't. `limit`: how long
    /// the file's opening, and each next piece of its sound, may take.
    pub fn open(what: &Listen, limit: Duration, stop: Arc<AtomicBool>) -> io::Result<SoundReader> {
        if stop.load(Ordering::Relaxed) {
            return Err(told_to_stop());
        }
        let (p, _) = able()?;
        let (tell, heard) = sync_channel(PIECES_AHEAD);
        let (process, input) = start(&p, &Job::Listen(what.clone()), Some(tell))?;
        let (run, input) = (Box::new(process), Box::new(input));
        SoundReader::over(run, input, heard, what.rate, limit, stop)
    }

    /// Over a worker that runs, its input and what comes from it.
    fn over(
        run: Box<dyn Run>,
        input: Box<dyn Write + Send>,
        heard: Receiver<Heard>,
        rate: u32,
        limit: Duration,
        stop: Arc<AtomicBool>,
    ) -> io::Result<SoundReader> {
        let mut r = SoundReader {
            run,
            _input: input,
            heard,
            head: SoundHead { length_ms: None },
            rate,
            limit,
            stop,
            piece: Vec::new(),
            at: 0,
            ended: false,
        };
        let Heard::Head(line) = r.next()? else {
            return Err(unread());
        };
        let v: Value = serde_json::from_slice(&line).map_err(|_| unread())?;
        if v["error"].is_string() {
            return Err(Refusal::read(&line, Code::Failed).into());
        }
        r.head = serde_json::from_value(v).map_err(|_| unread())?;
        Ok(r)
    }

    /// Samples a second.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// How long it is, ms, as far as the file says.
    pub fn length_ms(&self) -> Option<u64> {
        self.head.length_ms
    }

    /// The next samples into `out`: how many, fewer than asked only at the sound's end.
    pub fn read(&mut self, out: &mut [f32]) -> io::Result<usize> {
        let mut n = 0;
        while n < out.len() && !self.ended {
            if self.at == self.piece.len() {
                match self.next()? {
                    Heard::Sound(s) => (self.piece, self.at) = (s, 0),
                    Heard::End => self.ended = true,
                    Heard::Head(_) => return Err(unread()),
                }
                continue;
            }
            let k = (out.len() - n).min(self.piece.len() - self.at);
            out[n..n + k].copy_from_slice(&self.piece[self.at..self.at + k]);
            self.at += k;
            n += k;
        }
        Ok(n)
    }

    /// What comes next from the worker; why nothing does, else.
    fn next(&mut self) -> io::Result<Heard> {
        let since = Instant::now();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                self.run.kill();
                return Err(told_to_stop());
            }
            match self.heard.recv_timeout(LOOK_EVERY) {
                Ok(h) => return Ok(h),
                Err(RecvTimeoutError::Timeout) => {}
                // (It closed its output before the end: how it ended says why.)
                Err(RecvTimeoutError::Disconnected) => {
                    let e = wait(&mut *self.run, KILLED_WAIT, &|| false)?;
                    let early = || io::Error::other("the media worker ended before the sound did");
                    return Err(outcome(e).err().unwrap_or_else(early));
                }
            }
            if since.elapsed() >= self.limit {
                self.run.kill();
                return Err(too_long(self.limit));
            }
        }
    }
}

impl Drop for SoundReader {
    fn drop(&mut self) {
        self.run.kill();
    }
}

fn unread() -> io::Error {
    io::Error::other("the media worker's answer can't be read")
}

/// Mono samples read a stretch at a time: how many were put into the slice, fewer than it
/// holds only at their end.
pub type Samples = Box<dyn FnMut(&mut [f32]) -> io::Result<usize>>;

/// All of sound stream `stream` (from 0) of the file at `path`, mono at `rate`, from the
/// file's start ([`SoundReader`]).
pub fn listen(path: &Path, stream: usize, rate: u32) -> io::Result<Samples> {
    let never = Arc::new(AtomicBool::new(false));
    let what = Listen {
        stream,
        ..Listen::whole(path, rate)
    };
    let mut r = SoundReader::open(&what, LISTEN_LIMIT, never)?;
    Ok(Box::new(move |out: &mut [f32]| r.read(out)))
}

#[cfg(test)]
mod tests;
