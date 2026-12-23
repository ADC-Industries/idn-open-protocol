//! The rules for the path of a file in a place or a folder ([`crate::Place`]): the one set
//! every part of IDN that lists, copies or brings back files goes by.
//!
//! A path is names joined by `/`, from the folder it is in. Two questions are asked of
//! one:
//! - whether it is a path at all, anywhere ([`is_path`]): what a bucket or a share is
//!   asked for;
//! - whether it stays inside a folder of this machine ([`is_safe`]) and this system can
//!   hold its names ([`check_here`]): asked before it is joined to one ([`local`]).

use crate::place::{Trouble, told};
use std::io;
use std::path::{Path, PathBuf};

/// Whether `path` names a file or folder in a place: names joined by `/`, none empty, `.`
/// or `..`, with no `\` and no NUL in them.
pub fn is_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

/// Whether `path` stays inside the folder of this machine it is joined to: [`is_path`],
/// and on Windows no part that begins as a drive (`C:`, `C:x`: joined to a folder it
/// leaves it; elsewhere a plain name).
pub fn is_safe(path: &str) -> bool {
    is_safe_on(path, cfg!(windows))
}

fn is_safe_on(path: &str, windows: bool) -> bool {
    let drive = |p: &str| {
        let b = p.as_bytes();
        b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()
    };
    is_path(path) && !(windows && path.split('/').any(drive))
}

/// Whether this system can hold a file under each name of `path` (Windows can't hold every
/// name a copy made elsewhere may have: `a?b`, `CON`, a name ending in a dot).
fn fits_on(path: &str, windows: bool) -> bool {
    !windows || path.split('/').all(windows_takes)
}

/// Whether Windows takes `name` as a file's name, and keeps it as it is.
fn windows_takes(name: &str) -> bool {
    let refused = |c: char| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*');
    if name.contains(refused) || name.ends_with(['.', ' ']) {
        return false;
    }
    // (A device's name, whatever ending follows it.)
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    let numbered = |device: &str| {
        stem.strip_prefix(device)
            .is_some_and(|n| n.len() == 1 && n.bytes().all(|b| (b'1'..=b'9').contains(&b)))
    };
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") && !numbered("COM") && !numbered("LPT")
}

/// Whether `path` can be a file in a folder of this machine: [`is_safe`], and names this
/// system can hold. The error (of [`Trouble::BadPath`]) names it and says which.
pub fn check_here(path: &str) -> io::Result<()> {
    check_on(path, cfg!(windows))
}

fn check_on(path: &str, windows: bool) -> io::Result<()> {
    if !is_path(path) {
        Err(told(
            Trouble::BadPath,
            format!("{path}: not a path in the destination"),
        ))
    } else if !is_safe_on(path, windows) || !fits_on(path, windows) {
        Err(told(
            Trouble::BadPath,
            format!("{path}: this system can't hold a file of that name"),
        ))
    } else {
        Ok(())
    }
}

/// The file or folder `path` in the folder `base` of this machine, once [`check_here`] took
/// it.
pub fn local(base: &Path, path: &str) -> io::Result<PathBuf> {
    check_here(path)?;
    Ok(under(base, path))
}

/// [`local`] for a path already known to be one of this machine's (found in the folder, or
/// checked before).
pub fn under(base: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(base.to_owned(), |p, part| p.join(part))
}

/// `a/b` from `a` and `b`, either of which may be empty; no `/` at either end.
pub fn join(a: &str, b: &str) -> String {
    let (a, b) = (a.trim_matches('/'), b.trim_matches('/'));
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_owned(),
        (_, true) => a.to_owned(),
        _ => format!("{a}/{b}"),
    }
}

/// `path` as its folder ("" the top) and its name there.
pub(crate) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each path: whether it is one anywhere, stays inside a folder on Windows, and has
    /// names Windows can hold.
    #[test]
    fn the_rules_as_a_table() {
        for (path, anywhere, safe, held) in [
            ("a.txt", true, true, true),
            ("songs/b é+#.txt", true, true, true),
            (".library/index.cbor", true, true, true),
            ("...", true, true, false),
            ("", false, false, false),
            ("/abs", false, false, false),
            ("a/", false, false, false),
            ("a//b", false, false, false),
            (".", false, false, false),
            ("./a", false, false, false),
            ("../x", false, false, false),
            ("a/../../x", false, false, false),
            ("a\\b", false, false, false),
            ("a\0b", false, false, false),
            // A drive, at any place in the path.
            ("C:", true, false, false),
            ("C:x", true, false, false),
            ("C:/x", true, false, false),
            ("songs/c:/x", true, false, false),
            ("Sunday/a:b.mp4", true, false, false),
            // Inside the folder, but no name of a file there.
            ("take:1.wav", true, true, false),
            ("why?.txt", true, true, false),
            ("CON", true, true, false),
            ("a/nul.txt", true, true, false),
            ("com1", true, true, false),
            ("com10", true, true, true),
            ("console.log", true, true, true),
            ("ends.", true, true, false),
            ("ends /x", true, true, false),
        ] {
            assert_eq!(is_path(path), anywhere, "{path:?}");
            assert_eq!(is_safe_on(path, false), anywhere, "{path:?}");
            assert_eq!(check_on(path, false).is_ok(), anywhere, "{path:?}");
            assert_eq!(is_safe_on(path, true), safe, "{path:?} on Windows");
            assert_eq!(check_on(path, true).is_ok(), held, "{path:?} on Windows");
        }
        let e = check_on("songs/why?.txt", true).unwrap_err();
        assert_eq!(crate::place::trouble(&e), Trouble::BadPath);
        assert!(e.to_string().contains("songs/why?.txt"), "{e}");
    }

    #[test]
    fn joined_to_a_folder_a_path_stays_in_it() {
        let base = Path::new("/srv/media");
        assert_eq!(
            local(base, "songs/a.wav").unwrap(),
            Path::new("/srv/media").join("songs").join("a.wav")
        );
        for bad in ["", "../x", "/etc/passwd", "a//b", "a\\b"] {
            assert_eq!(
                local(base, bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad:?}"
            );
        }
        assert_eq!(join("a/", "/b/c"), "a/b/c");
        assert_eq!(join("", "b"), "b");
        assert_eq!(join("a", ""), "a");
        assert_eq!(split("a/b/c"), ("a/b", "c"));
        assert_eq!(split("c"), ("", "c"));
    }
}
