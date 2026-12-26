//! Preview copies, thumbnails and play links made or served here.

use super::*;

impl LibraryServer {
    /// Makes the preview copies of this library's videos here (`on`), as IDN Data does for
    /// the IDN Node's library ([`crate::proxy`]): for a library a program serves itself,
    /// with no IDN Data. One at a time on a thread of its own, at the lowest priority,
    /// with the library's settings ([`set_previews`](Self::set_previews)); a copy under
    /// way is stopped when this library closes, and made again at the next start. FFmpeg's
    /// `ffmpeg` is used from IDN's programs folder (`idn_common::paths::set_programs_dir`),
    /// else the system's; a video's facts come from the prober
    /// ([`set_prober`](Self::set_prober)), else from FFmpeg's `ffprobe` (then also the
    /// prober, the facts listed in the catalog). An item IDN Data has looked at is left to
    /// it. Off: none made from now (those made stay until their item goes or changes).
    ///
    /// An error names the program missing (or an `ffmpeg` without an H.264 encoder):
    /// copies stay on, and none is attempted until it is there (looked for again every
    /// [`RESCAN_EVERY`]); [`space`](Self::space)'s `previews` says so meanwhile (`"error"`).
    pub fn make_previews(self: &Arc<Self>, on: bool) -> Result<(), String> {
        self.previews.previews_on.store(on, Ordering::Relaxed);
        if !on {
            *self.previews.previews_waiting.lock_ok() = None;
            if let Some(c) = self.previews.copies.get() {
                c.clear();
                c.wake();
            }
            return Ok(());
        }
        let copies = self
            .previews
            .copies
            .get_or_init(|| Arc::new(Copies::new(&self.dir, self.work.stop.clone())))
            .clone();
        {
            let mut w = self.previews.previews_worker.lock_ok();
            if w.is_none() {
                let (weak, c) = (Arc::downgrade(self), copies.clone());
                *w = Some(
                    std::thread::Builder::new()
                        .name("idn-library-previews".into())
                        .spawn(move || {
                            let stop = match weak.upgrade() {
                                Some(s) => s.work.stop.clone(),
                                None => return,
                            };
                            kept_running("preview copies", &stop, || {
                                previews_loop(weak.clone(), c.clone());
                            });
                        })
                        .map_err(|e| format!("preview copies: {e}"))?,
                );
            }
        }
        // (The programs looked for now, so the caller hears at once what is missing.)
        let ready = self.previews_ready(&copies);
        self.previews.previews_replan.store(true, Ordering::Relaxed);
        copies.wake();
        ready
    }

    /// Whether this library makes its preview copies here
    /// ([`make_previews`](Self::make_previews)): `None` not; `Some(Err(why))` on but waiting
    /// for a program, named.
    pub fn preview_maker(&self) -> Option<Result<(), String>> {
        self.previews.previews_on.load(Ordering::Relaxed).then(|| {
            match &*self.previews.previews_waiting.lock_ok() {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        })
    }

    /// Item `id`'s preview copy (MP4), when it has one: to serve it (a program serving its
    /// own library without [`serve_links`](Self::serve_links) gives no play links;
    /// [`crate::proxy::file_answer`] answers a `GET` or `HEAD` of it with byte ranges).
    /// Made here or by IDN Data alike. One made here said ready but not there
    /// ([`make::ready_but_gone`]) is no longer told ready, and is made again.
    pub fn preview_file(&self, id: &str) -> Option<PathBuf> {
        let id = self.index.lock_ok().get(id)?.id.clone();
        let made_here = self
            .known
            .facts
            .lock_ok()
            .get(&id)
            .map(|(_, _, f)| f["proxy"].clone());
        if made_here.is_some_and(|p| make::ready_but_gone(&self.dir, &id, &p)) {
            self.copy_gone(&id);
            return None;
        }
        Some(crate::proxy_file(&self.dir, &id)).filter(|p| p.is_file())
    }

    /// Item `id`'s copy made here, said ready but not there: its state cleared (not told
    /// ready in the catalog) and the copies planned again now, so it is made again.
    pub(super) fn copy_gone(&self, id: &str) {
        // (With the library's disk away no copy is there, and none is lost.)
        if self.away() {
            return;
        }
        {
            let mut facts = self.known.facts.lock_ok();
            let Some((_, _, f)) = facts.get_mut(id) else {
                return;
            };
            if f["proxy"]["state"] != "ready" {
                return;
            }
            f["proxy"] = Value::Null;
        }
        self.work.facts_changed();
        {
            let mut ix = self.index.lock_ok();
            ix.note_changed(id);
            self.touched(&ix);
        }
        if let Some(c) = self.previews.copies.get() {
            self.previews.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
    }

    /// Whether FFmpeg's programs are to be looked for on this machine; else what is said when
    /// they aren't there (a test's, on any machine).
    #[cfg(test)]
    fn programs_looked_for(&self) -> Result<(), String> {
        if self.work.no_programs.load(Ordering::Relaxed) {
            return Err(idn_common::ffmpeg::Program::Ffmpeg.missing().into());
        }
        Ok(())
    }

    #[cfg(not(test))]
    fn programs_looked_for(&self) -> Result<(), String> {
        Ok(())
    }

    /// Whether copies can be made here now: the programs they need there (none for a
    /// stand-in), the `ffprobe` prober given when the host gave none. Why not kept for
    /// [`space`](Self::space).
    pub(super) fn previews_ready(&self, copies: &Copies) -> Result<(), String> {
        let own = self.known.prober.lock_ok().is_some();
        let r = if copies.stand_in() {
            Ok(())
        } else {
            self.programs_looked_for()
                .and_then(|()| make::can_make(!own))
        };
        if r.is_ok() && !own {
            self.set_prober(Arc::new(make::probe));
        }
        *self.previews.previews_waiting.lock_ok() = r.as_ref().err().cloned();
        r
    }

    /// The videos handed to `copies`, by the prober's facts (with the states of copies
    /// made here, those said ready but not there forgotten first in `store`, to be made
    /// again); those IDN Data has looked at left out (its copies are its own).
    pub(super) fn plan_previews(&self, copies: &Copies, store: &dyn CopyStore) {
        let meta = self.meta();
        let mut known: BTreeMap<String, Value> = {
            let facts = self.known.facts.lock_ok();
            facts
                .iter()
                .filter(|(id, (size, mtime, _))| {
                    !meta.get(*id).is_some_and(|m| {
                        m["size"].as_u64() == Some(*size) && m["modified"].as_u64() == Some(*mtime)
                    })
                })
                .map(|(id, (size, mtime, f))| (id.clone(), copy_facts(*size, *mtime, f)))
                .collect()
        };
        copies.forget_gone(store, &mut known);
        let ix = self.index.lock_ok();
        copies.plan(&ix, &known);
    }

    /// The preview copies' settings as [`space`](Self::space) tells them: `{"on",
    /// "height", "kbps"}`, and while this library makes them itself `"made_here": true`
    /// and, while a program is missing, `"error"` naming it with its `"code"`
    /// ([`idn_common::ffmpeg::NOT_FOUND`]).
    pub(super) fn previews_json(&self, ix: &Index) -> Value {
        let mut p = ix.previews().to_json();
        if let Some(r) = self.preview_maker() {
            p["made_here"] = json!(true);
            if let Err(e) = r {
                p["error"] = json!(e);
            }
        }
        idn_common::ffmpeg::with_code(p)
    }

    /// [`kinds::PROXY`] for a library that makes its copies here or serves links:
    /// `{"state": "ready", "size", "height"}`, and while it serves links
    /// ([`serve_links`](Self::serve_links)) a link to it as a Node's library gives,
    /// `"url"` and `"expires"` (else the program serving the library serves the copy
    /// itself, [`preview_file`](Self::preview_file)); an error while there is none.
    pub(super) fn preview_answer(&self, id: &str) -> Result<Value, String> {
        let it = self.item(id).ok_or("no such item")?;
        let file = self.preview_file(&it.id).ok_or("no preview copy (yet)")?;
        let size = std::fs::metadata(&file)
            .map(|m| m.len())
            .map_err(|_| "no preview copy (yet)")?;
        let mut v = json!({"state": "ready", "size": size,
                           "height": it.proxy.and_then(|p| p.height)});
        let links = self.play.links.lock_ok().clone();
        if let Some(l) = links {
            // (Named as the item, as an MP4: what a player shows.)
            let name = it.path.rsplit('/').next().unwrap_or(&it.path);
            let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
            let link = l.make(&format!("{stem}.mp4"), file);
            v["url"] = link["url"].clone();
            v["expires"] = link["expires"].clone();
        }
        Ok(v)
    }

    /// Makes the thumbnails of this library's videos, pictures and sound files with a
    /// cover here (`on`), as IDN Data does for the IDN Node's library: for a library a
    /// program serves itself, with no IDN Data. The same rules, size and place
    /// ([`crate::thumb_file`]): one at a time with the library's background work, each item
    /// once its facts are read (again when its file changes), with FFmpeg's `ffmpeg` from
    /// IDN's programs folder, else the system's; a video's facts from the prober
    /// ([`set_prober`](Self::set_prober)), else from FFmpeg's `ffprobe` (then also the
    /// prober). The catalog's items say `thumb`, and `idn.library.thumb` is answered here
    /// from then on in this run. An item IDN Data has looked at is left to it. Off: none
    /// made from now (those made stay until their item goes or changes).
    ///
    /// An error names the program missing: thumbnails stay on, and none is attempted until
    /// it is there (looked for again every [`RESCAN_EVERY`]); [`space`](Self::space)'s
    /// `thumbnails` says so meanwhile (`"error"`).
    pub fn make_thumbnails(&self, on: bool) -> Result<(), String> {
        self.thumbs.thumbs_on.store(on, Ordering::Relaxed);
        if !on {
            *self.thumbs.thumbs_waiting.lock_ok() = None;
            return Ok(());
        }
        self.thumbs.thumbs_served.store(true, Ordering::Relaxed);
        self.thumbs.thumbs_recheck.store(true, Ordering::Relaxed);
        self.work.changed();
        // (The programs looked for now, so the caller hears at once what is missing.)
        self.thumbs_ready()
    }

    /// Whether this library makes its thumbnails here
    /// ([`make_thumbnails`](Self::make_thumbnails)): `None` not; `Some(Err(why))` on but
    /// waiting for a program, named.
    pub fn thumbnail_maker(&self) -> Option<Result<(), String>> {
        self.thumbs.thumbs_on.load(Ordering::Relaxed).then(|| {
            match &*self.thumbs.thumbs_waiting.lock_ok() {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        })
    }

    /// Item `id`'s thumbnail (JPEG), when it has one: to serve it. Made here or by IDN
    /// Data alike.
    pub fn thumbnail_file(&self, id: &str) -> Option<PathBuf> {
        let id = self.index.lock_ok().get(id)?.id.clone();
        Some(crate::thumb_file(&self.dir, &id)).filter(|p| p.is_file())
    }

    /// Whether thumbnails can be made here now: the programs they need there (none for a
    /// stand-in), the `ffprobe` prober given when the host gave none. Why not kept for
    /// [`space`](Self::space).
    pub(super) fn thumbs_ready(&self) -> Result<(), String> {
        let own = self.known.prober.lock_ok().is_some();
        let r = if self.thumbs.thumb_maker.lock_ok().is_some() {
            Ok(())
        } else {
            self.programs_looked_for()
                .and_then(|()| make::can_thumb(!own))
        };
        if r.is_ok() && !own {
            self.set_prober(Arc::new(make::probe));
        }
        *self.thumbs.thumbs_waiting.lock_ok() = r.as_ref().err().cloned();
        r
    }

    /// The next item whose thumbnail is to be made here: one whose facts are for this
    /// very file and say nothing of a thumbnail yet, that wants one
    /// ([`make::wants_thumb`]); those IDN Data has looked at left out (their thumbnails
    /// are its own), and those in `later`, whose wait after a try isn't over.
    pub(super) fn next_thumb(&self, later: &make::ProbeWaits) -> Option<ThumbJob> {
        let waits = self.hash_waits();
        let meta = self.meta();
        let facts = self.known.facts.lock_ok();
        let ix = self.index.lock_ok();
        ix.items().find_map(|e| {
            // (An archived item's bytes aren't here: its thumbnail stays as it was.)
            if e.kind == crate::recording::KIND || e.archived.is_some() || waits.has(e) {
                return None;
            }
            let (size, mtime, f) = facts.get(&e.id)?;
            if (*size, *mtime) != (e.size, e.mtime) || !f["thumb"].is_null() {
                return None;
            }
            let kind = crate::kind_of(e.path.rsplit('/').next().unwrap_or(&e.path))?;
            if !make::wants_thumb(kind, f) || later.waiting(&e.id, (e.size, e.mtime)) {
                return None;
            }
            let theirs = meta.get(&e.id).is_some_and(|m| {
                m["size"].as_u64() == Some(e.size) && m["modified"].as_u64() == Some(e.mtime)
            });
            if theirs {
                return None;
            }
            Some(ThumbJob {
                id: e.id.clone(),
                path: ix.full(&e.path)?,
                kind,
                duration: f["duration"].as_f64(),
                file: (e.size, e.mtime),
            })
        })
    }

    /// Whether item `id`'s thumbnail was made (`made`), kept with its facts, only while
    /// they are for `file` (else it changed meanwhile: nothing kept). Told on the feed.
    pub(super) fn thumb_made(&self, id: &str, file: (u64, u64), made: bool) {
        {
            let mut facts = self.known.facts.lock_ok();
            let Some((size, mtime, f)) = facts.get_mut(id) else {
                return;
            };
            if (*size, *mtime) != file {
                return;
            }
            if !f.is_object() {
                *f = json!({});
            }
            f["thumb"] = json!(made);
        }
        self.work.facts_changed();
        let mut ix = self.index.lock_ok();
        ix.note_changed(id);
        self.touched(&ix);
    }

    /// [`kinds::THUMB`] for a library that makes its thumbnails here: the JPEG of an item
    /// whose file is here. While a program is missing, an item waiting for its thumbnail is
    /// answered with that program named.
    pub(super) fn thumb_answer(&self, id: &str) -> Result<Vec<u8>, String> {
        // (An archived item's thumbnail too: it stays in the library.)
        if self.path_of(id).is_none() && !self.is_archived(id) {
            return Err("no such item".into());
        }
        if let Some(b) = self.thumbnail_file(id).and_then(|p| std::fs::read(p).ok()) {
            return Ok(b);
        }
        let decided = |f: &BTreeMap<String, (u64, u64, Value)>| {
            f.get(id).is_some_and(|(_, _, f)| !f["thumb"].is_null())
        };
        match self.thumbnail_maker() {
            Some(Err(why)) if !decided(&self.known.facts.lock_ok()) => {
                Err(format!("{}: {why}", make::NO_THUMB))
            }
            _ => Err(make::NO_THUMB.into()),
        }
    }

    /// Serves play links to this library's items, its recordings' files and its preview
    /// copies on `listener` (plain HTTP: the host binds it where the site's machines reach
    /// it), as an IDN Node does for its library: `idn.library.link`,
    /// `idn.library.recording_link` and `idn.library.proxy` from this library then answer
    /// `{"url", "expires"}` (`"size"` too for a recording's file and a copy), and
    /// `Library::link`, `recording_link` and `proxy_link` work; `idn.library.recording_play`
    /// describes a recording for a browser's player, its segments served here too
    /// ([`crate::play`]). A link is
    /// `BASE/lib/TOKEN/NAME`, `base_url` (`http://HOST:PORT` as clients reach the listener;
    /// a path after it too) its start, its token 128 random bits good for
    /// [`LINK_LIFE`](crate::LINK_LIFE), answered with byte ranges ([`crate::links`]). Until
    /// this library closes (the listener's port free then). Once a run: a second call is
    /// refused (`AlreadyExists`), as is a `base_url` that isn't `http://` or `https://`
    /// and a host (`InvalidInput`).
    pub fn serve_links(&self, listener: std::net::TcpListener, base_url: &str) -> io::Result<()> {
        let base = base_url.trim().trim_end_matches('/');
        let host = base
            .strip_prefix("http://")
            .or_else(|| base.strip_prefix("https://"));
        if host.is_none_or(|h| h.is_empty() || h.starts_with('/')) {
            return Err(idn_common::err::invalid_input(
                "base_url: http://HOST:PORT (or https://), as clients reach the listener",
            ));
        }
        let mut links = self.play.links.lock_ok();
        if links.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "this library serves its links already",
            ));
        }
        let l = Arc::new(crate::links::Links::new(base));
        let answers = l.clone();
        // (A recording played in a browser: its segments by the tokens its descriptions
        // gave, beside the play links.)
        let playback = self.playback.clone();
        let w = idn_web::Server::default().start(
            listener,
            Arc::new(move |r: idn_web::Request| {
                let path = answers.local(&r.path).to_owned();
                playback
                    .answer(&r, &path)
                    .unwrap_or_else(|| answers.answer(&r))
            }),
            self.work.stop.clone(),
        )?;
        *self.play.links_worker.lock_ok() = Some(w);
        *links = Some(l);
        Ok(())
    }

    /// A link to archived item `src` named `name` while this library serves links: read
    /// from the bucket through the library as it is played. `{"url", "expires", "size"}`.
    pub(super) fn archived_link_to(
        &self,
        name: &str,
        src: crate::archive::ArchivedSource,
    ) -> Option<Value> {
        let links = self.play.links.lock_ok().clone()?;
        let size = src.size();
        let mut v = links.make_target(name, crate::links::Target::Archived(src));
        v["size"] = json!(size);
        Some(v)
    }

    /// A link to the file at `path` named `name` while this library serves links
    /// ([`serve_links`](Self::serve_links)): `{"url", "expires"}`, `"size"` too when
    /// `size`.
    pub(super) fn link_to(&self, name: &str, path: PathBuf, size: bool) -> Option<Value> {
        let links = self.play.links.lock_ok().clone()?;
        let bytes = size.then(|| std::fs::metadata(&path).map_or(0, |m| m.len()));
        let mut v = links.make(name, path);
        if let Some(b) = bytes {
            v["size"] = json!(b);
        }
        Some(v)
    }
}

/// An item whose thumbnail is to be made here ([`LibraryServer::make_thumbnails`]): its
/// id, its file, its kind (by its file's ending), its length, and the file it was probed
/// as (size, time).
pub(super) struct ThumbJob {
    pub(super) id: String,
    pub(super) path: PathBuf,
    pub(super) kind: &'static str,
    pub(super) duration: Option<f64>,
    pub(super) file: (u64, u64),
}

/// What was made here of item `id` whose facts were `f` (a preview copy, a thumbnail),
/// removed: the item gone, or its file changed (its facts read again).
pub(super) fn forget_made_here(dir: &Path, id: &str, f: &Value) {
    if !f["proxy"].is_null() {
        let _ = std::fs::remove_file(crate::proxy_file(dir, id));
    }
    if f["thumb"] == true {
        let _ = std::fs::remove_file(crate::thumb_file(dir, id));
    }
}

/// The prober's facts of a file of `size` bytes and time `mtime`, as a [`CopyStore`] gives
/// them: `{"size", "modified", …}`.
pub(super) fn copy_facts(size: u64, mtime: u64, f: &Value) -> Value {
    let mut v = if f.is_object() { f.clone() } else { json!({}) };
    v["size"] = json!(size);
    v["modified"] = json!(mtime);
    v
}

/// The facts of a library making its preview copies here: the prober's, a copy's state
/// kept with them (in `facts.json`, gone with them when the file changes). Held weakly:
/// a library dropped while a copy is made isn't kept open by it.
pub(super) struct HostFacts(Weak<LibraryServer>);

impl CopyStore for HostFacts {
    fn facts(&self, id: &str) -> Value {
        let Some(s) = self.0.upgrade() else {
            return Value::Null;
        };
        let facts = s.known.facts.lock_ok();
        facts
            .get(id)
            .map_or(Value::Null, |(size, mtime, f)| copy_facts(*size, *mtime, f))
    }

    fn set_proxy(
        &self,
        id: &str,
        file: (u64, u64),
        v: Value,
        place: Option<make::Place<'_>>,
    ) -> bool {
        let Some(s) = self.0.upgrade() else {
            return false;
        };
        {
            let mut facts = s.known.facts.lock_ok();
            let Some((size, mtime, f)) = facts.get_mut(id) else {
                return false;
            };
            if (*size, *mtime) != file {
                return false;
            }
            if !f.is_object() {
                *f = json!({});
            }
            f["proxy"] = make::placed(v, place);
        }
        s.work.facts_changed();
        // (Told on the feed and in the catalog as the facts are; written with them.)
        let mut ix = s.index.lock_ok();
        ix.note_changed(id);
        s.touched(&ix);
        true
    }
}

/// The preview copies made here ([`LibraryServer::make_previews`]): while on, the programs
/// looked for and the videos planned every [`RESCAN_EVERY`] (at once when the settings
/// change), then made one at a time; until the library closes.
pub(super) fn previews_loop(lib: Weak<LibraryServer>, copies: Arc<Copies>) {
    copies.sweep_parts();
    let store = HostFacts(lib.clone());
    let mut planned: Option<Instant> = None;
    loop {
        let Some(s) = lib.upgrade() else { return };
        if s.work.stop.load(Ordering::Relaxed) {
            return;
        }
        // (Nor while the library's disk is away: planned again once it is back.)
        if !s.previews.previews_on.load(Ordering::Relaxed) || s.away() {
            drop(s);
            planned = None;
            copies.clear();
            copies.idle(Duration::from_secs(1));
            continue;
        }
        if s.previews.previews_replan.swap(false, Ordering::Relaxed) {
            planned = None;
        }
        if planned.is_none_or(|t| t.elapsed() >= RESCAN_EVERY) {
            planned = Some(Instant::now());
            if s.previews_ready(&copies).is_ok() {
                s.plan_previews(&copies, &store);
            } else {
                copies.clear();
            }
        }
        drop(s);
        if !copies.next(&store) {
            copies.idle(Duration::from_secs(1));
        }
    }
}
