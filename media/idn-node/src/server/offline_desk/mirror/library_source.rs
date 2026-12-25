//! The site's library as a mirror's source ([`LibrarySource`]).

use super::puts::{From, TheirCopy};
use super::{READ_WAIT, Remote, Source};
use idn_library::{self as lib, recording};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The site's library as a mirror's source: the recording's files as it lists them, and
/// their bytes by byte ranges of its links (one a file, asked for again when it stops
/// answering).
pub struct LibrarySource {
    library: Arc<lib::Library>,
    /// The recording's library item.
    id: String,
    links: BTreeMap<String, String>,
    finished: bool,
    /// Its length as the library says it (a finished one's).
    seconds: Option<f64>,
}

impl LibrarySource {
    pub fn new(library: Arc<lib::Library>, id: &str) -> Self {
        LibrarySource {
            library,
            id: id.to_owned(),
            links: BTreeMap::new(),
            finished: false,
            seconds: None,
        }
    }

    /// File `file` (a mix version, an edit list or its history) put into the library's
    /// copy of the recording; `None`: taken out of it. `from`: the library's copy it was
    /// made from ([`From`]). The library's copy from then.
    pub fn put(
        &self,
        file: &str,
        bytes: Option<&[u8]>,
        from: From,
    ) -> Result<Option<(u64, u64)>, String> {
        match (bytes, from) {
            (_, Some(was)) => self
                .library
                .recording_change_from(&self.id, file, bytes, was),
            (Some(b), None) => self.library.recording_put(&self.id, file, b).map(|()| None),
            (None, None) => self
                .library
                .recording_take_out(&self.id, file)
                .map(|()| None),
        }
        .map_err(|e| format!("{file}: {e}"))
    }

    /// The library's copy of `file` (a mix version, an edit list or its history) now;
    /// `None`: it has none.
    pub fn copy(&self, file: &str) -> Result<Option<TheirCopy>, String> {
        let v = self
            .library
            .recording(&self.id)
            .map_err(|e| format!("the recording's files: {e}"))?;
        let Some(f) = v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["file"] == file)
        else {
            return Ok(None);
        };
        let stamp = f["bytes"]
            .as_u64()
            .zip(f["mtime_ms"].as_u64())
            .ok_or_else(|| format!("{file}: the library doesn't say which copy it has"))?;
        let url = self
            .library
            .recording_link(&self.id, file)
            .map_err(|e| format!("a link to {file}: {e}"))?;
        // (One byte over the longest this machine can have sent: a longer one differs.)
        let bytes = range(&url, file, 0, recording::PUT_MAX + 1)?;
        Ok(Some((stamp, bytes)))
    }

    /// The library told which edit lists of the recording are `open` on this machine
    /// (again within [`recording::HOLD_FOR`] while they are). The lists held now: each
    /// one's name, the machine it is open on, and whether that is this one.
    pub fn hold(&self, open: &[String]) -> Result<Vec<(String, String, bool)>, String> {
        self.library
            .recording_hold(&self.id, open)
            .map_err(|e| format!("the edit lists open: {e}"))
    }

    /// The link to `file`: the one kept, or (none, or `fresh`) a new one asked for.
    fn link(&mut self, file: &str, fresh: bool) -> Result<String, String> {
        if !fresh && let Some(u) = self.links.get(file) {
            return Ok(u.clone());
        }
        let u = self
            .library
            .recording_link(&self.id, file)
            .map_err(|e| format!("a link to {file}: {e}"))?;
        self.links.insert(file.to_owned(), u.clone());
        Ok(u)
    }
}

/// Up to `len` bytes (at least one asked for) of `file` from byte `from` on, by its link
/// `url`; none when nothing is there from `from` on (yet).
fn range(url: &str, file: &str, from: u64, len: u64) -> Result<Vec<u8>, String> {
    let range = vec![(
        "Range".to_owned(),
        format!("bytes={from}-{}", from + len - 1),
    )];
    match idn_web::httpc::request("GET", url, &range, None, false, READ_WAIT) {
        Ok((206, body)) => Ok(body),
        Ok((416, _)) => Ok(Vec::new()),
        Ok((status, _)) => Err(format!("{file}: the library answered {status}")),
        Err(e) => Err(format!("{file}: {e}")),
    }
}

impl Source for LibrarySource {
    fn files(&mut self) -> Result<Vec<Remote>, String> {
        let v = self
            .library
            .recording(&self.id)
            .map_err(|e| format!("the recording's files: {e}"))?;
        self.finished = !v["recording"]["growing"].as_bool().unwrap_or(false);
        self.seconds = v["recording"]["seconds"].as_f64();
        Ok(v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| {
                Some(Remote {
                    file: f["file"].as_str()?.to_owned(),
                    bytes: f["bytes"].as_u64()?,
                    stamp: f["mtime_ms"].as_u64(),
                })
            })
            .collect())
    }

    fn read(&mut self, file: &str, from: u64, len: u64) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        // (A link that stopped answering, its machine's Node restarted or the link old:
        // a new one asked for, once.)
        let mut last = String::new();
        for fresh in [false, true] {
            let url = self.link(file, fresh)?;
            match range(&url, file, from, len) {
                Ok(body) => return Ok(body),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn finished(&self) -> bool {
        self.finished
    }

    fn seconds(&self) -> Option<f64> {
        self.seconds
    }
}
