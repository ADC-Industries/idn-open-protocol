//! A finished recording's folder moved between its places (§M.34): renamed when both are
//! on one file system, else copied, checked file by file, and only then the old one
//! deleted. The copy is marked growing while it is made, so the library leaves it alone.

use std::io;
use std::path::{Path, PathBuf};

/// Folders inside a recording followed, at most this deep.
const DEPTH_MAX: usize = 8;

/// Moves the recording in `from` to `to` (which must not exist; its parent is made).
pub fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    if to.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is there already", to.display()),
        ));
    }
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // (Another file system, or a rename refused: copied.)
    let copied = copy_checked(from, to);
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(to);
        return Err(e);
    }
    std::fs::remove_dir_all(from).map_err(|e| {
        idn_common::err::other(format_args!(
            "copied to {}, but {} couldn't be removed: {e}",
            to.display(),
            from.display()
        ))
    })
}

/// `from` copied whole into a new `to`, marked growing until each file's size is checked.
fn copy_checked(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir(to)?;
    idn_library::recording::mark_growing(to)?;
    let mut files = Vec::new();
    copy_tree(from, to, 0, &mut files)?;
    for (a, b) in &files {
        let (x, y) = (std::fs::metadata(a)?.len(), std::fs::metadata(b)?.len());
        if x != y {
            return Err(idn_common::err::other(format_args!(
                "{}: {y} bytes copied of {x}",
                b.display()
            )));
        }
    }
    idn_common::fsutil::sync_dir(to)?;
    idn_library::recording::clear_growing(to)
}

/// The files under `from` copied to `to` (each pair noted in `files`), folders made.
fn copy_tree(
    from: &Path,
    to: &Path,
    depth: usize,
    files: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    if depth > DEPTH_MAX {
        return Err(idn_common::err::invalid_data(format_args!(
            "{}: folders too deep",
            from.display()
        )));
    }
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (a, b) = (e.path(), to.join(e.file_name()));
        let kind = e.file_type()?;
        if kind.is_dir() {
            std::fs::create_dir(&b)?;
            copy_tree(&a, &b, depth + 1, files)?;
        } else if e.file_name() != idn_library::recording::LOCK {
            std::fs::copy(&a, &b)?;
            idn_common::fsutil::sync_file(&b)?;
            files.push((a, b));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copied (as across file systems), every file the same size, the copy's growing mark
    /// gone, the old folder gone; a name taken refused.
    #[test]
    fn copied_checked_then_removed() {
        let d = idn_common::testing::TempDir::new("mixer-move");
        let from = d.join("a").join("Take");
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::write(from.join("01 Vox.wav"), vec![7u8; 1000]).unwrap();
        std::fs::write(from.join("sub").join("x.json"), b"{}").unwrap();
        std::fs::create_dir_all(d.join("b")).unwrap();
        let to = d.join("b").join("Take");
        copy_checked(&from, &to).unwrap();
        assert_eq!(std::fs::read(to.join("01 Vox.wav")).unwrap().len(), 1000);
        assert_eq!(std::fs::read(to.join("sub").join("x.json")).unwrap(), b"{}");
        assert!(!to.join(idn_library::recording::LOCK).exists());
        std::fs::remove_dir_all(&to).unwrap();
        move_dir(&from, &to).unwrap();
        assert!(!from.exists() && to.join("01 Vox.wav").is_file());
        std::fs::create_dir_all(&from).unwrap();
        assert!(move_dir(&to, &from).is_err(), "the name is taken");
        assert!(to.is_dir(), "left where it was");
    }
}
