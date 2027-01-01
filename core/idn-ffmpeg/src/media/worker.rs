//! The media worker: one job of a media file done in a process of its own, for a host that
//! never runs FFmpeg in its own ([`main_with`]). The asking side ([`facts`], [`thumbnail`],
//! [`copy`], [`SoundReader`], [`SoundWriter`], and [`set_program`], which names the program
//! that has this call) needs no FFmpeg and is `idn_common::media_worker`; it is here too, for
//! a host that links this crate anyway.
//!
//! ```no_run
//! use idn_ffmpeg::media::worker;
//! use std::process::ExitCode;
//!
//! fn main() -> ExitCode {
//!     // The worker first, before any thread is started.
//!     let mut args = std::env::args().skip(1);
//!     if args.next().as_deref() == Some("--media-worker") {
//!         return worker::main_with(args);
//!     }
//!     let me = std::env::current_exe().unwrap();
//!     worker::set_program(me, vec!["--media-worker".into()]);
//!     // … the host itself.
//!     ExitCode::SUCCESS
//! }
//! ```

pub use idn_common::media_worker::{
    ARGUMENT, Able, Listen, NO_SOUND, SoundReader, SoundWriter, can_copy, can_make, copy, facts,
    is_missing, listen, ready, set_program, thumbnail,
};

use super::convert::PreviewCopy;
use super::hear::Hearing;
use super::library::{copy_now, facts_now, thumbnail_now};
use super::sound::{SoundWriter as Encoder, can_make_sound};
use super::*;
use idn_common::code::code_of;
use idn_common::media_worker::{
    FAILED, Job, NOT_THE_JOB, PROTOCOL, SoundHead, put_piece, read_piece,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::ExitCode;
use std::sync::Arc;

/// The most FFmpeg may take in one block of memory here for a file of anyone's: a picture
/// of 8K at 16 bits needs half of it.
const BLOCK_MOST: usize = 512 << 20;
/// The exit status of a worker whose input closed.
const INPUT_CLOSED: i32 = 4;
/// How long the end of a sound file may take: whoever waits for it has a shorter limit.
const END_WAIT: Duration = Duration::from_secs(7 * 24 * 3600);

/// The media worker's whole program, `args` without the program's name (none, or
/// [`ARGUMENT`]), for a host program that carries it in its own executable: the job on
/// standard input done, its answer on standard output or in the file it names, a failure
/// as the exit status with one line of why on standard error (`idn_common::media_worker`
/// has the whole of it). Run it in a process of its own, started for it, first of all in
/// its `main`: it takes the process's lowest priority, limits what FFmpeg may allocate,
/// and ends the process when its standard input closes (whoever asked has died). Never
/// call it inside the host's process.
pub fn main_with(args: impl IntoIterator<Item = String>) -> ExitCode {
    let args: Vec<String> = args.into_iter().collect();
    if !args.is_empty() && args != [ARGUMENT] {
        eprintln!("the media worker takes no arguments");
        return ExitCode::from(NOT_THE_JOB);
    }
    idn_common::rt::background_this_process();
    let mut input = BufReader::new(std::io::stdin());
    let job = match Job::read(&mut input) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(NOT_THE_JOB);
        }
    };
    ffi::quiet();
    if !matches!(job, Job::Sound { .. }) {
        // SAFETY: a plain setting of this process.
        unsafe { ff::av_max_alloc(BLOCK_MOST) };
    }
    let made = job.makes().map(Path::to_owned);
    let gone = move || {
        if let Some(part) = made {
            let _ = std::fs::remove_file(part);
        }
        idn_common::log::exit(INPUT_CLOSED);
    };
    match serve(job, input, &mut std::io::stdout(), gone) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}", e.to_string().replace(['\r', '\n'], " "));
            ExitCode::from(FAILED)
        }
    }
}

/// [`main_with`] with this process's own arguments: the `main` of a program that is
/// nothing else. Only in a process of its own, as for [`main_with`].
pub fn main() -> ExitCode {
    main_with(std::env::args().skip(1))
}

/// `job` done, its sound read from `input` if it has any, its answer written to `out`.
/// `gone` is called if `input` closes before it is done.
fn serve(
    job: Job,
    mut input: impl BufRead + Send + 'static,
    out: &mut dyn Write,
    gone: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    // (Nothing sets it: whoever wants the job stopped ends the process.)
    let never = Arc::new(AtomicBool::new(false));
    if let Job::Sound {
        to,
        format,
        rate,
        channels,
        about,
    } = &job
    {
        let mut w = Encoder::create(to, *format, *rate, *channels, about, never)?;
        let mut sound = Vec::new();
        loop {
            match read_piece(&mut input, &mut sound) {
                Ok(true) => w.write(&sound)?,
                Ok(false) => break,
                Err(e) => {
                    drop(w);
                    if e.kind() == io::ErrorKind::UnexpectedEof {
                        gone();
                    }
                    return Err(e);
                }
            }
        }
        when_closed(input, gone)?;
        return w.finish(END_WAIT);
    }
    when_closed(input, gone)?;
    if let Job::Listen(what) = &job {
        return hear(what, never, out);
    }
    out.write_all(&answer(&job, never)?)?;
    out.flush()
}

/// The sound `what` asks for on `out`, a second at a time: what it is, or why there is none,
/// on the first line. (Whoever takes it sets the pace: a full pipe holds this back.)
fn hear(what: &Listen, never: Arc<AtomicBool>, out: &mut dyn Write) -> io::Result<()> {
    let mut sound = match Hearing::open(what, never) {
        Ok(s) => s,
        Err(e) => {
            put_line(code_of(&e).why(&e).wire(), out)?;
            return Err(e);
        }
    };
    let head = SoundHead {
        length_ms: sound.length_ms,
    };
    put_line(serde_json::to_vec(&head)?, out)?;
    let mut second = vec![0f32; what.rate as usize];
    let mut piece = Vec::new();
    loop {
        let n = sound.read(&mut second)?;
        if n > 0 {
            put_piece(&second[..n], &mut piece);
            out.write_all(&piece)?;
            out.flush()?;
        }
        if n < second.len() {
            break;
        }
    }
    put_piece(&[], &mut piece);
    out.write_all(&piece)?;
    out.flush()
}

fn put_line(mut line: Vec<u8>, out: &mut dyn Write) -> io::Result<()> {
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()
}

/// `gone` called once `input` closes, from a thread of its own; what still comes is let go.
fn when_closed(
    mut input: impl Read + Send + 'static,
    gone: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("idn-media-input".into())
        .spawn(move || {
            let _ = io::copy(&mut input, &mut io::sink());
            gone();
        })?;
    Ok(())
}

/// What `job` (any but sound) answers, done on this thread.
fn answer(job: &Job, never: Arc<AtomicBool>) -> io::Result<Vec<u8>> {
    match job {
        Job::Can => {
            let why = |format| can_make_sound(format).err();
            let able = Able {
                media_worker: PROTOCOL,
                copy: super::library::can_copy().err(),
                mp3: why(SoundFormat::Mp3 { kbps: 192 }),
                opus: why(SoundFormat::Opus { kbps: 128 }),
                flac: why(SoundFormat::Flac),
            };
            Ok(serde_json::to_vec(&able)?)
        }
        Job::Facts { path } => Ok(serde_json::to_vec(&facts_now(path, never)?)?),
        Job::Thumbnail { path, at_ms } => thumbnail_now(path, Duration::from_millis(*at_ms), never),
        Job::Copy {
            from,
            to,
            height,
            kbps,
            sound_kbps,
        } => {
            let make = PreviewCopy {
                height: *height,
                kbps: *kbps,
                sound_kbps: *sound_kbps,
                stop: never,
            };
            copy_now(from, to, &make).map(|()| Vec::new())
        }
        Job::Sound { .. } | Job::Listen(_) => {
            Err(io::Error::other("sound isn't answered in one piece"))
        }
    }
}

#[cfg(test)]
mod tests;
