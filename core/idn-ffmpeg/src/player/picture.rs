//! A picture file read in a process of its own (`idn-codec picture`): one that ends the
//! process it is decoded in ends that one alone.
//!
//! The program is told what to read on its standard input, one line of JSON
//! ([`PictureAsk`]), which is held open until it is done: closed, it ends. On its standard
//! output it says that it runs, before it looks at the file; that a file of this machine is
//! read, before it decodes it (a disk or a share that is slow is told from a file that is
//! never done), and so when it decodes for long whatever it was read from; then why it can't
//! read it, or its size and the picture itself, uncompressed.
//! Each of its lines is JSON after a mark.
//!
//! The path goes only to the program, never on its command line nor back: an address can
//! hold a password.

use super::convert::{first_picture, still_planar, still_rgba_of};
use super::remote::{cut, hide_paths};
use super::*;
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::process::ExitCode;
use std::sync::atomic::AtomicU32;

/// What makes `idn-codec` read one picture: its first argument.
pub const PICTURE: &str = "picture";

/// What starts each line it says.
const MARK: &str = "picture ";
/// The longest line it takes or says, in bytes.
const LINE_MOST: u64 = 16 << 10;
/// The longest side of a picture, in pixels.
const SIDE_MOST: usize = 65_535;
/// The least FFmpeg may take in one block of memory, in bytes.
const BLOCK_LEAST: u64 = 512 << 20;
/// How often it may say that it reads or decodes now.
const STAGES_MOST: usize = 1 << 10;
/// How often it is looked whether it reads or decodes, and how many times one after the
/// other it must have been found doing so to be said.
const LOOK_EVERY: Duration = Duration::from_millis(500);
const LOOKS: u32 = 2;
/// Its exit status when it wasn't told what to read, and when its input closed.
const NOT_ASKED: u8 = 2;
const INPUT_CLOSED: i32 = 4;

/// How a picture is given back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureForm {
    /// As [`still`] gives it: Y, Cb, Cr (4:2:2) and its alpha if it has one.
    Planes,
    /// As [`still_rgba`] gives it, in one plane.
    Rgba,
}

/// The largest picture file that is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureLimits {
    /// Pixels: width times height.
    pub pixels: u64,
    /// Bytes of the file (one at an address: not looked at).
    pub bytes: u64,
}

impl PictureLimits {
    /// Refuses a picture of `width` by `height` that is larger, or none.
    fn size(&self, width: usize, height: usize) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err("a picture without a size".into());
        }
        let pixels = (width as u64).saturating_mul(height as u64);
        if pixels > self.pixels || width > SIDE_MOST || height > SIDE_MOST {
            return Err(format!(
                "{width}x{height} is too large a picture: at most {} million pixels",
                self.pixels / 1_000_000
            ));
        }
        Ok(())
    }

    /// Refuses the file `path` of this machine if it is larger, or no file.
    pub(super) fn file(&self, path: &str) -> io::Result<()> {
        let about = std::fs::metadata(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
        self.about(path, &about)
    }

    /// As [`file`](Self::file), of what is known of it already.
    fn about(&self, path: &str, about: &std::fs::Metadata) -> io::Result<()> {
        if !about.is_file() {
            return Err(io::Error::other(format!("{path}: not a file")));
        }
        if about.len() > self.bytes {
            return Err(io::Error::other(format!(
                "{path}: {} MB is too large a picture file: at most {} MB",
                about.len() >> 20,
                self.bytes >> 20
            )));
        }
        Ok(())
    }

    /// As [`size`](Self::size), of the picture in the file `shown`.
    pub(super) fn picture(&self, shown: &str, width: usize, height: usize) -> io::Result<()> {
        let of = |e| io::Error::other(format!("{shown}: {e}"));
        self.size(width, height).map_err(of)
    }
}

/// The picture asked for.
#[derive(Clone, PartialEq, Eq)]
pub struct PictureAsk {
    /// A file or an address.
    pub path: String,
    pub form: PictureForm,
    pub limits: PictureLimits,
}

impl PictureAsk {
    /// As a line, without its end.
    pub fn line(&self) -> String {
        let form = match self.form {
            PictureForm::Planes => "planes",
            PictureForm::Rgba => "rgba",
        };
        json!({
            "path": self.path, "form": form,
            "pixels": self.limits.pixels, "bytes": self.limits.bytes,
        })
        .to_string()
    }

    /// What `line` asks for; `None`: nothing.
    pub fn from_line(line: &str) -> Option<PictureAsk> {
        let v: Value = serde_json::from_str(line).ok()?;
        Some(PictureAsk {
            path: v["path"].as_str()?.to_owned(),
            form: match v["form"].as_str()? {
                "planes" => PictureForm::Planes,
                "rgba" => PictureForm::Rgba,
                _ => return None,
            },
            limits: PictureLimits {
                pixels: v["pixels"].as_u64()?,
                bytes: v["bytes"].as_u64()?,
            },
        })
    }

    /// The bytes of each plane of a picture of `width` by `height`.
    fn planes(&self, width: usize, height: usize, alpha: bool) -> Vec<usize> {
        let all = width * height;
        match self.form {
            PictureForm::Rgba => vec![4 * all],
            PictureForm::Planes => {
                let colour = width.div_ceil(2) * height;
                let mut planes = vec![all, colour, colour];
                planes.extend(alpha.then_some(all));
                planes
            }
        }
    }
}

/// A picture read.
#[derive(Clone, PartialEq, Eq)]
pub struct ReadPicture {
    pub width: usize,
    pub height: usize,
    /// As its [`PictureForm`] has them, row by row without padding.
    pub planes: Vec<Vec<u8>>,
}

/// Reads the picture `ask` names, in this process, within its limits.
pub fn read_picture(ask: &PictureAsk) -> io::Result<ReadPicture> {
    read_held(ask, None)
}

/// As [`read_picture`], the file's bytes taken from `held` if they were read before.
fn read_held(ask: &PictureAsk, held: Option<&str>) -> io::Result<ReadPicture> {
    let limits = Some(ask.limits);
    match ask.form {
        PictureForm::Planes => {
            let p = first_picture(&ask.path, held, limits, still_planar)?;
            // (Nobody else holds them: moved, not copied.)
            let planes = Arc::unwrap_or_clone(p.planes);
            Ok(ReadPicture {
                width: p.width,
                height: p.height,
                planes: planes.into_iter().map(|p| p.data).collect(),
            })
        }
        PictureForm::Rgba => {
            let (width, height, rgba) = first_picture(&ask.path, held, limits, still_rgba_of)?;
            Ok(ReadPicture {
                width,
                height,
                planes: vec![rgba],
            })
        }
    }
}

/// As [`read_picture`], decoded from `held` first. Where that fails the file itself is read:
/// what is in memory has no name, and some formats are told by the name's ending alone.
/// `again` is called before that: its disk or share is waited for once more.
fn read_held_or_file(
    ask: &PictureAsk,
    held: Option<&str>,
    again: impl FnOnce(),
) -> io::Result<ReadPicture> {
    match read_held(ask, held) {
        Err(_) if held.is_some() => {
            again();
            read_picture(ask)
        }
        r => r,
    }
}

/// What came of asking the program.
pub enum PictureAnswer {
    Picture(ReadPicture),
    /// It can't read the file, and why (the path in it as [`hide_paths`] leaves it, its
    /// number 0).
    Refused(String),
    /// It ended before it was done, or what it said is none of its answers: why.
    Broken(String),
}

/// How far the program is, as it said.
#[derive(Debug, Default)]
pub struct PictureStage {
    /// It runs.
    pub here: AtomicBool,
    /// What is needed of the file was read: what takes long now is decoding it. (Not while it
    /// is read again, from its disk, share or server.)
    pub decodes: AtomicBool,
    /// How often that began.
    pub begun: AtomicU32,
}

impl PictureStage {
    /// It decodes from here on, or (`false`) it reads again.
    fn set(&self, decodes: bool) {
        if self.decodes.swap(decodes, Ordering::AcqRel) != decodes && decodes {
            self.begun.fetch_add(1, Ordering::Release);
        }
    }
}

/// Takes the program's answer to `ask` from its standard output; `stage` follows what it says
/// of itself. Never takes more memory than a picture within the limits needs.
pub fn picture_answer(
    from: &mut impl BufRead,
    ask: &PictureAsk,
    stage: &PictureStage,
) -> PictureAnswer {
    take_answer(from, ask, stage).unwrap_or_else(PictureAnswer::Broken)
}

fn take_answer(
    from: &mut impl BufRead,
    ask: &PictureAsk,
    stage: &PictureStage,
) -> Result<PictureAnswer, String> {
    if said(from)?["is"] != "here" {
        return Err("it doesn't say that it runs".into());
    }
    stage.here.store(true, Ordering::Release);
    let mut v = said(from)?;
    for _ in 0..STAGES_MOST {
        match v["is"].as_str() {
            Some("read") => stage.set(true),
            Some("again") => stage.set(false),
            _ => break,
        }
        v = said(from)?;
    }
    if v["is"] == "refused" {
        let why = v["error"].as_str().unwrap_or("no reason given");
        return Ok(PictureAnswer::Refused(cut(why)));
    }
    let side = |k: &str| v[k].as_u64().and_then(|n| usize::try_from(n).ok());
    let (Some(width), Some(height), Some(alpha), true) = (
        side("width"),
        side("height"),
        v["alpha"].as_bool(),
        v["is"] == "picture",
    ) else {
        return Err("it answers nonsense".into());
    };
    // (Before any memory is taken for it.)
    ask.limits.size(width, height)?;
    let mut planes = Vec::new();
    for bytes in ask.planes(width, height, alpha) {
        let mut plane = Vec::new();
        if plane.try_reserve_exact(bytes).is_err() {
            return Ok(PictureAnswer::Refused("no memory for the picture".into()));
        }
        let got = from.by_ref().take(bytes as u64).read_to_end(&mut plane);
        got.map_err(|e| format!("its picture: {e}"))?;
        if plane.len() != bytes {
            return Err("it ended before the picture was whole".into());
        }
        planes.push(plane);
    }
    Ok(PictureAnswer::Picture(ReadPicture {
        width,
        height,
        planes,
    }))
}

/// The next line the program says.
fn said(from: &mut impl BufRead) -> Result<Value, String> {
    let mut line = Vec::new();
    let got = from.by_ref().take(LINE_MOST).read_until(b'\n', &mut line);
    got.map_err(|e| format!("its answer: {e}"))?;
    if line.is_empty() {
        return Err("it ended without an answer".into());
    }
    let line = String::from_utf8_lossy(&line);
    let json = line.strip_prefix(MARK);
    json.and_then(|l| serde_json::from_str(l).ok())
        .ok_or_else(|| "it answers nonsense".to_owned())
}

fn say(out: &mut impl Write, what: Value) -> io::Result<()> {
    writeln!(out, "{MARK}{what}")?;
    out.flush()
}

/// Says what came of `ask`.
fn answer(out: &mut impl Write, ask: &PictureAsk, read: io::Result<ReadPicture>) -> io::Result<()> {
    let p = match read {
        Ok(p) => p,
        Err(e) => {
            let e = hide_paths(&e.to_string(), &[(0, ask.path.clone())]);
            return say(out, json!({"is": "refused", "error": cut(&e)}));
        }
    };
    let alpha = ask.form == PictureForm::Planes && p.planes.len() == 4;
    let sizes: Vec<usize> = p.planes.iter().map(Vec::len).collect();
    if sizes != ask.planes(p.width, p.height, alpha) {
        return say(out, json!({"is": "refused", "error": "an odd picture"}));
    }
    say(
        out,
        json!({"is": "picture", "width": p.width, "height": p.height, "alpha": alpha}),
    )?;
    for plane in &p.planes {
        out.write_all(plane)?;
    }
    out.flush()
}

/// What the program says of itself, before its answer: each stage once as it begins.
struct Says<W> {
    out: W,
    decodes: bool,
    /// The answer has begun: nothing may come between.
    answers: bool,
}

impl<W: Write> Says<W> {
    fn new(out: W) -> Self {
        Says {
            out,
            decodes: false,
            answers: false,
        }
    }

    /// It decodes from here on, or (`false`) it reads again.
    fn stage(&mut self, decodes: bool) -> io::Result<()> {
        if self.answers || self.decodes == decodes {
            return Ok(());
        }
        self.decodes = decodes;
        let is = if decodes { "read" } else { "again" };
        say(&mut self.out, json!({"is": is}))
    }

    /// Where the answer goes: no stage is said from here on.
    fn answers(&mut self) -> &mut W {
        self.answers = true;
        &mut self.out
    }
}

/// Tells from looks at the thread that reads and decodes ([`Watch`]) which of the two it does.
/// One that computes all the time, or reads nothing and gets no further, decodes: opening an
/// address decodes its picture too, and a server that is slow leaves nothing to compute.
#[derive(Default)]
struct Does {
    was: Option<bool>,
    looks: u32,
}

impl Does {
    /// One look more: whether it decodes, once it was found so (or reading) [`LOOKS`] times
    /// one after the other. `None`: not known.
    fn look(&mut self, look: Look) -> Option<bool> {
        let now = match look {
            Look::Stands => Some(true),
            Look::Reads => Some(false),
            Look::Moves | Look::Died => None,
        };
        self.looks = if now == self.was { self.looks + 1 } else { 1 };
        self.was = now;
        now.filter(|_| self.looks >= LOOKS)
    }
}

/// Says by itself, on a thread of its own, when the picture is decoded for long, which doesn't
/// show from outside; of one at an address (`far`) also when more of it is read after all.
fn tells_stages<W: Write + Send + 'static>(says: Arc<Mutex<Says<W>>>, far: bool) -> io::Result<()> {
    let looks = move || {
        let (mut watch, mut does, mut last) = (Watch::default(), Does::default(), Instant::now());
        loop {
            std::thread::sleep(LOOK_EVERY);
            let look = watch.look(last.elapsed());
            last = Instant::now();
            let decodes = does.look(look);
            let mut says = says.lock_ok();
            if says.answers {
                return;
            }
            // (Where nobody hears it, the answer isn't heard either.)
            if let Some(decodes) = decodes.filter(|d| *d || far) {
                let _ = says.stage(decodes);
            }
        }
    };
    std::thread::Builder::new().spawn(looks).map(|_| ())
}

/// A file read through.
enum Held {
    /// In memory of this process, where the system has files there.
    #[cfg(target_os = "linux")]
    Memory(std::fs::File),
    /// From a share, where the system has none: on this machine's own disk.
    #[cfg(any(not(target_os = "linux"), test))]
    Copied(Copied),
    /// On this machine's own disk already, and the system still has what was read lately.
    #[cfg(not(target_os = "linux"))]
    Here,
}

impl Held {
    /// Where it is opened from (`None`: from the file itself).
    fn path(&self) -> Option<String> {
        match self {
            #[cfg(target_os = "linux")]
            Held::Memory(file) => {
                use std::os::fd::AsRawFd as _;
                Some(format!("/proc/self/fd/{}", file.as_raw_fd()))
            }
            #[cfg(any(not(target_os = "linux"), test))]
            Held::Copied(copy) => Some(copy.0.to_string_lossy().into_owned()),
            #[cfg(not(target_os = "linux"))]
            Held::Here => None,
        }
    }
}

/// A copy in a folder for temporary files, gone with this. One whose program was ended first
/// is removed by a later one ([`idn_common::fsutil::remove_stale_temps`]).
#[cfg(any(not(target_os = "linux"), test))]
struct Copied(std::path::PathBuf);

#[cfg(any(not(target_os = "linux"), test))]
impl Copied {
    /// What `from` gives, copied into the folder `dir`.
    fn of(from: &mut impl Read, dir: &Path) -> io::Result<Copied> {
        use idn_common::fsutil::{STALE_TEMP_AGE, remove_stale_temps};
        use std::hash::{BuildHasher as _, Hasher as _};
        std::fs::create_dir_all(dir)?;
        remove_stale_temps(dir, STALE_TEMP_AGE);
        // (A name nobody guesses in advance, as those that are removed when left behind.)
        let any = std::hash::RandomState::new().build_hasher().finish();
        let name = format!("picture.{}.0.{any:016x}.tmp", std::process::id());
        let path = dir.join(name);
        let mut to = std::fs::File::create_new(&path)?;
        let copy = Copied(path);
        // (Closed before it is opened again, here and where it can't be written.)
        let copied = io::copy(from, &mut to);
        drop(to);
        copied.map(|_| copy)
    }
}

#[cfg(any(not(target_os = "linux"), test))]
impl Drop for Copied {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Reads the file of `ask` through once, if it is one of this machine and within the limits:
/// decoding it then waits for no disk or share, and a share gives it once. `None`: it
/// wasn't; why not is found as the picture is read. It is opened once: what it is and how
/// large is asked of the open file, not of its name before.
fn read_through(ask: &PictureAsk) -> Option<Held> {
    if ask.path.contains("://") {
        return None;
    }
    let _reads = steps::reads();
    let mut open = std::fs::File::options();
    open.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // (A pipe of that name isn't waited for: it is no file.)
        open.custom_flags(libc::O_NONBLOCK);
    }
    let from = open.open(&ask.path).ok()?;
    ask.limits.about(&ask.path, &from.metadata().ok()?).ok()?;
    let mut from = from.take(ask.limits.bytes);
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::FromRawFd as _;
        // SAFETY: a NUL-terminated name; the descriptor is checked, and ours alone.
        let mut to = unsafe {
            let fd = libc::memfd_create(c"idn-picture".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return None;
            }
            std::fs::File::from_raw_fd(fd)
        };
        io::copy(&mut from, &mut to).ok()?;
        Some(Held::Memory(to))
    }
    #[cfg(not(target_os = "linux"))]
    {
        // (A drive's letter may stand for a share: as it really is.)
        let real = std::fs::canonicalize(&ask.path).ok()?;
        if idn_common::fsutil::on_network(&real) {
            let dir = std::env::temp_dir().join("idn-pictures");
            // (No room for it there: the share is read again, as the picture is.)
            return Copied::of(&mut from, &dir).ok().map(Held::Copied);
        }
        io::copy(&mut from, &mut io::sink())
            .ok()
            .map(|_| Held::Here)
    }
}

/// The program, in a process of its own: reads the one picture asked for on its standard
/// input. It limits what FFmpeg may allocate, and ends when its input closes.
pub fn picture_main() -> ExitCode {
    crate::ffi::quiet();
    // The first to go when memory runs out: not the program that asked.
    #[cfg(target_os = "linux")]
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    // (Not line by line, as the standard output is: a picture has no lines.)
    let mut says = Says::new(io::BufWriter::new(io::stdout()));
    if say(&mut says.out, json!({"is": "here"})).is_err() {
        return ExitCode::FAILURE;
    }
    let says = Arc::new(Mutex::new(says));
    let mut input = io::BufReader::new(io::stdin());
    let mut line = String::new();
    let got = input.by_ref().take(LINE_MOST).read_line(&mut line);
    let Some(ask) = got.ok().and_then(|_| PictureAsk::from_line(&line)) else {
        return ExitCode::from(NOT_ASKED);
    };
    // (Straight RGBA, and room for the rows' padding.)
    let block = ask.limits.pixels.saturating_mul(8).max(BLOCK_LEAST);
    // SAFETY: a plain setting of this process.
    unsafe { ff::av_max_alloc(usize::try_from(block).unwrap_or(usize::MAX)) };
    let closed = std::thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut input, &mut io::sink());
        idn_common::log::exit(INPUT_CLOSED);
    });
    if closed.is_err() {
        return ExitCode::FAILURE;
    }
    let _on = Playing::begins();
    if tells_stages(says.clone(), ask.path.contains("://")).is_err() {
        return ExitCode::FAILURE;
    }
    let held = read_through(&ask);
    if held.is_some() && says.lock_ok().stage(true).is_err() {
        return ExitCode::FAILURE;
    }
    let from = held.as_ref().and_then(Held::path);
    let read = read_held_or_file(&ask, from.as_deref(), || {
        let _ = says.lock_ok().stage(false);
    });
    match answer(says.lock_ok().answers(), &ask, read) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: PictureLimits = PictureLimits {
        pixels: 1000,
        bytes: 100,
    };

    fn ask(form: PictureForm) -> PictureAsk {
        PictureAsk {
            path: "rtsp://me:secret@cam/a \"b\".png".into(),
            form,
            limits: LIMITS,
        }
    }

    /// What the reader makes of `said`, and whether the program was there.
    fn heard(said: &[u8], form: PictureForm) -> (Result<ReadPicture, String>, bool) {
        let stage = PictureStage::default();
        let mut from = said;
        let r = match picture_answer(&mut from, &ask(form), &stage) {
            PictureAnswer::Picture(p) => Ok(p),
            PictureAnswer::Refused(e) => Err(format!("refused: {e}")),
            PictureAnswer::Broken(e) => Err(format!("broken: {e}")),
        };
        (r, stage.here.load(Ordering::Acquire))
    }

    /// What is asked for comes across as it was, whatever is in the path.
    #[test]
    fn an_ask_is_one_line() {
        for form in [PictureForm::Planes, PictureForm::Rgba] {
            let a = ask(form);
            assert!(!a.line().contains('\n'));
            assert!(PictureAsk::from_line(&a.line()) == Some(a));
        }
        assert!(PictureAsk::from_line("{}").is_none());
    }

    /// A picture comes across as it was, with and without alpha, of an odd width too.
    #[test]
    fn a_picture_comes_across() {
        let (w, h) = (5usize, 2usize);
        let planes = |n: usize| -> Vec<Vec<u8>> {
            let sizes = [w * h, 3 * h, 3 * h, w * h];
            let one = |(i, n): (usize, usize)| -> Vec<u8> {
                (0..n).map(|k| (10 * i + k) as u8).collect()
            };
            sizes[..n].iter().copied().enumerate().map(one).collect()
        };
        let rgba: Vec<Vec<u8>> = vec![(0..w * h * 4).map(|k| k as u8).collect()];
        for (form, planes) in [
            (PictureForm::Planes, planes(3)),
            (PictureForm::Planes, planes(4)),
            (PictureForm::Rgba, rgba),
        ] {
            let p = ReadPicture {
                width: w,
                height: h,
                planes,
            };
            let mut said = Vec::new();
            say(&mut said, json!({"is": "here"})).unwrap();
            answer(&mut said, &ask(form), Ok(p.clone())).unwrap();
            let (r, here) = heard(&said, form);
            assert!(here && r == Ok(p));
            // One byte short: not a picture.
            said.pop();
            let (r, _) = heard(&said, form);
            let e = r.err().expect("no picture");
            assert!(e.starts_with("broken: it ended before"), "{e}");
        }
    }

    /// That the file is read is told from the answer after it.
    #[test]
    fn the_file_read_is_a_stage() {
        for (said, decoded, decodes) in [
            ("picture {\"is\":\"here\"}\n", 0, false),
            (
                "picture {\"is\":\"here\"}\npicture {\"is\":\"read\"}\n\
                 picture {\"is\":\"refused\",\"error\":\"no\"}\n",
                1,
                true,
            ),
            (
                "picture {\"is\":\"here\"}\npicture {\"is\":\"read\"}\n\
                 picture {\"is\":\"again\"}\n\
                 picture {\"is\":\"refused\",\"error\":\"no\"}\n",
                1,
                false,
            ),
        ] {
            let stage = PictureStage::default();
            let a = picture_answer(&mut said.as_bytes(), &ask(PictureForm::Rgba), &stage);
            assert!(stage.here.load(Ordering::Acquire));
            assert_eq!(stage.begun.load(Ordering::Acquire), decoded);
            assert_eq!(stage.decodes.load(Ordering::Acquire), decodes);
            assert_eq!(matches!(a, PictureAnswer::Refused(_)), decoded > 0);
        }
        // One that says nothing else is none.
        let mut endless = said_here();
        for i in 0..2 * STAGES_MOST {
            let is = if i % 2 == 0 { "read" } else { "again" };
            say(&mut endless, json!({"is": is})).unwrap();
        }
        let (r, _) = heard(&endless, PictureForm::Rgba);
        assert_eq!(r.err().as_deref(), Some("broken: it answers nonsense"));
    }

    fn said_here() -> Vec<u8> {
        let mut said = Vec::new();
        say(&mut said, json!({"is": "here"})).unwrap();
        said
    }

    /// Each stage is said once as it begins, and none once the answer has begun; read back, a
    /// second decoding is one too.
    #[test]
    fn each_stage_is_said_once() {
        let mut says = Says::new(said_here());
        for decodes in [false, true, true, false, false, true] {
            says.stage(decodes).unwrap();
        }
        let a = ask(PictureForm::Rgba);
        answer(says.answers(), &a, Err(io::Error::other("no"))).unwrap();
        let len = says.out.len();
        says.stage(false).unwrap();
        assert_eq!(says.out.len(), len, "not after the answer");
        let stage = PictureStage::default();
        let heard = picture_answer(&mut says.out.as_slice(), &a, &stage);
        assert!(matches!(heard, PictureAnswer::Refused(_)));
        assert_eq!(stage.begun.load(Ordering::Acquire), 2);
        assert!(stage.decodes.load(Ordering::Acquire));
    }

    /// A slow server, with nothing to compute, is told from a decoding that never ends; one
    /// look alone tells nothing.
    #[test]
    fn decoding_is_told_from_reading() {
        let mut does = Does::default();
        assert_eq!(does.look(Look::Reads), None);
        assert_eq!(does.look(Look::Stands), None);
        assert_eq!(does.look(Look::Stands), Some(true));
        assert_eq!(does.look(Look::Stands), Some(true));
        assert_eq!(does.look(Look::Reads), None, "for a moment");
        assert_eq!(does.look(Look::Reads), Some(false));
        assert_eq!(does.look(Look::Moves), None);
        assert_eq!(does.look(Look::Moves), None, "it gets on");
    }

    /// Only a file here within the limits is read through first.
    #[test]
    fn a_file_is_read_through_first() {
        let dir = idn_common::testing::TempDir::new("picture-through");
        let of = |path: String| PictureAsk {
            path,
            form: PictureForm::Rgba,
            limits: LIMITS,
        };
        let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
        std::fs::write(path("fits"), [0; 100]).unwrap();
        std::fs::write(path("large"), [0; 101]).unwrap();
        assert!(read_through(&of(path("fits"))).is_some());
        assert!(read_through(&of(path("large"))).is_none());
        assert!(read_through(&of(path("not-there"))).is_none());
        assert!(read_through(&of("http://host/a.png".into())).is_none());
        assert!(read_through(&of(path(""))).is_none(), "a folder");
    }

    /// Once read, the picture is decoded from what was read, in memory or a copy (a file on
    /// a share, where the system has no files in memory): its file may be gone. The copy goes
    /// with what holds it, and one left behind long ago with the next.
    #[test]
    fn a_picture_is_decoded_from_what_was_read() {
        let dir = idn_common::testing::TempDir::new("picture-held");
        let path = dir.join("grey.bmp");
        let copies = dir.join("copies");
        std::fs::create_dir(&copies).unwrap();
        let left = copies.join("picture.1.0.0123456789abcdef.tmp");
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
        let file = std::fs::File::create(&left).unwrap();
        file.set_modified(long_ago).unwrap();
        drop(file);
        // 2x2, 24 bits a pixel: rows of 6 bytes filled up to 8.
        let mut bmp = b"BM".to_vec();
        for n in [70u32, 0, 54, 40, 2, 2, 1 | (24 << 16), 0, 16, 0, 0, 0, 0] {
            bmp.extend(n.to_le_bytes());
        }
        bmp.extend([[128u8, 128, 128, 128, 128, 128, 0, 0]; 2].concat());
        std::fs::write(&path, bmp).unwrap();
        let ask = PictureAsk {
            path: path.to_string_lossy().into_owned(),
            form: PictureForm::Rgba,
            limits: LIMITS,
        };
        let mut from = std::fs::File::open(&path).unwrap();
        let copy = Held::Copied(Copied::of(&mut from, &copies).unwrap());
        drop(from);
        let in_memory = cfg!(target_os = "linux").then(|| read_through(&ask).expect("read"));
        let all: Vec<Held> = std::iter::once(copy).chain(in_memory).collect();
        std::fs::remove_file(&path).unwrap();
        assert!(read_picture(&ask).is_err(), "gone");
        for held in &all {
            let p = read_held(&ask, held.path().as_deref()).unwrap();
            assert_eq!((p.width, p.height), (2, 2));
            assert_eq!(p.planes[0][..4], [128, 128, 128, 255]);
        }
        let there = || std::fs::read_dir(&copies).unwrap().count();
        assert_eq!(there(), 1, "the old one is gone");
        drop(all);
        assert_eq!(there(), 0);
    }

    /// Where what is in memory can't be decoded, taken for another format say, the file itself
    /// is.
    #[test]
    fn a_picture_not_known_without_its_name_is_read_from_its_file() {
        let dir = idn_common::testing::TempDir::new("picture-name");
        let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let mut ppm = b"P6\n2 2\n255\n".to_vec();
        ppm.extend([128; 12]);
        std::fs::write(path("picture.ppm"), ppm).unwrap();
        // The beginning of another picture, and nothing after it.
        let mut bmp = b"BM".to_vec();
        for n in [70u32, 0, 54, 40, 2, 2, 1 | (24 << 16), 0, 16, 0, 0, 0, 0] {
            bmp.extend(n.to_le_bytes());
        }
        std::fs::write(path("nameless"), bmp).unwrap();
        let ask = PictureAsk {
            path: path("picture.ppm"),
            form: PictureForm::Rgba,
            limits: LIMITS,
        };
        let nameless = path("nameless");
        assert!(read_held(&ask, Some(&nameless)).is_err());
        let mut again = false;
        let p = read_held_or_file(&ask, Some(&nameless), || again = true).unwrap();
        assert_eq!((p.width, p.height), (2, 2));
        assert!(again, "it is said");
    }

    /// A decoded picture is measured again: the decoder's own limit has some room.
    #[test]
    fn a_decoded_picture_past_the_limit_is_refused() {
        use super::super::convert::within;
        let of = |w, h| Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_RGBA).unwrap();
        let (fits, over) = (of(40, 25), of(41, 25));
        assert!(within(Some(LIMITS), "a.png", fits.as_ref()).is_ok());
        let e = within(Some(LIMITS), "a.png", over.as_ref()).unwrap_err();
        assert!(e.to_string().contains("too large a picture"), "{e}");
        assert!(within(None, "a.png", over.as_ref()).is_ok());
    }

    /// Why a file can't be read comes back without its path.
    #[test]
    fn a_refusal_hides_the_path() {
        let a = ask(PictureForm::Rgba);
        let mut said = Vec::new();
        say(&mut said, json!({"is": "here"})).unwrap();
        let e = io::Error::other(format!("opening {}: no such file", a.path));
        answer(&mut said, &a, Err(e)).unwrap();
        assert!(!String::from_utf8_lossy(&said).contains("secret"));
        let (r, _) = heard(&said, a.form);
        let e = r.err().expect("refused");
        assert_eq!(e, "refused: opening <file 0>: no such file");
    }

    /// A size past the limits, or one that can't be, is never given its memory; anything
    /// else that isn't an answer is none, and says whether the program was there.
    #[test]
    fn nonsense_is_no_picture() {
        let of = |w: u64, h: u64| {
            format!(
                "picture {{\"is\":\"here\"}}\n\
                 picture {{\"is\":\"picture\",\"width\":{w},\"height\":{h},\"alpha\":false}}\n"
            )
        };
        for (w, h) in [(1001, 1), (u64::MAX, u64::MAX), (70_000, 0), (0, 5)] {
            let (r, here) = heard(of(w, h).as_bytes(), PictureForm::Rgba);
            let e = r.err().expect("no picture");
            assert!(here && e.starts_with("broken: "), "{w}x{h}: {e}");
        }
        for said in [
            "",
            "usage: idn-codec probe\n",
            "picture {\"is\":\"picture\"}\n",
        ] {
            let (r, here) = heard(said.as_bytes(), PictureForm::Rgba);
            assert!(!here && r.is_err(), "{said}");
        }
        for rest in [
            "",
            "\u{0}\u{1}\u{2}",
            "picture {\"is\":\"picture\",\"width\":-1}\n",
        ] {
            let said = format!("picture {{\"is\":\"here\"}}\n{rest}");
            let (r, here) = heard(said.as_bytes(), PictureForm::Rgba);
            assert!(here && r.is_err(), "{rest}");
        }
    }

    /// A file past the limit isn't opened, nor what is no file.
    #[test]
    fn a_large_file_isnt_opened() {
        let dir = idn_common::testing::TempDir::new("picture-limits");
        let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
        std::fs::write(path("fits"), [0; 100]).unwrap();
        std::fs::write(path("large"), [0; 101]).unwrap();
        assert!(LIMITS.file(&path("fits")).is_ok());
        assert!(LIMITS.file(&path("large")).is_err());
        assert!(LIMITS.file(&path("")).is_err(), "a folder");
        assert!(LIMITS.file(&path("not-there")).is_err());
    }
}
