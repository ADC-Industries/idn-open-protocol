//! The files marked bad, and those that need software with the graphics driver there was, kept in
//! the switcher's folder over its restart: one that ended its player three times isn't tried
//! three times more at each start.
//!
//! Each with its size and when it was changed: another file by now isn't marked. Files of
//! this machine only: an address can hold a password.

use super::*;
use serde_json::{Value, json};
use std::time::UNIX_EPOCH;

/// The most files kept.
const KEPT_MAX: usize = 200;
/// The largest file of them that is read, in bytes.
const FILE_MAX: u64 = 4 << 20;

/// The file they are kept in.
pub(super) struct Marks {
    file: PathBuf,
    writing: Mutex<Writing>,
}

struct Writing {
    /// What the file should have.
    wanted: String,
    /// A thread writes it.
    busy: bool,
}

fn text_of(bad: &BadFiles) -> String {
    let one = |(path, k): (&String, &Known)| {
        let wanted = (k.bad || k.software) && !path.contains("://");
        let stamp = k.stamp.filter(|_| wanted)?;
        let at = stamp.modified?.duration_since(UNIX_EPOCH).ok()?;
        let at = u64::try_from(at.as_nanos()).ok()?;
        Some(json!({
            "path": path, "bytes": stamp.bytes, "modified_ns": at,
            "bad": k.bad, "software": k.software,
        }))
    };
    // (Those marked bad first, where there are too many.)
    let of = |is_bad: bool| bad.files.iter().filter(move |f| f.1.bad == is_bad);
    let kept = of(true).chain(of(false)).filter_map(one).take(KEPT_MAX);
    let kept: Vec<Value> = kept.collect();
    json!({"driver": bad.driver, "files": kept}).to_string()
}

fn files_of(text: &[u8]) -> BadFiles {
    let v: Value = serde_json::from_slice(text).unwrap_or_default();
    let one = |v: &Value| {
        let modified = Duration::from_nanos(v["modified_ns"].as_u64()?);
        let stamp = FileStamp {
            modified: Some(UNIX_EPOCH.checked_add(modified)?),
            bytes: v["bytes"].as_u64()?,
        };
        let known = Known {
            stamp: Some(stamp),
            deaths: VecDeque::new(),
            bad: v["bad"].as_bool()?,
            software: v["software"].as_bool()?,
        };
        Some((v["path"].as_str()?.to_owned(), known))
    };
    let all = v["files"].as_array().into_iter().flatten();
    BadFiles {
        files: all.filter_map(one).take(KEPT_MAX).collect(),
        driver: v["driver"].as_str().unwrap_or_default().to_owned(),
    }
}

impl Marks {
    /// Those kept in `file`, and what keeps them there. (One that can't be read marks
    /// nothing.)
    pub(super) fn read(file: PathBuf) -> (Marks, BadFiles) {
        let text = idn_common::fsutil::read_capped(&file, FILE_MAX).unwrap_or_default();
        let bad = files_of(&text);
        let writing = Mutex::new(Writing {
            wanted: text_of(&bad),
            busy: false,
        });
        (Marks { file, writing }, bad)
    }

    /// Keeps those of `bad`, if they are others than before: written on a thread of its own,
    /// as whoever marks one may hold up a player.
    pub(super) fn keep(self: &Arc<Self>, bad: &BadFiles) {
        let text = text_of(bad);
        let mut w = self.writing.lock_ok();
        if w.wanted == text {
            return;
        }
        w.wanted = text;
        if w.busy {
            return;
        }
        let me = self.clone();
        let writes = std::thread::Builder::new()
            .name("idn-clip-marks".into())
            .spawn(move || me.write());
        w.busy = writes.is_ok();
    }

    /// Writes what is wanted until nothing newer is.
    fn write(&self) {
        let mut text = self.writing.lock_ok().wanted.clone();
        loop {
            if let Err(e) = idn_common::fsutil::write_private(&self.file, text.as_bytes()) {
                idn_open_protocol::log::log(&format!(
                    "switcher: the files marked bad aren't kept: {}: {e}",
                    self.file.display()
                ));
            }
            let mut w = self.writing.lock_ok();
            if w.wanted == text {
                w.busy = false;
                return;
            }
            text.clone_from(&w.wanted);
        }
    }

    /// Whether all that is wanted is written.
    #[cfg(test)]
    fn written(&self) -> bool {
        !self.writing.lock_ok().busy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::{TempDir, wait_for};

    /// A file marked bad is still so for the next switcher in the same folder, until it is
    /// another file; one that isn't marked and an address aren't kept.
    #[test]
    fn a_mark_is_kept_over_a_restart() {
        let dir = TempDir::new("idn-sw-marks");
        let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
        std::fs::write(path("a"), "bad").unwrap();
        std::fs::write(path("b"), "once").unwrap();
        let rule = BadClip::default();
        let start = || {
            let bounds = PictureBounds::default();
            Clips::new(false, true, rule, bounds).kept_in(dir.join("bad-files.json"))
        };
        let clips = start();
        let died = |p: &str, times: u32| {
            for _ in 0..times {
                let died = Died {
                    of: 1,
                    at: Instant::now(),
                    software: true,
                };
                clips.change(|b| b.died(p, stamp_of(p), died, rule));
            }
        };
        let address = "rtsp://me:secret@cam/x";
        died(&path("a"), 3);
        died(&path("b"), 1);
        died(address, 3);
        assert!(clips.is_bad(&path("a")) && clips.is_bad(address));
        let marks = clips.marks.clone().unwrap();
        wait_for("the file", Duration::from_secs(20), || marks.written());
        let text = std::fs::read_to_string(dir.join("bad-files.json")).unwrap();
        assert!(!text.contains("secret"), "{text}");
        let next = start();
        assert!(next.is_bad(&path("a")));
        assert!(!next.is_bad(&path("b")) && !next.is_bad(address));
        std::fs::write(path("a"), "another").unwrap();
        assert!(!next.is_bad(&path("a")), "changed");
    }

    /// That a file needs software is kept too, without a mark, for as long as the graphics
    /// driver is the same.
    #[test]
    fn needing_software_is_kept_over_a_restart() {
        let dir = TempDir::new("idn-sw-marks-soft");
        let path = dir.join("a").to_string_lossy().into_owned();
        std::fs::write(&path, "a").unwrap();
        let rule = BadClip::default();
        let kept = dir.join("bad-files.json");
        let start =
            || Clips::new(false, true, rule, PictureBounds::default()).kept_in(kept.clone());
        let clips = start();
        assert!(clips.in_software([path.clone()]).is_empty());
        for _ in 0..2 {
            let died = Died {
                of: 1,
                at: Instant::now(),
                software: false,
            };
            clips.change(|b| b.died(&path, stamp_of(&path), died, rule));
        }
        let marks = clips.marks.clone().unwrap();
        wait_for("the file", Duration::from_secs(20), || marks.written());
        let next = start();
        assert_eq!(
            next.in_software([path.clone()]),
            std::slice::from_ref(&path)
        );
        assert!(!next.is_bad(&path) && !next.any_bad());
        next.bad.lock_ok().driver_is("another".into());
        let soft = |c: &Clips| c.bad.lock_ok().in_software(&path, Instant::now(), rule);
        assert!(!soft(&next));
    }

    /// Never more than so many are kept, and a damaged file marks nothing.
    #[test]
    fn the_marks_are_bounded() {
        let known = |i: u64| Known {
            stamp: Some(FileStamp {
                modified: Some(UNIX_EPOCH + Duration::from_nanos(i)),
                bytes: i,
            }),
            deaths: VecDeque::new(),
            bad: true,
            software: false,
        };
        let files = (0..KEPT_MAX as u64 + 5).map(|i| (format!("/{i:04}"), known(i)));
        let text = text_of(&BadFiles {
            files: files.collect(),
            driver: "one \"b\"".into(),
        });
        let back = files_of(text.as_bytes());
        assert_eq!(back.files.len(), KEPT_MAX);
        assert_eq!(back.files["/0007"].stamp, known(7).stamp);
        assert_eq!(back.driver, "one \"b\"");
        assert_eq!(text_of(&back), text);
        assert!(files_of(b"{\"files\": [").files.is_empty());
        assert!(files_of(b"{\"files\": [{\"path\": 1}]}").files.is_empty());
    }
}
