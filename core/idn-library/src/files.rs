//! Files from the library: thumbnails, preview copies, fetches, play links and recordings.

use super::*;
use idn_open_protocol::channel::{FileInfo, FileSink};

impl Library {
    /// Item `id`'s thumbnail (JPEG).
    pub fn thumbnail(&self, id: &str) -> io::Result<Vec<u8>> {
        self.ask(kinds::THUMB, id.as_bytes())
    }

    /// A link to play item `id`'s preview copy (a small MP4 for scrubbing; its state is
    /// the item's [`Item::proxy`]) straight off the library, with byte ranges as
    /// [`link`](Self::link)'s, good for [`LINK_LIFE`]. An error when it has none (yet), and
    /// from a library a program serves itself without links (that program serves its
    /// copies itself; [`server::LibraryServer::serve_links`]).
    pub fn proxy_link(&self, id: &str) -> io::Result<String> {
        let v = self.ask_json(kinds::PROXY, id.as_bytes())?;
        const NO_LINK: &str = "no link: the program serving this library serves no links (it serves its preview copies itself)";
        v["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other(NO_LINK))
    }

    /// Fetches item `id`'s preview copy to the file `to` as [`fetch`](Self::fetch) does an
    /// item: the way to it from any library, one a program serves itself too (which gives
    /// no [`proxy_link`](Self::proxy_link)). An error when the item has none (yet).
    pub fn proxy_fetch(
        &self,
        id: &str,
        to: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        self.fetch_as(&format!("{PROXY_PREFIX}{id}"), to, progress)
    }

    /// Fetches item `id` to the file `to` (its folder made), resuming what an earlier
    /// fetch left (`to.part`) and checking it whole. A connection that breaks while the bytes
    /// come is tried once more, from there. `progress` gets (bytes, total). The library's
    /// listened-to log names the user of the site token
    /// ([`set_admin_token`](Self::set_admin_token)).
    pub fn fetch(&self, id: &str, to: &Path, progress: &mut dyn FnMut(u64, u64)) -> io::Result<()> {
        self.fetch_as(&format!("{FILE_PREFIX}{id}"), to, progress)
    }

    /// As [`fetch`](Self::fetch), until `stop` says so (asked as the bytes come, every
    /// 250 ms at most): an error then, what came kept for the next fetch to resume.
    pub fn fetch_until(
        &self,
        id: &str,
        to: &Path,
        stop: &(dyn Fn() -> bool + Sync),
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        let mut sink = Stoppable {
            inner: PathSink::new(to),
            stop,
            asked: None,
        };
        self.fetch_into(&format!("{FILE_PREFIX}{id}"), &mut sink, progress)
    }

    /// Fetches the file behind the channel file id `id` to `to`.
    pub(super) fn fetch_as(
        &self,
        id: &str,
        to: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        self.fetch_into(id, &mut PathSink::new(to), progress)
    }

    /// The file behind `id` into `sink`. A way that breaks once the library has answered is
    /// tried once more, after the bytes that came.
    fn fetch_into(
        &self,
        id: &str,
        sink: &mut dyn FileSink,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        let mut sink = Watched {
            inner: sink,
            begun: false,
            failed: false,
        };
        match self.fetch_once(id, &mut sink, progress) {
            Err(e) if sink.broke_off(&e) => self.fetch_once(id, &mut sink, progress),
            r => r,
        }
    }

    fn fetch_once(
        &self,
        id: &str,
        sink: &mut dyn FileSink,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        let token = self.admin_token.lock_ok().clone();
        let token = token.as_deref();
        match &self.way {
            Way::Channel(c) => c
                .fetch_for(&self.host, id, token, sink, progress)
                .map(|_| ()),
            Way::Streams(s) => s.fetch(id, token, sink, progress),
        }
    }

    /// Fetches items `ids` into `dir` ahead of time (a playlist for today): each as its
    /// file's name; one already there with the item's bytes (its size and, once the library
    /// has it, its SHA-256) is left as it is. Items of one name in different folders: the
    /// first as that name, the others as `NAME (ID).EXT`. Each item's file, or why it
    /// couldn't be fetched. `progress` gets (item, bytes, total). A program that keeps
    /// what it fetched, and follows the library, uses a [`cache::Cache`].
    pub fn prefetch(
        &self,
        ids: &[String],
        dir: &Path,
        progress: &mut dyn FnMut(&str, u64, u64),
    ) -> Vec<(String, io::Result<PathBuf>)> {
        let cat = self.catalog();
        // (The names given in this call, and to which item: two items of one name once shared
        // the file, the second's bytes under the first's answer.)
        let mut named: BTreeMap<String, String> = BTreeMap::new();
        ids.iter()
            .map(|id| {
                let r = (|| {
                    let cat = cat
                        .as_ref()
                        .map_err(|e| io::Error::new(e.kind(), e.to_string()))?;
                    let item = cat
                        .item(id)
                        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such item"))?;
                    // A name from another machine's catalog: only one that stays in `dir`.
                    if !safe_name(item.name()) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the catalog names a file outside the library",
                        ));
                    }
                    let first = named
                        .entry(item.name().to_lowercase())
                        .or_insert_with(|| item.id.clone());
                    let to = dir.join(if *first == item.id {
                        item.name().to_owned()
                    } else {
                        name_with_id(item.name(), &item.id)
                    });
                    let same = std::fs::metadata(&to).is_ok_and(|m| m.len() == item.size)
                        && item.sha256.as_ref().is_none_or(|sha| {
                            index::sha256_of(&to, 0).is_ok_and(|s| s.eq_ignore_ascii_case(sha))
                        });
                    if same {
                        return Ok(to);
                    }
                    self.fetch(id, &to, &mut |n, t| progress(id, n, t))?;
                    Ok(to)
                })();
                (id.clone(), r)
            })
            .collect()
    }

    /// A link to play item `id` straight off the library (any player opens it and seeks
    /// in it), good for [`LINK_LIFE`]. The library's listened-to log names the user of the
    /// site token ([`set_admin_token`](Self::set_admin_token)).
    pub fn link(&self, id: &str) -> io::Result<String> {
        // (As JSON: only that carries the token.)
        let ask = json!({ "id": id }).to_string();
        let v = self.ask_json(kinds::LINK, ask.as_bytes())?;
        v["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("no link"))
    }

    /// Recording `id`'s facts as the catalog's item has them ([`Item::recording`]), with
    /// its files: `{"id", "path", "recording", "files": [{"file", "bytes"}]}`.
    pub fn recording(&self, id: &str) -> io::Result<Value> {
        self.ask_json(kinds::RECORDING, json!({ "id": id }).to_string().as_bytes())
    }

    /// Recording `id`'s files, by their path in it, with their bytes (the desk's tracks,
    /// `session.json`, `markers.json`…).
    pub fn recording_files(&self, id: &str) -> io::Result<Vec<(String, u64)>> {
        let v = self.recording(id)?;
        Ok(v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| Some((f["file"].as_str()?.to_owned(), f["bytes"].as_u64()?)))
            .collect())
    }

    /// A link to play file `file` of recording `id` (its path in the recording, as
    /// [`recording_files`](Self::recording_files) lists it) straight off the library,
    /// with byte ranges as [`link`](Self::link)'s, good for [`LINK_LIFE`].
    pub fn recording_link(&self, id: &str, file: &str) -> io::Result<String> {
        let v = self.ask_json(
            kinds::RECORDING_LINK,
            json!({"id": id, "file": file}).to_string().as_bytes(),
        )?;
        v["url"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("no link"))
    }

    /// Recording `id` described for a browser's player ([`kinds::RECORDING_PLAY`],
    /// [`crate::play`]): `mode` `"tracks"` (none: the same) or `"mix"`, `per_s` the
    /// waveforms' density in its links (none: the library's). Its links (its segments',
    /// its waveforms') are good for [`LINK_LIFE`] and fetched over HTTP by the page.
    pub fn recording_play(
        &self,
        id: &str,
        mode: Option<&str>,
        per_s: Option<u32>,
    ) -> io::Result<Value> {
        let mut v = json!({ "id": id });
        if let Some(m) = mode {
            v["mode"] = json!(m);
        }
        if let Some(p) = per_s {
            v["per_s"] = json!(p);
        }
        self.ask_json(kinds::RECORDING_PLAY, v.to_string().as_bytes())
    }

    /// The waveform of track `track` (its id in [`recording_play`](Self::recording_play)'s
    /// description, or `"mix"`) of recording `id` at `per_s` pairs a second (none: the
    /// library's): `{"per_s", "pairs"}` as the browser's player takes it
    /// ([`kinds::RECORDING_PEAKS`]).
    pub fn recording_peaks(&self, id: &str, track: &str, per_s: Option<u32>) -> io::Result<Value> {
        let mut v = json!({"id": id, "track": track});
        if let Some(p) = per_s {
            v["per_s"] = json!(p);
        }
        self.ask_json(kinds::RECORDING_PEAKS, v.to_string().as_bytes())
    }

    /// Fetches file `file` of recording `id` to the file `to`, as [`fetch`](Self::fetch)
    /// does an item's (resumed, checked).
    pub fn recording_fetch(
        &self,
        id: &str,
        file: &str,
        to: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        self.fetch(&format!("{id}/{file}"), to, progress)
    }

    /// Puts file `file` with `bytes` into recording `id`: only a mix version's file
    /// (`mix.NAME.jsonl`, [`recording::mix_file`]) or an edit list's or its history's
    /// ([`recording::edit_file`]) of at most [`recording::PUT_MAX`] bytes; it replaces
    /// one of that name whole.
    pub fn recording_put(&self, id: &str, file: &str, bytes: &[u8]) -> io::Result<()> {
        self.recording_change(id, file, Some(bytes), None).map(drop)
    }

    /// As [`recording_put`](Self::recording_put) (`bytes`) or
    /// [`recording_take_out`](Self::recording_take_out) (none), only when the recording
    /// has the copy `was` of the file now (its bytes and time as
    /// [`recording`](Self::recording) lists them; `None`: no such file): refused with
    /// [`recording::CHANGED_SINCE`] otherwise. The copy it has from now.
    pub fn recording_change_from(
        &self,
        id: &str,
        file: &str,
        bytes: Option<&[u8]>,
        was: Option<(u64, u64)>,
    ) -> io::Result<Option<(u64, u64)>> {
        self.recording_change(id, file, bytes, Some(was))
    }

    /// Says which edit lists of recording `id` this machine has open now (`open`; said
    /// again within [`recording::HOLD_FOR`] while it has), and answers every list held:
    /// its name, the machine it is open on, and whether that is this one
    /// ([`kinds::RECORDING_HOLD`]).
    pub fn recording_hold(
        &self,
        id: &str,
        open: &[String],
    ) -> io::Result<Vec<(String, String, bool)>> {
        let v = self.ask_json(
            kinds::RECORDING_HOLD,
            json!({"id": id, "open": open}).to_string().as_bytes(),
        )?;
        Ok(v["held"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| {
                Some((
                    h["name"].as_str()?.to_owned(),
                    h["by"].as_str().unwrap_or("").to_owned(),
                    h["mine"] == true,
                ))
            })
            .collect())
    }

    /// Takes the mix version or edit list file `file` out of recording `id` at the
    /// library (one stored in the library that its operator now keeps on a machine only,
    /// or deleted).
    pub fn recording_take_out(&self, id: &str, file: &str) -> io::Result<()> {
        self.recording_change(id, file, None, None).map(drop)
    }

    pub(super) fn recording_change(
        &self,
        id: &str,
        file: &str,
        bytes: Option<&[u8]>,
        was: Option<Option<(u64, u64)>>,
    ) -> io::Result<Option<(u64, u64)>> {
        let remove = bytes.is_none();
        let bytes = bytes.unwrap_or_default();
        // (Said here too: a file that can't be taken isn't sent.)
        recording::put_ok(file, bytes.len() as u64)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let mut ask = json!({"id": id, "file": file});
        if remove {
            ask["remove"] = json!(true);
        }
        if let Some(was) = was {
            ask["was"] = was.map_or(Value::Null, |(b, ms)| json!({"bytes": b, "mtime_ms": ms}));
        }
        let head = self.with_token(ask.to_string().as_bytes()).into_owned();
        let mut payload = Vec::with_capacity(head.len() + 1 + bytes.len());
        payload.extend_from_slice(&head);
        payload.push(b'\n');
        payload.extend_from_slice(bytes);
        match self
            .way
            .request(&self.host, kinds::RECORDING_PUT, &payload, PUT_WAIT)?
        {
            Reply::Ok(b) => Ok(serde_json::from_slice::<Value>(&b)
                .ok()
                .and_then(|v| v["bytes"].as_u64().zip(v["mtime_ms"].as_u64()))),
            no => Self::answered(no).map(|_| None),
        }
    }
}

/// File name `name` with `id` before its ending: `NAME (ID).EXT`.
fn name_with_id(name: &str, id: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, end)) if !stem.is_empty() => format!("{stem} ({id}).{end}"),
        _ => format!("{name} ({id})"),
    }
}

/// A file being fetched, and how far that got ([`Library::fetch_into`]).
struct Watched<'a> {
    inner: &'a mut dyn FileSink,
    /// The library answered: its bytes were to come.
    begun: bool,
    /// The file here failed (its disk, its check, a stop), not the way to the library.
    failed: bool,
}

impl Watched<'_> {
    fn noted<T>(&mut self, r: io::Result<T>) -> io::Result<T> {
        self.failed |= r.is_err();
        r
    }

    /// Whether the fetch that ended with `e` broke off on its way, and so may go on. (Not one
    /// whose bytes were wrong.)
    fn broke_off(&self, e: &io::Error) -> bool {
        self.begun && !self.failed && e.kind() != io::ErrorKind::InvalidData
    }
}

impl FileSink for Watched<'_> {
    fn held(&mut self) -> io::Result<Option<(u64, String)>> {
        let r = self.inner.held();
        self.noted(r)
    }

    fn restart(&mut self) -> io::Result<()> {
        let r = self.inner.restart();
        self.noted(r)
    }

    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        self.begun = true;
        let r = self.inner.begin(info);
        self.noted(r)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let r = self.inner.write(data);
        self.noted(r)
    }

    fn finish(&mut self, info: &FileInfo) -> io::Result<()> {
        let r = self.inner.finish(info);
        self.noted(r)
    }
}

/// A file being fetched until `stop` says so ([`Library::fetch_until`]).
struct Stoppable<'a> {
    inner: PathSink,
    stop: &'a (dyn Fn() -> bool + Sync),
    /// When `stop` was last asked.
    asked: Option<Instant>,
}

impl FileSink for Stoppable<'_> {
    fn held(&mut self) -> io::Result<Option<(u64, String)>> {
        // (Before a connection is made, each time.)
        if (self.stop)() {
            return Err(io::Error::other("the fetch was stopped"));
        }
        self.inner.held()
    }

    fn restart(&mut self) -> io::Result<()> {
        self.inner.restart()
    }

    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        self.inner.begin(info)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if self
            .asked
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(250))
        {
            if (self.stop)() {
                return Err(io::Error::other("the fetch was stopped"));
            }
            self.asked = Some(Instant::now());
        }
        self.inner.write(data)
    }

    fn finish(&mut self, info: &FileInfo) -> io::Result<()> {
        self.inner.finish(info)
    }
}
