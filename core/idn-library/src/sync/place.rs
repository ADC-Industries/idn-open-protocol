//! The shared place campuses sync through, and a plain folder as one.

use super::*;

/// A shared place: where campuses leave their changes and files for each other. Paths
/// are relative to the place, `/` between folders.
pub trait Place: Send + Sync {
    /// Writes `data` as the file at `path` (whole, or not at all).
    fn put(&self, path: &str, data: &[u8]) -> io::Result<()>;
    /// The file at `path`; `None` when there is none.
    fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>>;
    /// The names in folder `dir` (a missing folder: none).
    fn list(&self, dir: &str) -> io::Result<Vec<String>>;
    /// Whether there is a file at `path`.
    fn exists(&self, path: &str) -> io::Result<bool>;
    /// Copies the local file `local` to `path`.
    fn upload(&self, local: &Path, path: &str) -> io::Result<()>;
    /// Copies the file at `path` to the local file `local`.
    fn download(&self, path: &str, local: &Path) -> io::Result<()>;
    /// Whether this is inside the hours the place may be used in (always, without hours).
    fn in_hours(&self) -> bool {
        true
    }
    /// The library is closing: a transfer under way ends soon (with an error), and so does
    /// any after it.
    fn cancel(&self) {}
}

/// A plain folder as the place (a share on site, or a test's folder).
pub struct FolderPlace {
    pub(super) root: PathBuf,
    pub(super) cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl FolderPlace {
    pub fn new(root: impl Into<PathBuf>) -> FolderPlace {
        FolderPlace {
            root: root.into(),
            cancelled: Arc::default(),
        }
    }

    /// One that ends its transfers when `flag` is set (a library's closing).
    pub(super) fn cancelled_by(mut self, flag: Arc<std::sync::atomic::AtomicBool>) -> FolderPlace {
        self.cancelled = flag;
        self
    }

    /// Copies `from` to `to` a piece at a time, ending at [`Place::cancel`] (a big file
    /// on a slow share doesn't hold up the library's closing).
    pub(super) fn copy(&self, from: &Path, to: &Path) -> io::Result<()> {
        use std::io::{Read as _, Write as _};
        let mut r = std::fs::File::open(from)?;
        let mut w = std::fs::File::create(to)?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the library is closing",
                ));
            }
            let n = r.read(&mut buf)?;
            if n == 0 {
                return w.flush();
            }
            w.write_all(&buf[..n])?;
        }
    }

    pub(super) fn at(&self, path: &str) -> io::Result<PathBuf> {
        if path.split('/').any(|p| p == ".." || p == ".") || path.starts_with('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a path in the place",
            ));
        }
        Ok(self.root.join(path))
    }
}

impl Place for FolderPlace {
    fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
        idn_common::fsutil::write_atomic(&self.at(path)?, data)
    }

    fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.at(path)?) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        let rd = match std::fs::read_dir(self.at(dir)?) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut names = Vec::new();
        for e in rd {
            let n = e?.file_name().to_string_lossy().into_owned();
            // (Files on their way in: not there yet.)
            if !n.starts_with('.') {
                names.push(n);
            }
        }
        names.sort();
        Ok(names)
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        Ok(self.at(path)?.is_file())
    }

    fn upload(&self, local: &Path, path: &str) -> io::Result<()> {
        let to = self.at(path)?;
        if let Some(d) = to.parent() {
            std::fs::create_dir_all(d)?;
        }
        let part = to.with_file_name(format!(
            ".{}.part",
            to.file_name().unwrap_or_default().to_string_lossy()
        ));
        if let Err(e) = self.copy(local, &part) {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        std::fs::rename(&part, &to)
    }

    fn download(&self, path: &str, local: &Path) -> io::Result<()> {
        self.copy(&self.at(path)?, local)
    }

    fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
