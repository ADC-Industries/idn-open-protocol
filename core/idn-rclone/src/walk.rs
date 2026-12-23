//! The one walk of a folder of this machine ([`walk`]): what a copy sends, what a restore
//! finds here and what a folder destination lists are found by the same rules.
//!
//! - Files at any depth, each with its size and time; links and special files are passed
//!   over.
//! - A name that can't be part of a path ([`crate::path::is_safe`]: not UTF-8, a `\` in it)
//!   doesn't end the walk: the file, or the folder whole, is passed over and told as
//!   [`Found::Odd`].
//! - What vanishes while the walk goes on is no error; a folder that can't be read is.

use crate::path::{is_safe, join};
use crate::place::Entry;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Something a [`walk`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// A file, its path from the folder walked.
    File(Entry),
    /// A file, or a folder whole (then ending in `/`), whose name can't be part of a path:
    /// its path as it can be shown.
    Odd(String),
}

/// When the file `m` is of was last changed, in seconds since 1970 (0: before it, or not
/// known).
pub fn modified_of(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Every file under the folder `top`, in no order, given to `each`; an error from it ends
/// the walk and is returned. `enter` is asked for each folder (its path from `top`): one it
/// says no to isn't looked into. A `top` that isn't there is an error of kind `NotFound`.
pub fn walk(
    top: &Path,
    enter: &dyn Fn(&str) -> bool,
    each: &mut dyn FnMut(Found) -> io::Result<()>,
) -> io::Result<()> {
    let about =
        |at: &Path, e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", at.display()));
    let mut todo: Vec<(PathBuf, String)> = vec![(top.to_owned(), String::new())];
    while let Some((at, rel)) = todo.pop() {
        let entries = match std::fs::read_dir(&at) {
            Ok(e) => e,
            // (A folder deleted since its parent was read.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && !rel.is_empty() => continue,
            Err(e) => return Err(about(&at, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| about(&at, e))?;
            let name = entry.file_name();
            let path = join(&rel, &name.to_string_lossy());
            let good = name.to_str().is_some() && is_safe(&path);
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !enter(&path) {
                    continue;
                }
                if good {
                    todo.push((entry.path(), path));
                } else {
                    each(Found::Odd(format!("{path}/")))?;
                }
            } else if kind.is_file() {
                if !good {
                    each(Found::Odd(path))?;
                    continue;
                }
                let Ok(m) = entry.metadata() else {
                    continue;
                };
                each(Found::File(Entry {
                    path,
                    size: m.len(),
                    modified: modified_of(&m),
                }))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn put(root: &Path, rel: &str, body: &str, modified: u64) {
        let p = crate::path::under(root, rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(modified))
            .unwrap();
    }

    fn all(root: &Path, enter: &dyn Fn(&str) -> bool) -> (Vec<Entry>, Vec<String>) {
        let (mut files, mut odd) = (Vec::new(), Vec::new());
        walk(root, enter, &mut |f| {
            match f {
                Found::File(e) => files.push(e),
                Found::Odd(p) => odd.push(p),
            }
            Ok(())
        })
        .unwrap();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        odd.sort();
        (files, odd)
    }

    #[test]
    fn files_at_any_depth_with_sizes_and_times() {
        let d = idn_common::testing::TempDir::new("walk-files");
        put(&d, "a.txt", "one", 1_000);
        put(&d, "songs/deep/b.txt", "three", 2_000);
        put(&d, "left/c.txt", "x", 3_000);
        let (files, odd) = all(&d, &|p| p != "left");
        let entry = |path: &str, size, modified| Entry {
            path: path.into(),
            size,
            modified,
        };
        assert_eq!(
            files,
            [
                entry("a.txt", 3, 1_000),
                entry("songs/deep/b.txt", 5, 2_000)
            ]
        );
        assert!(odd.is_empty());
        // One that isn't there; an error from the caller ends the walk.
        let e = walk(&d.join("none"), &|_| true, &mut |_| Ok(())).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let mut n = 0;
        let e = walk(&d, &|_| true, &mut |_| {
            n += 1;
            Err(io::Error::other("enough"))
        })
        .unwrap_err();
        assert_eq!((e.to_string().as_str(), n), ("enough", 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn odd_names_are_told_and_links_passed_over() {
        use std::os::unix::ffi::OsStrExt as _;
        let odd_name = |b: &[u8]| std::ffi::OsStr::from_bytes(b).to_owned();
        let d = idn_common::testing::TempDir::new("walk-odd");
        put(&d, "a.txt", "one", 1_000);
        put(&d, "songs/z.txt", "last", 1_000);
        std::fs::write(d.join("songs").join(odd_name(b"caf\xe9.wav")), "x").unwrap();
        std::fs::write(d.join("a\\b.txt"), "x").unwrap();
        std::fs::create_dir_all(d.join(odd_name(b"\xff"))).unwrap();
        std::fs::write(d.join(odd_name(b"\xff")).join("in.txt"), "x").unwrap();
        std::os::unix::fs::symlink(d.join("a.txt"), d.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(d.join("songs"), d.join("more")).unwrap();
        let (files, odd) = all(&d, &|_| true);
        let paths: Vec<&str> = files.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "songs/z.txt"]);
        assert_eq!(odd, ["a\\b.txt", "songs/caf\u{fffd}.wav", "\u{fffd}/"]);
    }
}
