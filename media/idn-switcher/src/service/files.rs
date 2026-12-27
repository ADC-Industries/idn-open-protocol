//! Files: where recordings go, pictures and lists read from files, slideshows' pictures,
//! and waiting for a change of the state.

use super::*;
use idn_open_protocol::node::folders::OwnFolder;

/// The recordings folder: the one set (`own`: [`ServiceConfig::recordings`]), else
/// Videos\IDN Recordings in the user's home (`None` without a home). Started from the Start
/// menu, the switcher runs in its install folder, which it can't write (and the file would
/// be hard to find there).
pub(super) fn recordings_dir(own: Option<std::path::PathBuf>) -> Option<std::path::PathBuf> {
    if own.is_some() {
        return own;
    }
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|home| {
        std::path::PathBuf::from(home)
            .join("Videos")
            .join("IDN Recordings")
    })
}

/// The recordings folder set, `p`, as a full path, for a switcher whose own folder is
/// `dir`. Refused: one on another computer (allowed, any network path would be reached for),
/// and one `dir` is in or is (its credentials would be local files anyone may show).
pub(super) fn set_recordings(
    p: &std::path::Path,
    dir: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let shown = p.display();
    if idn_common::fsutil::on_network(p) {
        return Err(format!(
            "recordings folder {shown}: a folder on this machine"
        ));
    }
    let full = |p: &std::path::Path| {
        let p = std::path::absolute(p).map_err(|e| format!("recordings folder {shown}: {e}"))?;
        // (Links followed, for what is there.)
        Ok::<_, String>(p.canonicalize().unwrap_or(p))
    };
    if full(dir)?.starts_with(full(p)?) {
        return Err(format!(
            "recordings folder {shown}: not the switcher's own folder, nor one around it"
        ));
    }
    std::path::absolute(p).map_err(|e| format!("recordings folder {shown}: {e}"))
}

/// What the switcher has of its own for the machine's cloud backup: its recordings folder
/// (`recordings`) and the daily copies of its settings, in `dir`.
fn own_folders(dir: &std::path::Path, recordings: Option<&std::path::Path>) -> Vec<OwnFolder> {
    let mut own = vec![OwnFolder::settings("switcher", dir)];
    if let Some(rec) = recordings {
        own.insert(0, OwnFolder::recordings("switcher", rec));
    }
    own
}

/// Tells the machine's Node the folders the switcher (its own folder `dir`, its recordings
/// in `recordings`) has for the cloud backup.
pub(super) fn tell_folders(
    node: &Arc<idn_open_protocol::node::Node>,
    dir: &std::path::Path,
    recordings: Option<&std::path::Path>,
) {
    node.keep_telling_folders(own_folders(dir, recordings));
}

/// Why a local file or folder is refused (§S.17a).
pub(super) fn not_allowed(name: &str) -> String {
    format!("{name}: not in the switcher's media, recordings or files folder")
}

/// The folders local files and folders may be in (§S.17a): `fixed` (the switcher's own
/// folder, the media folder known at its start, the recordings folder) and the Node's
/// media folder as it is now (it may have been moved since).
pub(super) fn allowed_roots(
    fixed: &[std::path::PathBuf],
    node: Option<&idn_open_protocol::node::Node>,
) -> Vec<std::path::PathBuf> {
    let mut roots = fixed.to_vec();
    if let Some(m) = node.and_then(|n| n.media_dir().ok())
        && !roots.contains(&m)
    {
        roots.push(m);
    }
    roots
}

/// `p` (absolute) if it is inside one of `roots` (§S.17a): a file or folder there is
/// resolved (links followed, `..` gone) and must end inside; one not there yet (a
/// slideshow's picture, read when shown) must have its nearest existing folder inside and
/// nothing but plain names below that. Anything else there (a device, a dangling link) is
/// refused. (any absolute path was taken.)
pub(super) fn within(
    roots: &[std::path::PathBuf],
    p: &std::path::Path,
) -> Option<std::path::PathBuf> {
    use idn_common::fsutil::{dir_inside, file_inside, on_network};
    // (A network path refused before it is touched: Windows would connect and offer the
    // user's credentials.)
    if !p.is_absolute() || on_network(p) {
        return None;
    }
    if p.symlink_metadata().is_ok() {
        return file_inside(roots, p, None).or_else(|| dir_inside(roots, p, None));
    }
    let mut base = p.parent();
    while let Some(b) = base {
        if b.symlink_metadata().is_ok() {
            break;
        }
        base = b.parent();
    }
    let base = base?;
    let tail = p.strip_prefix(base).ok()?;
    if tail
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(dir_inside(roots, base, None)?.join(tail))
}

/// Where a recording goes (§S.7): a name without a folder, or a relative path, in the
/// recordings folder `base` (made if missing; without one, a caller gives the switcher's own
/// files' folder, never its folder itself, which holds its credentials); any file only inside the allowed folders `roots` (the recordings, media or switcher's
/// folder), its folder existing there (any absolute path, and relative ones with `..`,
/// were written).
/// A name already taken gets " (2)", " (3)", … before its extension: the muxer opened
/// it for writing and an earlier recording of the same name was lost. The file is made here
/// (empty): given up again unless it is [kept](NewFile::keep).
#[cfg(feature = "ffmpeg")]
pub(super) fn recording_path(
    f: &str,
    base: &std::path::Path,
    roots: &[std::path::PathBuf],
) -> Result<NewFile, String> {
    let p = std::path::Path::new(f.trim());
    if p.as_os_str().is_empty() {
        return Err("file: a .mp4 or .mkv path".into());
    }
    if !p.is_absolute() {
        // Its folder below the recordings folder made, for plain names only.
        let plain = p
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        let dir = match p.parent() {
            Some(d) if plain => base.join(d),
            _ => base.to_path_buf(),
        };
        let _ = std::fs::create_dir_all(dir);
    }
    let mut roots = roots.to_vec();
    if !roots.iter().any(|r| r == base) {
        roots.push(base.to_path_buf());
    }
    let path = idn_common::fsutil::new_file_inside(&roots, p, Some(base));
    free_name(path.ok_or_else(|| not_allowed(f))?).map_err(|e| format!("{f}: {e}"))
}

/// The file of a recording about to start, made empty to take its name: removed again when
/// this is dropped with nothing written in it (the recording couldn't start), unless
/// [kept](Self::keep).
#[cfg(feature = "ffmpeg")]
#[derive(Debug)]
pub(super) struct NewFile {
    path: std::path::PathBuf,
    /// Made here, not one that was there.
    made: bool,
    /// One in the library: its mark while it is written.
    pub(super) mark: Option<recordings::Mark>,
}

#[cfg(feature = "ffmpeg")]
impl NewFile {
    pub(super) fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The recording runs: the file is its own from now on.
    pub(super) fn keep(mut self) -> std::path::PathBuf {
        self.made = false;
        std::mem::take(&mut self.path)
    }
}

#[cfg(feature = "ffmpeg")]
impl Drop for NewFile {
    fn drop(&mut self) {
        if self.made && std::fs::metadata(&self.path).is_ok_and(|m| m.len() == 0) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The container a recording's file name asks for: Matroska for `.mkv` in any case, else
/// MP4.
#[cfg(feature = "ffmpeg")]
pub(super) fn container_of(name: &str) -> idn_ffmpeg::gateway::Container {
    use idn_ffmpeg::gateway::Container;
    let mkv = std::path::Path::new(name.trim())
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mkv"));
    if mkv { Container::Mkv } else { Container::Mp4 }
}

/// The file `p` made, or the first of its numbered names that is free. The error of a folder
/// that takes no new file: the recording doesn't start. (It was written over the earlier one
/// of its name.)
#[cfg(feature = "ffmpeg")]
fn free_name(p: std::path::PathBuf) -> std::io::Result<NewFile> {
    // Each name is taken by making its file (empty, the recording writes over it): two
    // recordings started together found the same name free and one overwrote the other.
    let take = |c: std::path::PathBuf| {
        let mut new = std::fs::OpenOptions::new();
        match new.write(true).create_new(true).open(&c) {
            Ok(_) => Ok(Some(NewFile {
                path: c,
                made: true,
                mark: None,
            })),
            // (A folder of that name, too: Windows says that otherwise.)
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || c.is_dir() => Ok(None),
            Err(e) => Err(e),
        }
    };
    if let Some(made) = take(p.clone())? {
        return Ok(made);
    }
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for n in 2..10_000 {
        let next = p.with_file_name(idn_common::fsutil::numbered_name(&name, n));
        if let Some(made) = take(next)? {
            return Ok(made);
        }
    }
    let why = "every name like it is taken";
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, why))
}

/// A recording's folder (its disk is watched), or `None` for a stream.
#[cfg(feature = "ffmpeg")]
pub(super) fn recording_dir(target: &str) -> Option<std::path::PathBuf> {
    if target.contains("://") {
        return None;
    }
    let p = std::path::Path::new(target);
    Some(match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    })
}

/// A picture file, by its name: shown as a still, not played.
#[cfg(feature = "ffmpeg")]
/// A picture file read whole (any size, its alpha kept).
#[cfg(feature = "ffmpeg")]
pub(super) fn load_picture(path: &str) -> Result<Frame, String> {
    let p = idn_ffmpeg::player::still(path).map_err(|e| e.to_string())?;
    // The decoder's planes moved in, not copied (nobody else holds them).
    let planes = std::sync::Arc::try_unwrap(p.planes).unwrap_or_else(|a| (*a).clone());
    let mut planes = planes.into_iter().map(|p| p.data);
    let (y, cb, cr) = (
        planes.next().unwrap_or_default(),
        planes.next().unwrap_or_default(),
        planes.next().unwrap_or_default(),
    );
    let mut f = Frame::from_planes(p.width, p.height, crate::frame::Sampling::S422, y, cb, cr);
    // Its alpha, for a layer keyed over the whole picture.
    f.a = planes.next();
    Ok(f)
}

/// A picture file for a title (a logo): RGBA from the decoder, drawn with the title's
/// other graphics as it is.
#[cfg(feature = "ffmpeg")]
pub(super) fn load_title_picture(path: &str) -> Result<crate::title::Picture, String> {
    let (w, h, rgba) = idn_ffmpeg::player::still_rgba(path).map_err(|e| e.to_string())?;
    Ok(crate::title::Picture::from_rgba(w, h, &rgba, false))
}

/// The items the player plays, of a list as kept ([`list_made`]).
#[cfg(feature = "ffmpeg")]
pub(super) fn list_items(
    made: &Value,
    files: &MediaFiles,
) -> Result<Vec<idn_ffmpeg::player::ListItem>, String> {
    made["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| {
            Ok(idn_ffmpeg::player::ListItem {
                // A relative or library name: the file it points to (§S.18).
                path: files.resolve(i["path"].as_str().unwrap_or_default())?,
                seconds: i["seconds"].as_f64().unwrap_or(5.0) as f32,
                id: i["id"].as_u64(),
            })
        })
        .collect()
}

/// The ids the player gave the items (`playing`, in the same order), into a list as kept.
#[cfg(feature = "ffmpeg")]
pub(super) fn number_items(made: &mut Value, playing: &[idn_ffmpeg::player::ListItem]) {
    for (i, p) in made["items"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .zip(playing)
    {
        i["id"] = json!(p.id);
    }
}

/// The files in `folder` ([`MediaFiles::listing`]) that `wanted` takes, by name (capitals
/// or not), each named as the folder is: `FOLDER/NAME` for one named inside the media
/// folder, else a full path.
fn files_in(
    folder: &str,
    media: &MediaFiles,
    wanted: impl Fn(&str) -> bool,
) -> Result<Vec<String>, String> {
    let relative = !std::path::Path::new(folder).is_absolute();
    let mut found: Vec<String> = media
        .listing(folder)?
        .into_iter()
        .map(|e| {
            if relative {
                format!(
                    "{}/{}",
                    folder.trim_end_matches(['/', '\\']),
                    e.file_name().to_string_lossy()
                )
            } else {
                e.path().to_string_lossy().into_owned()
            }
        })
        .filter(|p| wanted(p))
        .collect();
    found.sort_by_key(|p| p.to_lowercase());
    Ok(found)
}

/// A list as kept, from the API's JSON: its items each `{"path", "seconds"}`, with the `id`
/// it was given with (paths, or such items; a folder's videos, sound files and pictures by
/// name, read now; `from`: files separated by `|`, or a folder), `loop`, `shuffle`.
pub(super) fn list_made(v: &Value, media: &MediaFiles) -> Result<Value, String> {
    let secs = v["seconds"].as_f64().unwrap_or(5.0).clamp(0.1, 3600.0);
    let mut items: Vec<Value> = v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| match i {
            Value::String(p) => Some(json!({"path": p, "seconds": secs})),
            o if o["path"].is_string() => {
                let mut i = json!({
                    "path": o["path"],
                    "seconds": o["seconds"].as_f64().unwrap_or(secs).clamp(0.1, 3600.0),
                });
                if let Some(id) = o["id"].as_u64() {
                    i["id"] = json!(id);
                }
                Some(i)
            }
            _ => None,
        })
        .collect();
    // `from`: files separated by `|`, or a folder (one name that is a folder, or has no
    // extension: "Easter.2026" is a folder when there is one).
    let (files, from_dir) = v["from"].as_str().map_or((Vec::new(), None), |f| {
        rules::split_from(f, |p| !media.is_dir(p) && rules::has_extension(p))
    });
    items.extend(
        files
            .into_iter()
            .map(|p| json!({"path": p, "seconds": secs})),
    );
    for folder in v["folder"].as_str().into_iter().chain(from_dir.as_deref()) {
        if folder.starts_with("library:") {
            return Err(
                "a list from the library: give its items (library:FOLDER/FILE each)".into(),
            );
        }
        let is_media = |p: &str| {
            let p = p.to_ascii_lowercase();
            is_picture(&p)
                || [
                    ".mp4", ".mov", ".mkv", ".m4v", ".webm", ".avi", ".mpg", ".mpeg", ".ts",
                    ".mxf", ".mp3", ".wav", ".m4a", ".aac", ".flac", ".ogg",
                ]
                .iter()
                .any(|e| p.ends_with(e))
        };
        items.extend(
            files_in(folder, media, is_media)?
                .into_iter()
                .map(|p| json!({"path": p, "seconds": secs})),
        );
    }
    if items.len() > 1000 {
        return Err("a list: at most 1000 items".into());
    }
    Ok(json!({
        "items": items,
        "loop": v["loop"].as_bool().unwrap_or(true),
        "shuffle": v["shuffle"].as_bool().unwrap_or(false),
    }))
}

/// A slideshow from the API's JSON: `pictures` (files) or `folder` (its pictures, by name)
/// or `from` (files separated by `|`, or a folder), `every` and `fade` seconds, `loop`,
/// `shuffle`. Names are read as a file input's ([`MediaFiles::resolve`]: a name without a
/// folder of its own in the media folder, no "..", a full path only inside the allowed
/// folders), and kept so (a folder's pictures by
/// `FOLDER/NAME` when the folder was named inside the media folder), as lists keep theirs.
pub(super) fn slideshow_from_json(v: &Value, media: &MediaFiles) -> Result<Slideshow, String> {
    let mut pictures: Vec<String> = v["pictures"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .collect();
    // `from`: files separated by `|`, or a folder (one name that is a folder, or isn't a
    // picture's).
    let (files, from_dir) = v["from"].as_str().map_or((Vec::new(), None), |f| {
        rules::split_from(f, |p| !media.is_dir(p) && is_picture(p))
    });
    pictures.extend(files);
    // (Inside the allowed folders, no "..": checked now, and again as each is read.)
    for p in &pictures {
        media.resolve(p)?;
    }
    for folder in v["folder"].as_str().into_iter().chain(from_dir.as_deref()) {
        if folder.starts_with("library:") {
            return Err(
                "a slideshow from the library: give its pictures (library:FOLDER/FILE each)".into(),
            );
        }
        pictures.extend(files_in(folder, media, is_picture)?);
    }
    if pictures.is_empty() {
        return Err("slideshow: no pictures (give pictures or a folder of them)".into());
    }
    Ok(Slideshow {
        pictures,
        every: v["every"].as_f64().unwrap_or(5.0) as f32,
        fade: v["fade"].as_f64().unwrap_or(1.0) as f32,
        looped: v["loop"].as_bool().unwrap_or(true),
        shuffle: v["shuffle"].as_bool().unwrap_or(false),
    })
}

pub(super) fn is_picture(path: &str) -> bool {
    [
        ".png", ".jpg", ".jpeg", ".bmp", ".gif", ".tif", ".tiff", ".webp",
    ]
    .iter()
    .any(|e| path.to_ascii_lowercase().ends_with(e))
}

/// Waits up to `max` for the switcher's state to really change past `version` (its
/// [`state_version`](crate::Switcher::state_version): the timers' seconds don't count, so
/// a watcher of real changes doesn't build the state again each second while a timer
/// runs), without holding the service between short waits (a host's drop of it isn't held
/// up, nor run on a background thread): the state version now, or `None` once the service
/// is gone.
pub(super) fn wait_change_weak(
    service: &std::sync::Weak<Service>,
    version: u64,
    max: Duration,
) -> Option<u64> {
    let end = Instant::now() + max;
    loop {
        let sw = service.upgrade()?.sw.clone();
        let left = end.saturating_duration_since(Instant::now());
        let v = sw.wait_state_change(version, left.min(Duration::from_millis(250)));
        if v != version || left.is_zero() {
            return Some(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name that is taken gives the next one; a folder that takes no file is an error, not
    /// a recording over the file there.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn a_recordings_name_is_free_or_an_error() {
        let dir = idn_common::testing::TempDir::new("switcher-free-name");
        let file = dir.join("cam.mp4");
        std::fs::write(&file, b"earlier").unwrap();
        let next = free_name(file.clone()).unwrap();
        assert_eq!(next.path(), dir.join("cam (2).mp4"));
        // (A file where the folder should be.)
        assert!(free_name(file.join("cam.mp4")).is_err());
        assert!(free_name(dir.join("away/cam.mp4")).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"earlier");
    }

    #[test]
    fn the_switcher_says_its_own_folders() {
        let dir = std::path::Path::new("/srv/switcher");
        let rec = std::path::PathBuf::from("/mnt/disk/services");
        // (The one set, else the user's.)
        assert_eq!(recordings_dir(Some(rec.clone())), Some(rec.clone()));
        if let Some(users) = recordings_dir(None) {
            assert!(users.ends_with("Videos/IDN Recordings"), "{users:?}");
        }
        let own = own_folders(dir, Some(&rec));
        let of = |name: &str| own.iter().find(|f| f.name == name).map(|f| f.path.clone());
        assert_eq!(of("recordings-switcher"), Some(rec));
        assert_eq!(
            of("settings-switcher"),
            Some(dir.join(idn_common::fsutil::SETTINGS_BACKUPS))
        );
        assert_eq!(own_folders(dir, None).len(), 1);
    }

    /// A folder's files, for a slideshow (its pictures) and for a list (videos and sound
    /// files too): by name, capitals or not, other files left out.
    #[test]
    fn a_folder_gives_its_files_by_name() {
        let d = idn_common::testing::TempDir::new("switcher-folder-files");
        for f in ["b.PNG", "A.jpg", "c.mp4", "notes.txt"] {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        let media = MediaFiles {
            node: NodeCell::default(),
            late: std::sync::atomic::AtomicBool::new(false),
            roots: vec![d.path().to_path_buf()],
            own: d.path().to_path_buf(),
            library: Default::default(),
            fetching: Arc::default(),
            trying: Arc::default(),
            asking: Arc::default(),
            opening: Arc::default(),
            held: Default::default(),
        };
        let v = json!({"folder": d.path()});
        let names = |paths: Vec<String>| -> Vec<String> {
            let name = |p: &String| p.rsplit(['/', '\\']).next().unwrap().to_owned();
            assert!(paths.iter().all(|p| std::path::Path::new(p).is_absolute()));
            paths.iter().map(name).collect()
        };
        let show = slideshow_from_json(&v, &media).unwrap();
        assert_eq!(names(show.pictures), ["A.jpg", "b.PNG"]);
        let list = list_made(&v, &media).unwrap();
        let items = list["items"].as_array().unwrap();
        let paths = items.iter().map(|i| i["path"].as_str().unwrap().to_owned());
        assert_eq!(names(paths.collect()), ["A.jpg", "b.PNG", "c.mp4"]);
    }

    #[test]
    fn a_recordings_folder_is_never_around_the_switchers_own() {
        let d = idn_common::testing::TempDir::new("switcher-rec-set");
        let dir = d.join("switcher");
        std::fs::create_dir_all(&dir).unwrap();
        for bad in [dir.as_path(), d.path()] {
            assert!(set_recordings(bad, &dir).is_err(), "{bad:?}");
        }
        for ok in [d.join("rec"), dir.join("recordings")] {
            assert_eq!(set_recordings(&ok, &dir), Ok(ok));
        }
        let relative = set_recordings(std::path::Path::new("rec"), &dir).unwrap();
        assert!(relative.is_absolute() && relative.ends_with("rec"));
    }
}
