//! Picture files (stills, slides, titles' pictures, masks) read by a program of their own
//! each, `idn-codec picture`: one whose decoding ends the process it runs in ends that one,
//! never the switcher.
//!
//! The program ended, never done with a file it has read or answering nonsense is the file's
//! fault, by the same rule and in the same list as a clip that ends its player ([`BadClip`]).
//! A file it can read but says is no good (not a picture, too large) is refused, and marks
//! nothing; nor does one whose disk, share or server is slow. Which of the two takes long, the
//! program says itself, of a picture at an address too.

use super::*;
use idn_common::supervisor::spawn_owned;
use idn_ffmpeg::player::{
    PICTURE, PictureAnswer, PictureAsk, PictureForm, PictureLimits, PictureStage, ReadPicture,
    hide_paths, picture_answer, read_picture,
};
use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Child, Command as Program, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{RecvTimeoutError, channel};

/// How long a program that was killed is waited for: one its disk holds is left to end by
/// itself.
const KILLED_WAIT: Duration = Duration::from_secs(2);
/// How often one that ends is looked at.
const ENDS_EVERY: Duration = Duration::from_millis(5);
/// How often a picture's decoding is given its own time: from memory, and from its file read
/// again.
const DECODED_MOST: u32 = 2;
/// Pictures read in this process that may be under way with nobody waiting for them: past that
/// none more is begun there until one is done.
const LEFT_MOST: usize = 8;
/// A failure is told for this long at least after its file was last asked for (a slideshow
/// asks every few seconds).
const TOLD_LEAST: Duration = Duration::from_secs(10);

/// A picture file that ended the program reading it, or whose program can't run, or that
/// comes too slowly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureFailure {
    /// The file: for telling two of one name apart, not to be shown.
    pub path: String,
    /// Its name.
    pub name: String,
    pub error: String,
    /// The programs it ended within [`BadClip::within`] (0: none, its program can't run or its
    /// disk is slow; or marked bad before).
    pub deaths: u32,
    /// The programs it ended in all.
    pub all: u64,
    /// Marked bad.
    pub bad: bool,
    at: Instant,
}

#[cfg(test)]
impl PictureFailure {
    /// The picture at `path` having ended `deaths` programs.
    pub(crate) fn for_test(path: &str, deaths: u32, bad: bool) -> PictureFailure {
        PictureFailure {
            path: path.to_owned(),
            name: shown_name(path),
            error: "the program reading it ended (signal: 11)".into(),
            deaths,
            all: deaths.into(),
            bad,
            at: Instant::now(),
        }
    }
}

/// A picture read in this process that took too long, or that nobody waited for any more:
/// nothing can end it there, so it is left to end by itself, and its file isn't begun again
/// meanwhile (whoever asks for it waits for that).
pub(super) struct Left {
    path: String,
    /// The file as it was then: another of the name is begun.
    stamp: Option<FileStamp>,
    done: Arc<AtomicBool>,
}

/// What came of one try.
enum Try {
    Read(ReadPicture),
    /// The file is no good, says the program that read it.
    Refused(String),
    /// The program doesn't run here: nothing against the file.
    CantRun(String),
    /// The file ended the program.
    Ended(String),
    /// It took too long, what is needed of the file being read.
    Late(String),
    /// It took too long, and the file wasn't read yet: nothing against it.
    Slow(String),
    /// Nobody waits for it any more.
    Gone,
}

/// The name a picture's file is told by: no folder, and nothing secret of an address.
fn shown_name(path: &str) -> String {
    if path.contains("://") {
        return crate::address::hide_password(path);
    }
    let name = Path::new(path).file_name();
    name.map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
}

impl Clips {
    /// Reads the picture at `path`, a file or an address, by a program of its own. Waits at
    /// most as long as the setting says ([`PictureBounds::within`]) for each try, once for its
    /// file to be read and once more for it to be decoded (twice, where what was read has to be
    /// read again), or until
    /// `gone` says that nobody waits for it any more. `asked`: someone asks for it now, so
    /// one marked bad is tried anew.
    pub fn picture(
        &self,
        path: &str,
        form: PictureForm,
        asked: bool,
        gone: &dyn Fn() -> bool,
    ) -> Result<ReadPicture, String> {
        if asked {
            self.ask_again(path);
        } else if self.is_bad(path) {
            let why = self.picture_refusal();
            self.told_bad(path, &why);
            return Err(why);
        }
        let ask = PictureAsk {
            path: path.to_owned(),
            form,
            limits: PictureLimits {
                pixels: self.pictures.pixels,
                bytes: self.pictures.bytes,
            },
        };
        let of = next_number();
        let (least, most) = TRIES_AT_ONCE;
        for left in (0..self.rule.deaths.clamp(least, most)).rev() {
            // (The file as it was when it was opened.)
            let stamp = stamp_of(path);
            let (error, again) = match self.try_picture(&ask, gone) {
                Try::Read(p) => {
                    self.pictures_failed.lock_ok().remove(path);
                    return Ok(p);
                }
                Try::Refused(e) => {
                    self.pictures_failed.lock_ok().remove(path);
                    return Err(show_paths(&e, &[(0, shown_name(path))]));
                }
                Try::Gone => return Err("no longer waited for".into()),
                Try::CantRun(e) => {
                    let e = format!("the program that reads pictures can't run: {e}");
                    self.picture_failed(path, &e, None);
                    return Err(e);
                }
                // (A server that is slow, or a share: said, but nothing against the file.)
                Try::Slow(e) => {
                    self.picture_failed(path, &e, None);
                    return Err(e);
                }
                // (Another try takes as long: left to whoever asks next.)
                Try::Late(e) => (e, false),
                Try::Ended(e) => (e, true),
            };
            // (Pictures are decoded in software, always.)
            let died = Died {
                of,
                at: Instant::now(),
                software: true,
            };
            let count = self.change(|b| b.died(path, stamp, died, self.rule));
            self.picture_failed(path, &error, Some(count));
            if count.1 {
                return Err(self.picture_refusal());
            }
            if !again || left == 0 {
                return Err(error);
            }
        }
        Err("not tried".into())
    }

    /// Someone asks for the picture at `path` by hand: one marked bad is tried anew.
    pub fn ask_again(&self, path: &str) {
        let stamp = stamp_of(path);
        self.change(|b| b.forget(path, stamp));
        let mut failed = self.pictures_failed.lock_ok();
        if failed.get(path).is_some_and(|f| f.bad) {
            failed.remove(path);
        }
    }

    /// Whether any file is marked bad.
    pub fn any_bad(&self) -> bool {
        self.bad.lock_ok().files.values().any(|k| k.bad)
    }

    /// The picture files that ended the program reading them, at `now`: until each can be
    /// read, or nobody has asked for it for a while.
    pub fn picture_failures(&self, now: Instant) -> Vec<PictureFailure> {
        let told = self.rule.within.max(TOLD_LEAST);
        let mut failed = self.pictures_failed.lock_ok();
        failed.retain(|_, f| now.saturating_duration_since(f.at) <= told);
        failed.values().cloned().collect()
    }

    /// Why a picture marked bad isn't read.
    fn picture_refusal(&self) -> String {
        format!(
            "it ended the program reading it {} times within {} s, so it isn't read until it \
             changes or is asked for again",
            self.rule.deaths,
            self.rule.within.as_secs()
        )
    }

    /// One marked bad was wanted again.
    fn told_bad(&self, path: &str, why: &str) {
        let mut failed = self.pictures_failed.lock_ok();
        let f = failed
            .entry(path.to_owned())
            .or_insert_with(|| PictureFailure {
                path: path.to_owned(),
                name: shown_name(path),
                error: why.to_owned(),
                deaths: 0,
                all: 0,
                bad: true,
                at: Instant::now(),
            });
        (f.bad, f.at) = (true, Instant::now());
    }

    /// `path` ended the program reading it (`count`, [`BadFiles::died`]), or that can't run,
    /// or the file is slow.
    fn picture_failed(&self, path: &str, error: &str, count: Option<(u32, bool)>) {
        let name = shown_name(path);
        let (deaths, bad) = count.unwrap_or((0, false));
        if count.is_some() {
            idn_open_protocol::log::log(&format!(
                "switcher: picture {name}: {error} ({deaths} within {} s{})",
                self.rule.within.as_secs(),
                if bad { ": marked bad" } else { "" },
            ));
        }
        let mut failed = self.pictures_failed.lock_ok();
        let all = failed.get(path).map_or(0, |f| f.all) + u64::from(count.is_some());
        failed.insert(
            path.to_owned(),
            PictureFailure {
                path: path.to_owned(),
                name,
                error: error.to_owned(),
                deaths,
                all,
                bad,
                at: Instant::now(),
            },
        );
    }

    fn try_picture(&self, ask: &PictureAsk, gone: &dyn Fn() -> bool) -> Try {
        if self.in_process {
            return self.try_here(ask, gone, read_picture);
        }
        let exe = self.exe();
        let mut c = Program::new(&exe);
        c.arg(PICTURE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = match spawn_owned(&mut c) {
            Ok(c) => c,
            Err(e) => return Try::CantRun(format!("can't start {}: {e}", exe.display())),
        };
        let (Some(mut input), Some(out)) = (child.stdin.take(), child.stdout.take()) else {
            end(child, Duration::ZERO);
            return Try::CantRun("it has no input or output".into());
        };
        let stage = Arc::new(PictureStage::default());
        let (tell, answers) = channel();
        let (asked, seen) = (ask.clone(), stage.clone());
        // (On a thread of its own: neither a full pipe nor an empty one is waited for here.)
        let reads = std::thread::Builder::new()
            .name("idn-picture".into())
            .spawn(move || {
                // (One that has ended doesn't take it: its answer says so. Held open until it
                // has answered: closed, it would end.)
                let _ = writeln!(input, "{}", asked.line()).and_then(|()| input.flush());
                let mut from = std::io::BufReader::new(out);
                let _ = tell.send(picture_answer(&mut from, &asked, &seen));
            });
        if let Err(e) = reads {
            end(child, Duration::ZERO);
            return Try::CantRun(e.to_string());
        }
        let within = self.pictures.within;
        let mut begun = Instant::now();
        let mut decoded = 0;
        let answer = loop {
            let left = within.saturating_sub(begun.elapsed());
            match answers.recv_timeout(left.min(STILL_WANTED)) {
                Ok(a) => break a,
                Err(RecvTimeoutError::Disconnected) => {
                    break PictureAnswer::Broken("its answer can't be read".into());
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            // (Decoding has its own time, however long the reading took.)
            let times = stage.begun.load(Ordering::Acquire).min(DECODED_MOST);
            if times > decoded {
                (decoded, begun) = (times, Instant::now());
            }
            let late = begun.elapsed() >= within;
            if late || gone() {
                end(child, Duration::ZERO);
                let within = within.as_secs_f32();
                return if !late {
                    Try::Gone
                } else if !stage.here.load(Ordering::Acquire) {
                    Try::CantRun("it doesn't start".into())
                } else if stage.decodes.load(Ordering::Acquire) {
                    Try::Late(format!("the picture wasn't decoded within {within} s"))
                } else {
                    Try::Slow(format!("the picture's file wasn't read within {within} s"))
                };
            }
        };
        let why = match answer {
            PictureAnswer::Picture(p) => {
                end(child, Duration::ZERO);
                return Try::Read(p);
            }
            PictureAnswer::Refused(e) => {
                end(child, Duration::ZERO);
                return Try::Refused(e);
            }
            PictureAnswer::Broken(why) => why,
        };
        let why = match end(child, GOODBYE) {
            Some(s) if !s.success() => format!("the program reading it ended ({s})"),
            _ => format!("the program reading it failed: {why}"),
        };
        match stage.here.load(Ordering::Acquire) {
            true => Try::Ended(why),
            false => Try::CantRun(why),
        }
    }

    /// Why the picture at `path`, its file as `stamp` says, isn't begun in this process now:
    /// those left there ([`Left`]) that haven't ended.
    fn left_in_the_way(&self, path: &str, stamp: Option<&FileStamp>) -> Option<&'static str> {
        let mut left = self.pictures_left.lock_ok();
        left.retain(|l| !l.done.load(Ordering::Acquire));
        if left
            .iter()
            .any(|l| l.path == path && l.stamp.as_ref() == stamp)
        {
            return Some("reading it the last time hasn't ended yet");
        }
        (left.len() >= LEFT_MOST).then_some("too many other pictures are still being read")
    }

    /// Reads it in this process, by `read`: what panics on the way is stopped here, what crashes
    /// isn't, and one that takes too long is waited for no longer ([`Left`]). Whether its file
    /// or its decoding was slow isn't known here, so that is nothing against it.
    fn try_here(
        &self,
        ask: &PictureAsk,
        gone: &dyn Fn() -> bool,
        read: impl FnOnce(&PictureAsk) -> std::io::Result<ReadPicture> + Send + 'static,
    ) -> Try {
        let (within, asked) = (self.pictures.within, Instant::now());
        // (One left is waited for like the file itself: whoever asked first may have given up
        // long before its server was late.)
        let stamp = loop {
            let stamp = stamp_of(&ask.path);
            let Some(why) = self.left_in_the_way(&ask.path, stamp.as_ref()) else {
                break stamp;
            };
            let left = within.saturating_sub(asked.elapsed());
            if left.is_zero() {
                return Try::Slow(why.into());
            }
            if gone() {
                return Try::Gone;
            }
            std::thread::sleep(left.min(STILL_WANTED));
        };
        let done = Arc::new(AtomicBool::new(false));
        let (tell, answers) = channel();
        let (asked, over) = (ask.clone(), done.clone());
        let reads = std::thread::Builder::new()
            .name("idn-picture".into())
            .spawn(move || {
                let r = catch_unwind(AssertUnwindSafe(|| read(&asked)));
                over.store(true, Ordering::Release);
                let _ = tell.send(r);
            });
        if let Err(e) = reads {
            return Try::CantRun(e.to_string());
        }
        let begun = Instant::now();
        loop {
            let left = within.saturating_sub(begun.elapsed());
            match answers.recv_timeout(left.min(STILL_WANTED)) {
                Ok(Ok(Ok(p))) => return Try::Read(p),
                Ok(Ok(Err(e))) => {
                    let paths = [(0, ask.path.clone())];
                    return Try::Refused(hide_paths(&e.to_string(), &paths));
                }
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                    return Try::Ended("reading it failed inside the switcher".into());
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let late = begun.elapsed() >= within;
            if late || gone() {
                let path = ask.path.clone();
                let left = Left { path, stamp, done };
                self.pictures_left.lock_ok().push(left);
                let within = within.as_secs_f32();
                return match late {
                    true => Try::Slow(format!("the picture wasn't read within {within} s")),
                    false => Try::Gone,
                };
            }
        }
    }
}

/// The program over: it has `goodbye` to end by itself, then it is killed. How it ended by
/// itself.
fn end(mut child: Child, goodbye: Duration) -> Option<ExitStatus> {
    let ends = |child: &mut Child, within: Duration| {
        let until = Instant::now() + within;
        loop {
            match child.try_wait() {
                Ok(Some(s)) => return Some(s),
                Ok(None) if Instant::now() < until => std::thread::sleep(ENDS_EVERY),
                _ => return None,
            }
        }
    };
    if let Some(s) = ends(&mut child, goodbye) {
        return Some(s);
    }
    let _ = child.kill();
    if ends(&mut child, KILLED_WAIT).is_none() {
        std::thread::spawn(move || child.wait());
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::clips;
    use super::*;
    use idn_common::testing::TempDir;

    /// Notes each start in `runs`, says that it is there and takes the ask; then `rest`.
    fn asked(dir: &TempDir, rest: &str) -> String {
        format!(
            "echo \"$1\" >> {}\necho 'picture {{\"is\":\"here\"}}'\nread -r l\n{rest}",
            dir.join("runs").display()
        )
    }

    fn runs(dir: &TempDir) -> usize {
        let told = std::fs::read_to_string(dir.join("runs"));
        told.unwrap_or_default().lines().count()
    }

    fn file(dir: &TempDir) -> String {
        let file = dir.join("logo.png");
        std::fs::write(&file, "bad").unwrap();
        file.to_string_lossy().into_owned()
    }

    fn read(clips: &Clips, path: &str, asked: bool) -> Result<ReadPicture, String> {
        clips.picture(path, PictureForm::Rgba, asked, &|| false)
    }

    /// The picture the program gives is what comes back.
    #[test]
    fn a_picture_is_read() {
        let dir = TempDir::new("idn-sw-pic-read");
        let rest = "echo 'picture {\"is\":\"picture\",\"width\":1,\"height\":2,\"alpha\":false}'\n\
                    printf 'abcdefgh'";
        let clips = clips(&dir, &asked(&dir, rest), 3);
        let p = read(&clips, &file(&dir), false).unwrap();
        assert_eq!((p.width, p.height), (1, 2));
        assert_eq!(p.planes, [b"abcdefgh".to_vec()]);
        assert!(clips.picture_failures(Instant::now()).is_empty());
    }

    /// A file that ends its program is tried until it is marked bad, and not again until it
    /// changes or someone asks; it is told by its name alone.
    #[test]
    fn a_picture_that_ends_its_program_is_given_up() {
        let dir = TempDir::new("idn-sw-pic-bad");
        let clips = clips(&dir, &asked(&dir, "kill -SEGV $$"), 3);
        let path = file(&dir);
        let e = read(&clips, &path, false).err().expect("not read");
        assert!(e.contains("3 times within 60 s"), "{e}");
        assert_eq!(runs(&dir), 3);
        let f = clips.picture_failures(Instant::now()).remove(0);
        assert_eq!((f.name.as_str(), f.deaths, f.bad), ("logo.png", 3, true));
        assert!(!f.error.contains(&path), "{}", f.error);
        assert!(read(&clips, &path, false).is_err());
        assert_eq!(runs(&dir), 3, "not tried again");
        assert!(read(&clips, &path, true).is_err());
        assert_eq!(runs(&dir), 6, "asked for");
        std::fs::write(&path, "another").unwrap();
        assert!(read(&clips, &path, false).is_err());
        assert_eq!(runs(&dir), 9, "changed");
        // Nobody wants it any more.
        let later = Instant::now() + Duration::from_secs(61);
        assert!(clips.picture_failures(later).is_empty());
    }

    /// An answer that is none counts as an end; one that the file is no good doesn't.
    #[test]
    fn nonsense_counts_and_a_refusal_doesnt() {
        let dir = TempDir::new("idn-sw-pic-odd");
        let path = file(&dir);
        let odd = clips(&dir, &asked(&dir, "echo what"), 2);
        assert!(read(&odd, &path, false).is_err());
        assert_eq!(runs(&dir), 2);
        assert!(odd.is_bad(&path));
        let refuses = "echo 'picture {\"is\":\"refused\",\"error\":\"<file 0>: no picture\"}'";
        let no = clips(&dir, &asked(&dir, refuses), 2);
        let e = read(&no, &path, false).err().expect("refused");
        assert_eq!(e, "logo.png: no picture");
        assert_eq!(runs(&dir), 3);
        assert!(!no.any_bad() && no.picture_failures(Instant::now()).is_empty());
    }

    /// A good picture that comes too slowly three times isn't marked: read quickly again, it is
    /// shown.
    #[test]
    fn a_slow_share_marks_no_picture() {
        let dir = TempDir::new("idn-sw-pic-slow");
        let path = file(&dir);
        let quick = dir.join("quick");
        let rest = format!(
            "[ -e {} ] || while read -r l; do :; done\n\
             echo 'picture {{\"is\":\"read\"}}'\n\
             echo 'picture {{\"is\":\"picture\",\"width\":1,\"height\":1,\"alpha\":false}}'\n\
             printf abcd",
            quick.display()
        );
        let mut clips = clips(&dir, &asked(&dir, &rest), 3);
        let c = Arc::get_mut(&mut clips).unwrap();
        // (Time enough to say that it is there.)
        c.pictures.within = Duration::from_secs(2);
        for _ in 0..3 {
            let e = read(&clips, &path, false).err().expect("not read");
            assert!(e.contains("wasn't read within 2 s"), "{e}");
        }
        let f = clips.picture_failures(Instant::now());
        assert_eq!(
            (f.len(), f[0].deaths, f[0].bad),
            (1, 0, false),
            "it is said"
        );
        std::fs::write(&quick, "").unwrap();
        // (Time enough again for a loaded machine.)
        Arc::get_mut(&mut clips).unwrap().pictures.within = Duration::from_secs(20);
        assert_eq!(read(&clips, &path, false).unwrap().planes, [b"abcd"]);
        assert!(clips.picture_failures(Instant::now()).is_empty());
    }

    /// Decoding has its own time: a picture whose file took nearly all of the time to be read,
    /// and then a while to decode, is shown.
    #[test]
    fn a_picture_read_late_has_time_to_be_decoded() {
        let dir = TempDir::new("idn-sw-pic-two");
        let path = file(&dir);
        let rest = "sleep 2.5\necho 'picture {\"is\":\"read\"}'\nsleep 2.5\n\
                    echo 'picture {\"is\":\"picture\",\"width\":1,\"height\":1,\"alpha\":false}'\n\
                    printf abcd";
        let mut clips = clips(&dir, &asked(&dir, rest), 3);
        Arc::get_mut(&mut clips).unwrap().pictures.within = Duration::from_secs(4);
        assert_eq!(read(&clips, &path, false).unwrap().planes, [b"abcd"]);
        assert!(clips.picture_failures(Instant::now()).is_empty());
        assert!(clips.bad.lock_ok().files.is_empty());
    }

    /// One never done with a file it has read is ended at its time limit, once a call, and
    /// counts; one nobody waits for any more is ended and doesn't.
    #[test]
    fn a_picture_that_takes_too_long_is_ended() {
        let dir = TempDir::new("idn-sw-pic-late");
        let path = file(&dir);
        let rest = "echo 'picture {\"is\":\"read\"}'\nwhile read -r l; do :; done";
        let mut clips = clips(&dir, &asked(&dir, rest), 2);
        let c = Arc::get_mut(&mut clips).unwrap();
        // (Time enough to say that it is there.)
        c.pictures.within = Duration::from_secs(2);
        let e = clips.picture(&path, PictureForm::Rgba, false, &|| runs(&dir) > 0);
        assert_eq!(e.err().as_deref(), Some("no longer waited for"));
        assert!(clips.picture_failures(Instant::now()).is_empty());
        let e = read(&clips, &path, false).err().expect("not read");
        assert!(e.contains("wasn't decoded within 2 s"), "{e}");
        assert_eq!(runs(&dir), 2, "one try");
        assert_eq!(clips.picture_failures(Instant::now())[0].deaths, 1);
    }

    /// What comes from a server and is never done decoding counts against the picture, and it is
    /// given up; so does a picture that is decoded a second time, but not while it is read
    /// again.
    #[test]
    fn a_picture_never_decoded_is_told_from_a_slow_server() {
        let dir = TempDir::new("idn-sw-pic-address");
        let hangs = "while read -r l; do :; done";
        let read_line = "echo 'picture {\"is\":\"read\"}'";
        let again = "echo 'picture {\"is\":\"again\"}'";
        let within = |clips: &mut Arc<Clips>| {
            let c = Arc::get_mut(clips).unwrap();
            // (Time enough to say that it is there.)
            c.pictures.within = Duration::from_secs(2);
        };
        // (No server is asked: the program stands in for one that has the bytes.)
        let url = "http://me:secret@host/a.png";
        let mut slow = clips(&dir, &asked(&dir, hangs), 2);
        within(&mut slow);
        let e = read(&slow, url, false).err().expect("not read");
        assert!(e.contains("wasn't read within"), "{e}");
        assert!(slow.bad.lock_ok().files.is_empty());
        let twice = format!("{read_line}\n{again}\n{read_line}\n{hangs}");
        let mut never = clips(&dir, &asked(&dir, &twice), 2);
        within(&mut never);
        for _ in 0..2 {
            assert!(!never.is_bad(url));
            assert!(read(&never, url, false).is_err());
        }
        assert!(never.is_bad(url), "given up");
        let before = runs(&dir);
        assert!(read(&never, url, false).is_err());
        assert_eq!(runs(&dir), before, "not tried again");
        let reads = format!("{read_line}\n{again}\n{hangs}");
        let mut again = clips(&dir, &asked(&dir, &reads), 2);
        within(&mut again);
        let e = read(&again, url, false).err().expect("not read");
        assert!(e.contains("wasn't read within"), "{e}");
        assert!(!again.any_bad());
    }

    /// A picture read in the switcher itself whose reading never ends is waited for as long as
    /// the setting says; its file isn't begun again while that goes on, others are, up to a
    /// number of them.
    #[test]
    fn a_picture_never_done_here_is_left() {
        let bounds = PictureBounds {
            within: Duration::from_millis(100),
            ..Default::default()
        };
        let clips = Clips::new(true, true, BadClip::default(), bounds);
        let ask = |n: usize| PictureAsk {
            path: format!("http://host/{n}.png"),
            form: PictureForm::Rgba,
            limits: PictureLimits {
                pixels: 1,
                bytes: 1,
            },
        };
        let (go, wait) = channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let hangs = |n: usize| {
            let wait = wait.clone();
            clips.try_here(&ask(n), &|| false, move |_| {
                let _ = wait.lock_ok().recv();
                Err(std::io::Error::other("no"))
            })
        };
        let slow = |t: Try, why: &str| match t {
            Try::Slow(e) => assert!(e.contains(why), "{e}"),
            _ => panic!("not slow"),
        };
        slow(hangs(0), "wasn't read within 0.1 s");
        slow(hangs(0), "hasn't ended yet");
        for n in 1..LEFT_MOST {
            slow(hangs(n), "wasn't read within");
        }
        slow(hangs(LEFT_MOST), "too many");
        // They end after all: it is read again.
        drop(go);
        let ended = || {
            let left = clips.pictures_left.lock_ok();
            left.iter().all(|l| l.done.load(Ordering::Acquire))
        };
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            ended
        ));
        let again = clips.try_here(&ask(0), &|| false, |_| Err(std::io::Error::other("no")));
        assert!(matches!(again, Try::Refused(e) if e == "no"));
    }

    /// A picture read in the switcher itself that nobody waited for any more, its server not
    /// late yet, is no failure for the next who asks: that one waits until it has ended, then
    /// reads it, and can give up meanwhile too.
    #[test]
    fn a_picture_given_up_here_is_waited_for_by_the_next() {
        let bounds = PictureBounds {
            within: Duration::from_secs(60),
            ..Default::default()
        };
        let clips = Clips::new(true, true, BadClip::default(), bounds);
        let ask = PictureAsk {
            path: "http://host/a.png".into(),
            form: PictureForm::Rgba,
            limits: PictureLimits {
                pixels: 1,
                bytes: 1,
            },
        };
        let (go, wait) = channel::<()>();
        let first = clips.try_here(&ask, &|| true, move |_| {
            let _ = wait.recv();
            Err(std::io::Error::other("first"))
        });
        assert!(matches!(first, Try::Gone));
        let second = clips.try_here(&ask, &|| true, |_| Err(std::io::Error::other("second")));
        assert!(matches!(second, Try::Gone));
        assert_eq!(clips.pictures_left.lock_ok().len(), 1, "not begun");
        // (The first ends once the third waits for it.)
        let go = Mutex::new(Some(go));
        let waits = || {
            drop(go.lock_ok().take());
            false
        };
        let third = clips.try_here(&ask, &waits, |_| Err(std::io::Error::other("third")));
        assert!(matches!(third, Try::Refused(e) if e == "third"));
        assert!(go.lock_ok().is_none(), "it waited");
    }

    /// A program that isn't there, or knows nothing of pictures, is no fault of the file's.
    #[test]
    fn without_its_program_the_picture_isnt_blamed() {
        let dir = TempDir::new("idn-sw-pic-none");
        let path = file(&dir);
        for clips in [
            Arc::new(Clips {
                exe: Some(dir.join("not-there")),
                ..Default::default()
            }),
            clips(&dir, "echo usage; exit 2", 1),
        ] {
            let e = read(&clips, &path, false).err().expect("not read");
            assert!(e.contains("can't run"), "{e}");
            assert!(!clips.any_bad());
            let f = clips.picture_failures(Instant::now());
            assert_eq!((f.len(), f[0].deaths, f[0].bad), (1, 0, false));
        }
    }

    /// The name told is the file's, and an address keeps its password to itself.
    #[test]
    fn a_picture_is_told_by_its_name() {
        assert_eq!(shown_name("/srv/a/b.png"), "b.png");
        assert!(!shown_name("rtsp://me:secret@cam/x").contains("secret"));
    }
}
