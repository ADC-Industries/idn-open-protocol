//! The switcher's media library: files, stills, playlists.

use super::library::{Found, No, Own};
use super::*;
#[cfg(feature = "ffmpeg")]
use crate::clips::{ClipPlayer, Failure, FilePlays, ListPlays};
use crate::engine::{TitlePicture, TitlePictures};

/// A file input's file, opened.
#[cfg(feature = "ffmpeg")]
pub(super) enum OpenFile {
    /// A picture, decoded: held, not played.
    Picture(Arc<Frame>),
    /// Played in this process.
    Played(Box<idn_ffmpeg::player::MediaFile>),
    /// Open in a player of its own ([`crate::clips`]).
    Own(ClipPlayer),
}

/// What a saved input is made from, its files fetched and its addresses answered
/// ([`MediaFiles::make_ready`]): adding it waits for nothing.
pub(super) enum Ready {
    /// Nothing there to open first.
    AsSaved,
    #[cfg(feature = "ffmpeg")]
    File(OpenFile),
    /// A list as kept, and its items as they are played.
    #[cfg(feature = "ffmpeg")]
    List(Value, Vec<idn_ffmpeg::player::ListItem>),
    Slideshow(Slideshow),
    /// A title, with its pictures read.
    Title(Box<crate::title::Title>, TitlePictures),
}

/// The titles' pictures read lately, for as long as a title shows them: one that many titles
/// show is read once.
#[derive(Default)]
pub(super) struct TitlesRead {
    /// Those being read now, by name.
    now: Arc<UnderWay<String>>,
    known: Mutex<std::collections::BTreeMap<String, KnownPicture>>,
}

/// A picture read, and its file's stamp then.
type KnownPicture = (std::sync::Weak<crate::title::Picture>, crate::FileStamp);

impl TitlesRead {
    /// The picture `file` as it was read, if it is still shown and its file is `stamp` still.
    fn get(&self, file: &str, stamp: Option<crate::FileStamp>) -> Option<TitlePicture> {
        let known = self.known.lock_ok();
        let (picture, then) = known.get(file)?;
        let picture = picture.upgrade().filter(|_| stamp == Some(*then))?;
        Some(TitlePicture { picture, stamp })
    }

    /// `p` was read as `file`. (One without a stamp may have changed since: not kept.)
    fn put(&self, file: &str, p: &TitlePicture) {
        let mut known = self.known.lock_ok();
        known.retain(|_, k| k.0.strong_count() > 0);
        if let Some(stamp) = p.stamp {
            known.insert(file.to_owned(), (Arc::downgrade(&p.picture), stamp));
        }
    }
}

/// Why a saved input's files aren't waited for any more.
pub(super) const NOT_WAITED_FOR: &str = "no longer waited for";

/// The library's item a `library:` name stands for: the one with that id, else the one at
/// that place in the library (`FOLDER/FILE`).
fn library_item<'a>(cat: &'a idn_library::Catalog, name: &str) -> Option<&'a idn_library::Item> {
    cat.item(name)
        .or_else(|| cat.items.iter().find(|i| i.path == name))
}

/// How a file here compares with a library's item.
#[derive(Debug, PartialEq)]
enum Held {
    /// The item's file, as the library has it now.
    Same,
    /// Of its size, but not with its time: it may be an older one.
    Unsure,
    /// Not there, or another size.
    Other,
}

/// How the file `local` compares with `it`: by its size and its time, which a copy is given
/// with its bytes ([`mark_copy`]). (By the size alone, a file changed in the library without
/// growing was never fetched again.)
fn copy_of(local: &std::path::Path, it: &idn_library::Item) -> Held {
    let Ok(m) = std::fs::metadata(local) else {
        return Held::Other;
    };
    if m.len() != it.size {
        return Held::Other;
    }
    let time = m.modified().ok();
    let time = time.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    // (Within a second: some disks keep times to two seconds. A library that says neither a
    // time nor a sum: the size is all there is.)
    let same = match it.modified {
        0 => it.sha256.is_none(),
        at => time.is_some_and(|t| t.as_secs().abs_diff(at) <= 1),
    };
    if same { Held::Same } else { Held::Unsure }
}

/// Gives the copy `local` its item's time in the library, by which it is known again.
fn mark_copy(local: &std::path::Path, it: &idn_library::Item) {
    let at = std::time::UNIX_EPOCH.checked_add(Duration::from_secs(it.modified));
    let Some(at) = at.filter(|_| it.modified > 0) else {
        return;
    };
    let file = std::fs::File::options().write(true).open(local);
    if let Err(e) = file.and_then(|f| f.set_modified(at)) {
        // (Its bytes are compared, or fetched, again at the next use.)
        idn_open_protocol::log::log(&format!(
            "switcher: {}: its time couldn't be set ({e})",
            local.display()
        ));
    }
}

impl MediaFiles {
    /// The site's library and its catalog, and when they were asked for: as found in the last
    /// 30 s, else again; with `since` not from before then. With a copy at `local` a library
    /// that was away at the last ask isn't waited for.
    fn site_library(
        &self,
        node: &idn_open_protocol::node::Node,
        since: Option<Instant>,
        local: &std::path::Path,
        gone: &dyn Fn() -> bool,
    ) -> Result<(Found<idn_library::Library>, Instant), No> {
        let member = node.enrollment().clone();
        let ask = move |last: Option<Found<idn_library::Library>>| {
            // (A newer catalog: from the library known already, while it answers.)
            if let Some((lib, _)) = last
                && let Ok(cat) = lib.catalog()
            {
                return Ok((lib, Arc::new(cat)));
            }
            let lib = idn_library::Library::find(member.clone(), Duration::from_secs(10))
                .map_err(|e| e.to_string())?;
            let cat = lib.catalog().map_err(|e| e.to_string())?;
            Ok((Arc::new(lib), Arc::new(cat)))
        };
        self.library.site.get(since, local.is_file(), gone, ask)
    }

    /// The site library's item `item` (`name`: as it was given) at `local` on this machine:
    /// fetched (`fetch`) unless it is there as the library has it ([`copy_of`]; one of another
    /// time with the item's SHA-256 is that too). `look` gives the library and its catalog,
    /// and when they were asked for. While the library can't be reached, or the item not
    /// fetched, the copy at `local` (of its size) is used as it is; what the library has no item for is refused.
    fn of_site<L>(
        &self,
        name: &str,
        item: &str,
        local: &std::path::Path,
        gone: &(dyn Fn() -> bool + Sync),
        look: &dyn Fn(Option<Instant>) -> Result<(Found<L>, Instant), No>,
        fetch: &dyn Fn(&L, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        let now = Instant::now();
        let found = look(None).and_then(|(found, asked)| {
            // (Not in a catalog from before: it may be there since. A file just put in the
            // library was refused for up to 30 s.)
            if asked < now && library_item(&found.1, item).is_none() {
                return look(Some(now));
            }
            Ok((found, asked))
        });
        let (lib, cat) = match found {
            Ok((found, _)) => found,
            Err(No::Gone) => return Err(NOT_WAITED_FOR.into()),
            Err(No::Failed(e)) => {
                // (Whole: a fetch gives a file its name only once all of it came.)
                if !local.is_file() {
                    return Err(format!("{name}: the site's library: {e}"));
                }
                if self.library.copy_used(local) {
                    idn_open_protocol::log::log(&format!(
                        "switcher: {name}: the site's library can't be reached ({e}): the copy on this machine is used, it may be older than the library's"
                    ));
                }
                return Ok(());
            }
        };
        self.library.answered();
        let it =
            library_item(&cat, item).ok_or_else(|| format!("{name}: not in the site's library"))?;
        if copy_of(local, it) == Held::Same {
            return Ok(());
        }
        // (Fetched for another meanwhile: once is enough.)
        let one = self.fetching.wait(local.to_owned(), usize::MAX, gone);
        let _one = one.ok_or(NOT_WAITED_FOR)?;
        let copy = copy_of(local, it);
        if copy == Held::Same {
            return Ok(());
        }
        // The same bytes with another time (put there by hand, the library's file only
        // touched): not fetched again.
        let sha = it.sha256.as_deref().filter(|_| copy == Held::Unsure);
        let same = sha.is_some_and(|sha| {
            idn_library::index::sha256_paced(local, 0, gone)
                .is_ok_and(|s| s.eq_ignore_ascii_case(sha))
        });
        if !same && let Err(e) = fetch(&lib, &it.id) {
            if copy != Held::Unsure || gone() {
                return Err(format!("{name}: fetching it from the library: {e}"));
            }
            if self.library.copy_used(local) {
                idn_open_protocol::log::log(&format!(
                    "switcher: {name}: it couldn't be fetched from the library ({e}): the copy on this machine is used, it may be older than the library's"
                ));
            }
            return Ok(());
        }
        mark_copy(local, it);
        Ok(())
    }

    /// The folders local files and folders may be in (§S.17a): the switcher's own, the
    /// machine's media folder (the Node's, asked now), the recordings folder.
    pub(super) fn roots(&self) -> Vec<std::path::PathBuf> {
        allowed_roots(&self.roots, self.node.get().map(|n| &**n))
    }

    /// Where a file input's name points (§S.18): an address (`https://…`, `rtsp://…`: a
    /// network address, as it is); a full path only inside the allowed folders
    /// ([`MediaFiles::roots`]); a name without a folder of its own in the machine's media
    /// folder (the Node's; without one, the switcher's own folder), so a saved show works
    /// on any machine with the file there; `library:FOLDER/FILE` (or `library:ID`) the site's
    /// media library's item, fetched into the media folder at the same place the first time (or
    /// when the library's copy has changed since) and played from there, the network not
    /// needed while it plays; the copy there is used as it is while the library can't be
    /// reached. An item of the library this machine's Node serves is played from where it
    /// is. A local path is checked again each time it is read (a link made meanwhile can't
    /// lead out). (any full path, and `file://` addresses, were read.)
    pub(super) fn resolve(&self, name: &str) -> Result<String, String> {
        self.resolve_until(name, &|| false)
    }

    /// [`resolve`](Self::resolve), a fetch from the library ended once `gone` says so.
    pub(super) fn resolve_until(
        &self,
        name: &str,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<String, String> {
        if name.contains("://") {
            return network_address(name).map(|()| name.to_owned());
        }
        let (item, local) = self.local_path(name)?;
        // (Checked before a library item is fetched there: a link in the media folder
        // can't send the download elsewhere.)
        let at = self.confined(name, &local)?;
        let (Some(item), Some(node)) = (item, self.node.get()) else {
            return Ok(at);
        };
        let unread = match self.own_item(item) {
            Own::File(file) => return Ok(file.to_string_lossy().into_owned()),
            Own::NoFile(why) => return Err(format!("{name}: {why}")),
            Own::Nothing => None,
            Own::Unread(e) => Some(e),
        };
        let look = |since: Option<Instant>| self.site_library(node, since, &local, gone);
        let fetch = |lib: &idn_library::Library, id: &str| {
            lib.fetch_until(id, &local, gone, &mut |_, _| {})
                .map_err(|e| e.to_string())
        };
        self.of_site::<idn_library::Library>(name, item, &local, gone, &look, &fetch)
            .map_err(|e| match unread {
                Some(why) => format!("{e} (this machine's own library can't be asked: {why})"),
                None => e,
            })?;
        self.confined(name, &local)
    }

    /// The names the saved input `x` is made from: those opened as it is made (its file, a
    /// title's pictures), then those only looked up (a list's items, a slideshow's
    /// pictures, each opened later on a thread of its own).
    pub(super) fn names_in(x: &Value) -> (Vec<&str>, Vec<&str>) {
        fn each<'a>(list: &'a Value, key: &str) -> Vec<&'a str> {
            let all = list.as_array().into_iter().flatten();
            all.filter_map(|v| v.as_str().or_else(|| v[key].as_str()))
                .collect()
        }
        let mut opened = each(&x["title"]["layers"], "file");
        opened.extend(x["file"].as_str());
        let mut looked_up = each(&x["list"]["items"], "path");
        looked_up.extend(each(&x["slideshow"]["pictures"], "path"));
        (opened, looked_up)
    }

    /// Whether making the saved input `x` opens a network address.
    pub(super) fn opens_address(x: &Value) -> bool {
        Self::names_in(x).0.iter().any(|n| n.contains("://"))
    }

    /// Whether the saved input `x` is played from an address this side listens at: making it
    /// waits for its sender.
    pub(super) fn listens(x: &Value) -> bool {
        #[cfg(feature = "ffmpeg")]
        let listens = x["file"]
            .as_str()
            .is_some_and(idn_ffmpeg::player::waits_for_caller);
        #[cfg(not(feature = "ffmpeg"))]
        let listens = {
            let _ = x;
            false
        };
        listens
    }

    /// Whether making the saved input `x` opens files (each may be on a disk that hangs).
    pub(super) fn opens_file(x: &Value) -> bool {
        let (opened, _) = Self::names_in(x);
        !opened.is_empty() || x["list"].is_object() || x["slideshow"].is_object()
    }

    /// [`make_ready`](Self::make_ready) on a thread of its own, waited for `most` long:
    /// `None` when it hasn't answered by then (a share whose server is gone).
    pub(super) fn ready_within(
        self: &Arc<Self>,
        x: &Value,
        most: Duration,
    ) -> Option<Result<Ready, String>> {
        let x = x.clone();
        self.within(most, move |files, gone| files.make_ready(&x, gone))
    }

    /// `work` (what waits for a disk or a server) on a thread of its own, waited for `most`
    /// long: `None` when it hasn't ended by then; it is told so, and what it gives is dropped.
    pub(super) fn within<T: Send + 'static>(
        self: &Arc<Self>,
        most: Duration,
        work: impl FnOnce(&Self, &(dyn Fn() -> bool + Sync)) -> Result<T, String> + Send + 'static,
    ) -> Option<Result<T, String>> {
        let files = self.clone();
        let late = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gone = late.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new()
            .name("idn-switcher-open".into())
            .spawn(move || {
                let gone = || gone.load(std::sync::atomic::Ordering::Relaxed);
                let _ = tx.send(work(&files, &gone));
            });
        if let Err(e) = started {
            return Some(Err(e.to_string()));
        }
        match rx.recv_timeout(most) {
            Ok(ready) => Some(ready),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                late.store(true, std::sync::atomic::Ordering::Relaxed);
                None
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Some(Err("its files couldn't be opened (the log says why)".into()))
            }
        }
    }

    /// Whether making the saved input `x` asks the site's library (with no Node it is
    /// refused at once).
    pub(super) fn asks_library(&self, x: &Value) -> bool {
        let (opened, looked_up) = Self::names_in(x);
        let mut names = opened.iter().chain(&looked_up);
        self.node.get().is_some() && names.any(|n| n.starts_with("library:"))
    }

    /// Does the waiting there may be in making the saved input `x`: fetches what it is made
    /// from out of the site's library (its file, a title's pictures, a list's items, a
    /// slideshow's pictures) and isn't on this machine yet, and opens the addresses it opens
    /// (one that doesn't answer takes a while to be given up). What it opened is handed
    /// over, not opened again as the input is added. `gone` is asked before each of them,
    /// while a file is fetched and while a sender is waited for: once it says so, the rest
    /// isn't waited for.
    pub(super) fn make_ready(
        &self,
        x: &Value,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<Ready, String> {
        let go_on = || match gone() {
            true => Err(NOT_WAITED_FOR.to_owned()),
            false => Ok(()),
        };
        let (opened, looked_up) = Self::names_in(x);
        let all = opened.iter().chain(&looked_up).copied();
        for name in all.filter(|n| n.starts_with("library:")) {
            go_on()?;
            self.resolve_until(name, gone)?;
        }
        #[cfg(feature = "ffmpeg")]
        if let Some(name) = x["file"].as_str() {
            go_on()?;
            return self.open_file(name, false, gone).map(Ready::File);
        }
        #[cfg(feature = "ffmpeg")]
        if x["list"].is_object() {
            let made = list_made(&x["list"], self)?;
            let items = list_items(&made, self)?;
            return Ok(Ready::List(made, items));
        }
        if x["title"].is_object() {
            let title = crate::title::Title::from_json(&x["title"])?;
            let pictures = self.title_pictures(&title.pictures(), gone)?;
            return Ok(Ready::Title(Box::new(title), pictures));
        }
        if x["slideshow"].is_object() {
            return slideshow_from_json(&x["slideshow"], self).map(Ready::Slideshow);
        }
        Ok(Ready::AsSaved)
    }

    /// Opens a file input's file `name`: a picture is decoded. At an address this side
    /// listens at, its sender is waited for until `gone` says so. `asked`: someone asks for
    /// it now, so a file marked bad is tried anew.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn open_file(
        &self,
        name: &str,
        asked: bool,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<OpenFile, String> {
        use idn_ffmpeg::player::{MediaFile, PictureForm, PlayerConfig};
        let file = self.resolve(name)?;
        if is_picture(&file) {
            let read = self.clips.picture(&file, PictureForm::Planes, asked, gone);
            let read = read.map_err(|e| format!("{name}: {e}"))?;
            return Ok(OpenFile::Picture(Arc::new(frame_of(read))));
        }
        if !self.clips.in_process() {
            let own = ClipPlayer::open(
                self.clips.clone(),
                player_name("media"),
                self.node.get().is_some(),
                &file,
                asked,
                gone,
            );
            return own.map(OpenFile::Own).map_err(|e| format!("{file}: {e}"));
        }
        let opened = if idn_ffmpeg::player::waits_for_caller(&file) {
            called_until(&file, gone)
        } else {
            MediaFile::open(&file, &PlayerConfig::default())
        };
        let opened = opened.map_err(|e| format!("{file}: {e}"))?;
        Ok(OpenFile::Played(Box::new(opened)))
    }

    /// The pictures `names` of titles read, each file opened once; one that a title shows
    /// already isn't read again unless its file changed. `gone` is asked before each.
    pub(super) fn title_pictures(
        &self,
        names: &[&str],
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<TitlePictures, String> {
        let mut pictures = TitlePictures::new();
        for file in names.iter().copied() {
            if pictures.contains_key(file) {
                continue;
            }
            // (Read for another title meanwhile: once is enough.)
            let one = self.titles_read.now.wait(file.to_owned(), usize::MAX, gone);
            let _one = one.ok_or(NOT_WAITED_FOR)?;
            if file.starts_with("library:") {
                self.resolve_until(file, gone)?;
            }
            let p = match self.titles_read.get(file, self.stamp(file)) {
                Some(p) => p,
                None => match self.title_picture(file, gone)? {
                    Some(p) => p,
                    None => continue,
                },
            };
            self.titles_read.put(file, &p);
            pictures.insert(file.to_owned(), p);
        }
        Ok(pictures)
    }

    /// A title's picture `file` read, as the titles' own loader reads it (`None`: this
    /// build has none).
    #[cfg(feature = "ffmpeg")]
    fn title_picture(
        &self,
        file: &str,
        gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<TitlePicture>, String> {
        use idn_ffmpeg::player::PictureForm;
        // (Its stamp first: a change while it is read is then seen after.)
        let stamp = self.stamp(file);
        let path = self.resolve(file)?;
        let read = self.clips.picture(&path, PictureForm::Rgba, false, gone);
        let picture = Arc::new(title_picture_of(read.map_err(|e| format!("{file}: {e}"))?));
        Ok(Some(TitlePicture { picture, stamp }))
    }

    #[cfg(not(feature = "ffmpeg"))]
    fn title_picture(
        &self,
        _file: &str,
        _gone: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<TitlePicture>, String> {
        Ok(None)
    }

    /// Whether any file is marked bad, so that [`ask_again`](Self::ask_again) may ask a disk.
    pub(super) fn any_bad(&self) -> bool {
        #[cfg(feature = "ffmpeg")]
        let bad = self.clips.any_bad();
        #[cfg(not(feature = "ffmpeg"))]
        let bad = false;
        bad
    }

    /// Someone asks for the pictures `names` by hand: those marked bad are tried anew.
    pub(super) fn ask_again<'a>(&self, names: impl IntoIterator<Item = &'a str>) {
        #[cfg(feature = "ffmpeg")]
        // (Nothing is marked, mostly: no disk is asked.)
        if self.clips.any_bad() {
            for name in names {
                if name.contains("://") {
                    self.clips.ask_again(name);
                } else if let Some(file) = self.file_here(name) {
                    self.clips.ask_again(&file.to_string_lossy());
                }
            }
        }
        #[cfg(not(feature = "ffmpeg"))]
        let _ = names;
    }

    /// A folder's entries (a list's or a slideshow's `folder`, §S.18): the folder named as
    /// [`MediaFiles::resolve`] reads it, inside the allowed folders, and only its entries that
    /// are files inside them too (a link out of them left out).
    pub(super) fn listing(&self, folder: &str) -> Result<Vec<std::fs::DirEntry>, String> {
        let roots = self.roots();
        let dir = self.resolve(folder)?;
        let dir = idn_common::fsutil::dir_inside(&roots, std::path::Path::new(&dir), None)
            .ok_or_else(|| format!("folder {folder}: not a folder in the switcher's media, recordings or files folder"))?;
        Ok(std::fs::read_dir(&dir)
            .map_err(|e| format!("folder {folder}: {e}"))?
            .filter_map(|e| e.ok())
            .filter(|e| idn_common::fsutil::file_inside(&roots, &e.path(), None).is_some())
            .collect())
    }

    /// Whether `name` is a folder there is (in the media folder unless a full path; a
    /// library item or an address never is).
    pub(super) fn is_dir(&self, name: &str) -> bool {
        !name.starts_with("library:")
            && !name.contains("://")
            && self
                .resolve(name)
                .is_ok_and(|d| std::path::Path::new(&d).is_dir())
    }

    /// The file on this machine that `name` (not an address) stands for, not checked
    /// against the allowed folders yet, and the site's library item it is a copy of, if it
    /// is one.
    fn local_path<'a>(
        &self,
        name: &'a str,
    ) -> Result<(Option<&'a str>, std::path::PathBuf), String> {
        let p = std::path::Path::new(name);
        if p.is_absolute() {
            return Ok((None, p.to_path_buf()));
        }
        let (item, rel) = match name.strip_prefix("library:") {
            Some(i) => (Some(i.trim_start_matches('/')), i.trim_start_matches('/')),
            None => (None, name),
        };
        // Inside the media folder: no going above it.
        if std::path::Path::new(rel)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(format!(
                "{name}: a name inside the media folder (no \"..\")"
            ));
        }
        let dir = match self.node.get() {
            Some(n) => {
                let media = n.media_dir().map_err(|e| format!("{name}: {e}"))?;
                // (With a Node reached after the start, what was found in the switcher's own
                // folder before it goes on from there.)
                if item.is_none()
                    && self.late.load(std::sync::atomic::Ordering::Relaxed)
                    && !media.join(rel).exists()
                    && self.own.join(rel).exists()
                {
                    self.own.clone()
                } else {
                    media
                }
            }
            None if item.is_some() => {
                return Err(format!("{name}: the site's library needs the IDN Node"));
            }
            None => self.own.clone(),
        };
        Ok((item, dir.join(rel)))
    }

    /// When the file `name` is read from was last changed: a library item's own file or copy
    /// on this machine (nothing is fetched). `None`: an address, or a file not there or not allowed.
    pub(super) fn stamp(&self, name: &str) -> Option<crate::FileStamp> {
        crate::FileStamp::of(&self.file_here(name)?)
    }

    /// The file `name` is read from on this machine now, as [`stamp`](Self::stamp) finds it.
    pub(super) fn file_here(&self, name: &str) -> Option<std::path::PathBuf> {
        if name.contains("://") {
            return None;
        }
        let (item, local) = self.local_path(name).ok()?;
        if let Some(Own::File(file)) = item.map(|i| self.own_item(i)) {
            return Some(file);
        }
        self.confined(name, &local).ok().map(Into::into)
    }

    /// `path` (absolute) as [`within`] the allowed folders, or the refusal naming `name`.
    fn confined(&self, name: &str, path: &std::path::Path) -> Result<String, String> {
        within(&self.roots(), path)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| not_allowed(name))
    }
}

impl Media {
    /// When the file `name` is read from was last changed ([`MediaFiles::stamp`]).
    pub(super) fn stamp(&self, name: &str) -> Option<crate::FileStamp> {
        self.files.stamp(name)
    }

    /// The outputs' maker for a file or list opened now.
    #[cfg(feature = "ffmpeg")]
    fn publisher(&self) -> Arc<idn_open_protocol::api::Publisher> {
        let all = self.publishers.lock_ok();
        all.last().expect("one from the start").clone()
    }

    /// Starts the file `clip`, open in a player of its own, playing; the address the
    /// switcher takes it from.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn play_own(&self, clip: ClipPlayer, looped: bool) -> (String, FilePlays) {
        clip.play(idn_ffmpeg::player::FilePlay {
            looped,
            ten_bit: self.ten_bit,
            picture_rate: Some(self.fps),
            ..Default::default()
        });
        (clip.address(), FilePlays::Own(clip))
    }

    /// Starts `file` playing in this process; the address the switcher takes it from.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn play(
        &self,
        file: idn_ffmpeg::player::MediaFile,
        looped: bool,
    ) -> Result<(String, FilePlays), String> {
        use idn_ffmpeg::player::{FilePlayer, IdleDecode, PlayerConfig};
        // A picture is a one-frame file: looped, it is sent again and again, so the
        // switcher's input (connecting just after) gets it.
        let path = file.path().to_owned();
        let still = is_picture(&path);
        // (Its pass-through as `open_file` looked at it: the default.)
        let p = FilePlayer::play(
            &self.publisher(),
            idn_open_protocol::api::OutputConfig::new(&player_name("media")),
            file,
            self.ff.clone(),
            PlayerConfig {
                looped: looped || still,
                // Pictures aren't for the GPU's video decoders.
                decoder: still.then_some(idn_ffmpeg::DecoderChoice::Software),
                // The switcher's input takes an H.264/HEVC file's own pictures and decodes
                // them itself: the player decoding them too (on the GPU, kept warm) was a
                // second 4K60 decode for nothing.
                idle: IdleDecode::Stop,
                // Pictures above the program's rate aren't downloaded or converted.
                picture_rate: Some(self.fps),
                ten_bit: self.ten_bit,
                ..Default::default()
            },
        )
        .map_err(|e| format!("{path}: {e}"))?;
        #[cfg(feature = "gpu")]
        p.use_gpu(self.gpu.clone());
        // A file whose own pictures pass through (H.264/HEVC without B-frames) is cheaper
        // over the network: the player doesn't decode, the switcher's input decodes on the
        // GPU. Others are taken in-process (the 220 scene's H.264 file cost
        // half a core and 8 ms a frame more in-process).
        // With the compositor's GPU, in-process instead: decoded on the GPU and kept there,
        // with no download, encode or second decode (§E.27). (Over the network such a
        // file came as SpeedHQ after all: the switcher's inputs take compressed video only
        // where the output sends it by itself, which a player's doesn't.)
        #[cfg(feature = "gpu")]
        let gpu = self.gpu.is_some();
        #[cfg(not(feature = "gpu"))]
        let gpu = false;
        if p.status().pass_through.is_ok() && !gpu {
            p.output().set_local_inputs(false);
        }
        let addr = format!("127.0.0.1:{}", p.output().port());
        Ok((addr, FilePlays::Here(p)))
    }

    /// Starts taking a stream in (§S.22) as the source `label`, by `idn-codec ingest`:
    /// the address the switcher takes it from. `channels`: those its sound is sent as
    /// (null: [`CHANNELS`](crate::streams::CHANNELS)). `downmix`: whether the switcher itself
    /// plays three or more of them mixed down to two (null: yes), or the first two alone.
    pub(super) fn open_stream(
        &self,
        url: &str,
        label: &str,
        channels: &Value,
        downmix: &Value,
    ) -> Result<(String, crate::streams::StreamIn), String> {
        use crate::streams::{CHANNELS, MAX_CHANNELS};
        let channels = match channels {
            Value::Null => CHANNELS,
            v => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| (1..=MAX_CHANNELS).contains(n))
                .ok_or(format!("channels: 1 to {MAX_CHANNELS}"))?,
        };
        let downmix = match downmix {
            Value::Null => true,
            v => v.as_bool().ok_or("downmix: true or false")?,
        };
        let ok = [
            "srt://", "rist://", "rtmp://", "rtmps://", "rtsp://", "rtsps://", "udp://", "http://",
            "https://",
        ]
        .iter()
        .any(|s| url.to_ascii_lowercase().starts_with(s));
        if !ok {
            return Err("stream: an srt://, rist://, rtmp(s)://, rtsp(s)://, udp:// or http(s):// (HLS) address".into());
        }
        #[cfg(feature = "ffmpeg")]
        if let Some(why) = idn_ffmpeg::ingest::listener_refused(url) {
            return Err(format!("stream: {why}"));
        }
        let exe = crate::streams::ingest_exe();
        let i = crate::streams::StreamIn::start(&exe, url, label, channels, self.no_node)
            .map_err(|e| e.to_string())?;
        i.downmix().set_on(downmix);
        Ok((i.address(), i))
    }

    /// Starts a list (§S.18), `v`, playing: `made` as kept ([`list_made`]), its `items` as
    /// played ([`list_items`]). The address the switcher takes it from, and the list as
    /// kept (its items with their ids).
    #[cfg(feature = "ffmpeg")]
    pub(super) fn play_list(
        &self,
        v: &Value,
        mut made: Value,
        items: Vec<idn_ffmpeg::player::ListItem>,
    ) -> Result<(String, Value, ListPlays), String> {
        use idn_ffmpeg::player::{ListConfig, ListPlayer};
        let cfg = ListConfig {
            looped: v["loop"].as_bool().unwrap_or(true),
            shuffle: v["shuffle"].as_bool().unwrap_or(false),
            paused: v["paused"].as_bool().unwrap_or(false),
            ten_bit: self.ten_bit,
            ..Default::default()
        };
        let name = player_name("list");
        let clips = &self.files.clips;
        let (addr, p) = if clips.in_process() {
            let out = idn_open_protocol::api::OutputConfig::new(&name);
            let p = ListPlayer::open(&self.publisher(), out, items, self.ff.clone(), cfg)
                .map_err(|e| e.to_string())?;
            let addr = format!("127.0.0.1:{}", p.output().port());
            (addr, ListPlays::Here(p))
        } else {
            let with_node = self.files.node.get().is_some();
            let p = ClipPlayer::list(clips.clone(), name, with_node, items, cfg)?;
            (p.address(), ListPlays::Own(p))
        };
        number_items(&mut made, &p.items());
        Ok((addr, made, p))
    }

    /// What plays into input `id`, as [`state`](Self::state) lays it out but only its
    /// addresses, whole (`Null`: nothing plays into it). Never for the state.
    pub(super) fn to_keep(&self, id: u32) -> Value {
        if let Some((url, _)) = self.streams_in.lock_ok().get(&id) {
            return json!({"stream": {"url": url}});
        }
        #[cfg(feature = "ffmpeg")]
        {
            if let Some((path, _)) = self.players.lock_ok().get(&id) {
                return json!({ "path": path });
            }
            if let Some((made, _)) = self.lists.lock_ok().get(&id) {
                return json!({"list": {"items": made["items"]}});
            }
        }
        Value::Null
    }

    /// What plays, by input, for the state: addresses without their secrets (the state
    /// reaches every client).
    pub(super) fn state(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (id, (raw_url, i)) in self.streams_in.lock_ok().iter() {
            let st = i.status();
            let url = &hide_password(raw_url);
            // Its state can quote the address (an error opening it).
            let state = st.state.replace(raw_url.as_str(), url);
            m.insert(
                id.to_string(),
                json!({"stream": {
                    "url": url, "state": state, "video": st.video,
                    "pictures": st.pictures, "reconnects": st.reconnects, "receivers": st.receivers,
                    "channels": i.channels(), "source_channels": st.source_channels,
                    "sent_channels": st.sent_channels, "layout": st.layout,
                    "downmix": i.downmix().is_on(),
                }, "path": url, "state": if st.state == "receiving" { "playing" } else { "waiting" },
                   "error": "", "position": Value::Null, "duration": Value::Null}),
            );
        }
        #[cfg(feature = "ffmpeg")]
        {
            use idn_ffmpeg::player::PlayerState;
            for (id, (path, p)) in self.players.lock_ok().iter() {
                let st = p.status();
                let (state, error) = match st.state {
                    PlayerState::Playing => ("playing", String::new()),
                    PlayerState::Paused => ("paused", String::new()),
                    PlayerState::Ended => ("ended", String::new()),
                    PlayerState::Failed(e) => ("failed", e),
                };
                let mut entry = json!({"path": path, "state": state, "error": error,
                           "position": st.position.as_secs_f64(),
                           "duration": st.duration.map(|d| d.as_secs_f64()),
                           // How its decoding keeps up (sound gaps under load).
                           "decoder": st.decoder, "decode_ms": (st.decode_ms * 10.0).round() / 10.0,
                           "shifted_ms": st.shifted.as_millis() as u64,
                           "late_pictures": st.late_pictures, "caught_up": st.caught_up,
                           "video_errors": st.video_errors});
                // (Under the name it was given, which the input is known by.)
                let mut failures = p.failures(Instant::now());
                failures.iter_mut().for_each(|f| f.path.clone_from(path));
                say_failures(&mut entry, &failures);
                hide_addresses(&mut entry);
                m.insert(id.to_string(), entry);
            }
            for (id, (made, p)) in self.lists.lock_ok().iter() {
                let st = p.status();
                let item = st.player.as_ref();
                let state = match item.map(|i| &i.state) {
                    _ if st.ended => "ended",
                    Some(PlayerState::Paused) => "paused",
                    Some(PlayerState::Failed(_)) => "failed",
                    Some(_) if st.paused => "paused",
                    Some(_) => "playing",
                    None => "stopped",
                };
                let mut entry = json!({"list": {
                        "items": made["items"], "loop": made["loop"], "shuffle": made["shuffle"],
                        "index": st.index, "count": st.count, "item": st.item,
                        "paused": st.paused, "ended": st.ended, "error": st.error,
                        "skipped": st.skipped.map(|s| json!({
                            "id": s.id, "path": s.path, "error": s.error,
                        })),
                    }, "path": st.item.clone().unwrap_or_default(), "state": state,
                       "error": st.error.clone().unwrap_or_default(),
                       "position": item.map(|i| i.position.as_secs_f64()),
                       "duration": item.and_then(|i| i.duration).map(|d| d.as_secs_f64())});
                say_failures(&mut entry, &p.failures(Instant::now()));
                hide_addresses(&mut entry);
                m.insert(id.to_string(), entry);
            }
        }
        Value::Object(m)
    }
}

/// A player's name, `kind` and a number of its own: short (source names are at most 63
/// bytes); it isn't announced anyway.
#[cfg(feature = "ffmpeg")]
fn player_name(kind: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(1);
    format!("switcher {kind} {}", N.fetch_add(1, Ordering::Relaxed))
}

/// The files that ended an input's player, in its state (none: nothing).
#[cfg(feature = "ffmpeg")]
fn say_failures(entry: &mut Value, failures: &[Failure]) {
    if !failures.is_empty() {
        let one = |f: &Failure| {
            json!({"path": f.path, "error": f.error, "deaths": f.deaths, "all": f.all,
                "bad": f.bad})
        };
        entry["player_failed"] = failures.iter().map(one).collect();
    }
}

/// How often one waiting for a sender looks whether it is still wanted.
#[cfg(feature = "ffmpeg")]
const STILL_WANTED: Duration = Duration::from_millis(100);

/// Opens the address `file`, which this side listens at, on a thread of its own: its sender
/// is waited for until `gone` says so, and the port is free again then. (It was held until a
/// sender came, also once its input was removed.)
#[cfg(feature = "ffmpeg")]
fn called_until(
    file: &str,
    gone: &(dyn Fn() -> bool + Sync),
) -> std::io::Result<idn_ffmpeg::player::MediaFile> {
    use idn_ffmpeg::player::{MediaFile, PlayerConfig};
    use std::sync::mpsc::RecvTimeoutError::{Disconnected, Timeout};
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (at, until) = (file.to_owned(), stop.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("idn-switcher-listen".into())
        .spawn(move || {
            let _ = tx.send(MediaFile::open_until(&at, &PlayerConfig::default(), until));
        })?;
    loop {
        match rx.recv_timeout(STILL_WANTED) {
            Ok(opened) => return opened,
            Err(Timeout) => {
                if gone() {
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Err(Disconnected) => {
                return Err(std::io::Error::other(
                    "it couldn't be opened (the log says why)",
                ));
            }
        }
    }
}

/// A file input's network address (§S.17a): any host, as before, but only a network
/// protocol FFmpeg reads from the network (`file://` and the like would read this
/// machine's files past the allowed folders).
pub(super) fn network_address(url: &str) -> Result<(), String> {
    const SCHEMES: &[&str] = &[
        "http", "https", "rtsp", "rtsps", "rtmp", "rtmps", "srt", "rist", "udp", "rtp", "tcp",
    ];
    let scheme = url
        .split_once("://")
        .map_or("", |x| x.0)
        .to_ascii_lowercase();
    if SCHEMES.contains(&scheme.as_str()) {
        Ok(())
    } else {
        Err(format!(
            "{url}: an http(s), rtsp(s), rtmp(s), srt, rist, udp, rtp or tcp address, or a file in the switcher's media, recordings or files folder"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A library name finds its item by id, and by where it is in the library; an id comes
    /// first.
    #[test]
    fn a_library_name_is_an_id_or_a_place() {
        let cat = idn_library::Catalog::from_json(&serde_json::json!({
            "folders": ["co"],
            "items": [
                {"id": "a1", "path": "co/a.mp4", "size": 3},
                {"id": "co/b.mp4", "path": "co/c.mp4", "size": 4},
                {"id": "z9", "path": "co/b.mp4", "size": 5},
            ],
        }))
        .expect("a catalog");
        let id = |n: &str| library_item(&cat, n).map(|i| i.id.as_str());
        assert_eq!(id("a1"), Some("a1"));
        assert_eq!(id("co/a.mp4"), Some("a1"));
        assert_eq!(id("co/b.mp4"), Some("co/b.mp4"), "the id first");
        assert_eq!(id("co/c.mp4"), Some("co/b.mp4"));
        assert_eq!(id("co/none.mp4"), None);
    }

    /// Where files are found, with `dir` the only folder and no Node.
    fn files_in(dir: &std::path::Path) -> MediaFiles {
        MediaFiles {
            node: NodeCell::default(),
            late: std::sync::atomic::AtomicBool::new(false),
            roots: vec![dir.to_path_buf()],
            own: dir.to_path_buf(),
            library: Default::default(),
            fetching: Arc::default(),
            trying: Arc::default(),
            asking: Arc::default(),
            opening: Arc::default(),
            titles_read: Default::default(),
            held: Default::default(),
            #[cfg(feature = "ffmpeg")]
            clips: Arc::default(),
        }
    }

    /// A library with one item, `path` of 3 bytes.
    fn with_item(path: &str) -> Found<()> {
        let cat = json!({"folders": [], "items": [{"id": "a1", "path": path, "size": 3}]});
        let cat = idn_library::Catalog::from_json(&cat).expect("a catalog");
        (Arc::new(()), Arc::new(cat))
    }

    /// While the site's library can't be reached the copy here is used; with none, or one no
    /// longer waited for, it is refused.
    #[test]
    fn a_copy_here_is_used_while_the_library_is_away() {
        let dir = idn_common::testing::TempDir::new("switcher-library-away");
        let files = files_in(&dir);
        let local = dir.join("a.mp4");
        let get = |no: fn() -> No| {
            let look = |_: Option<Instant>| -> Result<(Found<()>, Instant), No> { Err(no()) };
            let fetch = |_: &(), _: &str| -> Result<(), String> { panic!("nothing there") };
            files.of_site::<()>("library:a.mp4", "a.mp4", &local, &|| false, &look, &fetch)
        };
        let away = || No::Failed("away".into());
        assert_eq!(
            get(away),
            Err("library:a.mp4: the site's library: away".into())
        );
        std::fs::write(&local, b"older").unwrap();
        assert_eq!(get(away), Ok(()));
        assert!(!files.library.copy_used(&local), "said already");
        assert_eq!(get(|| No::Gone), Err(NOT_WAITED_FOR.into()));
        assert_eq!(std::fs::read(&local).unwrap(), b"older");
    }

    /// A copy is known by its item's time: one changed in the library is fetched again though
    /// its size is the same, one with the same bytes isn't, and the older one is used when it
    /// can't be fetched.
    #[test]
    fn a_copy_changed_in_the_library_is_fetched_again() {
        let dir = idn_common::testing::TempDir::new("switcher-library-changed");
        let files = files_in(&dir);
        let local = dir.join("a.mp4");
        let fetches = std::cell::Cell::new(0);
        // The library's file: its bytes, its time, whether it says its sum.
        let get = |bytes: &str, modified: u64, sum: bool, up: bool| {
            let of = dir.join("library");
            std::fs::write(&of, bytes).unwrap();
            let sha = idn_library::index::sha256_of(&of, 0).unwrap();
            let look = |_: Option<Instant>| -> Result<(Found<()>, Instant), No> {
                let cat = json!({"folders": [], "items": [{
                    "id": "a1", "path": "a.mp4", "size": bytes.len(), "modified": modified,
                    "sha256": sum.then_some(&sha),
                }]});
                let cat = idn_library::Catalog::from_json(&cat).expect("a catalog");
                Ok(((Arc::new(()), Arc::new(cat)), Instant::now()))
            };
            let fetch = |_: &(), _: &str| {
                fetches.set(fetches.get() + 1);
                if !up {
                    return Err("cut off".to_owned());
                }
                std::fs::write(&local, bytes).map_err(|e| e.to_string())
            };
            let name = "library:a.mp4";
            files.of_site::<()>(name, "a.mp4", &local, &|| false, &look, &fetch)?;
            let now = std::fs::read_to_string(&local).unwrap();
            Ok::<_, String>((now, fetches.get()))
        };
        let is = |text: &str, n: i32| -> Result<(String, i32), String> { Ok((text.to_owned(), n)) };
        assert_eq!(get("one", 1000, true, true), is("one", 1));
        assert_eq!(get("one", 1000, true, true), is("one", 1), "known again");
        assert_eq!(get("two", 2000, true, true), is("two", 2), "changed");
        assert_eq!(get("two", 3000, true, true), is("two", 2), "only touched");
        assert_eq!(get("two", 3000, false, true), is("two", 2), "marked then");
        assert_eq!(
            get("six", 4000, false, false),
            is("two", 3),
            "the older one"
        );
        assert_eq!(get("six", 4000, false, true), is("six", 4));
        assert!(get("seven", 5000, true, false).is_err(), "another size");
    }

    /// A file put in the library since its catalog was read is found, with one ask more; one
    /// it doesn't have is refused after that one, a copy here or not.
    #[test]
    fn a_name_not_in_the_known_catalog_is_asked_for_once_more() {
        let dir = idn_common::testing::TempDir::new("switcher-library-new");
        let files = files_in(&dir);
        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        let asks = std::cell::Cell::new(0);
        let look = |since: Option<Instant>| -> Result<(Found<()>, Instant), No> {
            if since.is_none() {
                return Ok((with_item("old.mp4"), before));
            }
            asks.set(asks.get() + 1);
            Ok((with_item("new.mp4"), Instant::now()))
        };
        let get = |item: &str| {
            let local = dir.join(item);
            let fetch = |_: &(), _: &str| std::fs::write(&local, b"new").map_err(|e| e.to_string());
            files.of_site::<()>(item, item, &local, &|| false, &look, &fetch)
        };
        assert_eq!(get("old.mp4"), Ok(()));
        assert_eq!(asks.get(), 0);
        assert_eq!(get("new.mp4"), Ok(()));
        assert_eq!(asks.get(), 1);
        assert_eq!(std::fs::read(dir.join("new.mp4")).unwrap(), b"new");
        std::fs::write(dir.join("none.mp4"), b"left").unwrap();
        assert_eq!(
            get("none.mp4"),
            Err("none.mp4: not in the site's library".into())
        );
        assert_eq!(asks.get(), 2);
    }
}
