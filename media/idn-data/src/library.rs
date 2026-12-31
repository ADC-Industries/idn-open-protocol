//! The media folder as a library, on IDN Data's side (idn-data.md §D.8, roadmap R.23).
//! The folder is the Node's media folder; the Node keeps its index (media library v2,
//! `idn_library::index`: lasting ids, titles and tags, items held in use,
//! the trash) and serves it to the site when its library is on (idn-node.md §N.26).
//! Here: what is found of each item (length, size in pixels, codec; a thumbnail) in
//! `.library/library.json` by its lasting id; a preview copy of each video that isn't
//! small already (on a thread of its own); all by the library's own makers
//! ([`idn_library::proxy::make`]), as a library a program serves itself makes them, in the
//! media worker ([`idn_common::media_worker`]: no FFmpeg here); the downloads programs ask for
//! (`.library/requests/`), done into the library and their state written back; and the
//! API's changes (titles, tags, moves, deletes, uploads), made through the Node
//! ([`Keeper`]) so ids last and an item in use isn't moved or deleted by mistake. Folders
//! are made and removed here (they aren't items).

use crate::downloads::{Downloads, JobState, folder_in};
use idn_common::fsutil::{Saved, read_saved};
use idn_common::sync::LockOk as _;
use idn_library::index::Index;
use idn_library::proxy::make::{
    self, Copies, ProbeWaits, Thumb, probe, try_thumbnail, wants_thumb,
};
use idn_library::server::{UPLOADS_DIR, room_for};
use idn_library::{self as lib, META_DIR, META_FILE};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Whether a request's state is its last: done, failed or cancelled.
fn finished(state: &Value) -> bool {
    matches!(
        state["state"].as_str(),
        Some("done" | "failed" | "cancelled")
    )
}

/// A request file that can't be read is taken as still being written this long after its
/// last write; after that it fails.
const REQUEST_SETTLE: Duration = Duration::from_secs(10);

/// Whether `path` was written within [`REQUEST_SETTLE`] (or its time can't be read).
fn written_lately(path: &Path) -> bool {
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    age.is_none_or(|a| a < REQUEST_SETTLE)
}

/// A partial upload not written to for this long is given up on: its pieces are removed
/// (looked for at start, then each [`UPLOAD_SWEEP_EVERY`] seconds).
const UPLOAD_ABANDONED: Duration = Duration::from_secs(24 * 3600);
const UPLOAD_SWEEP_EVERY: u32 = 3600;

/// How often every item is looked at though the library's files are as they were.
const WHOLE_EVERY: Duration = Duration::from_secs(300);

/// What a refresh went by: the size and time of each of the library's files (the index's
/// snapshot and journal, [`META_FILE`]; each by itself, as one may get an older time than
/// another had), whether there was a media worker, and when.
struct Round {
    files: [Option<(u64, SystemTime)>; 3],
    worker: bool,
    at: Instant,
}

/// The partial uploads in `uploads` (a folder each) not written to for `older`, removed.
fn sweep_uploads(uploads: &Path, older: Duration) {
    let Ok(rd) = std::fs::read_dir(uploads) else {
        return;
    };
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    for e in rd.filter_map(Result::ok) {
        let p = e.path();
        // Its last write: its newest piece's (each piece is appended), else the folder's
        // own time (none written yet).
        let last = std::fs::read_dir(&p)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|f| mtime(&f.path()))
            .max()
            .or_else(|| mtime(&p));
        if last.is_some_and(|t| t.elapsed().is_ok_and(|age| age >= older)) {
            let _ = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        }
    }
}

/// Where the library's index is changed: `{"op", …}` in, the answer out
/// (`LibraryServer::local`). The machine's IDN Node, which keeps the index (its `library`
/// request); a library server in this program in the tests.
pub type Keeper = Arc<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

/// Said when there is no Node to change the library through.
const NO_KEEPER: &str = "no IDN Node on this machine: the library's items are changed through it";

/// The library at `dir`, on IDN Data's side.
pub struct Library {
    dir: PathBuf,
    downloads: Arc<Downloads>,
    /// The index's keeper (none without a Node: the library is read only).
    keeper: Option<Keeper>,
    /// One writer of `library.json` at a time.
    writing: Mutex<()>,
    /// Requests being downloaded: request id → download job.
    jobs: Mutex<BTreeMap<String, u64>>,
    /// Requests seen finished (their `N.state` done, failed or cancelled): not read
    /// again each second.
    finished: Mutex<HashSet<String>>,
    /// How requests ended whose `N.state` couldn't be written yet: written as soon as it can
    /// be. (The download gone from the list by then, a request that was done was told as
    /// failed.)
    ended: Mutex<BTreeMap<String, Value>>,
    /// What was found of items and couldn't be written into [`META_FILE`], and why, for the
    /// next refresh to write.
    unkept: Mutex<(BTreeMap<String, Value>, Option<String>)>,
    /// Items whose probe ran out of time or found no file: not probed again until their wait
    /// is over (growing while it goes on), or their file changes.
    probe_waits: Mutex<ProbeWaits>,
    /// Why nothing can be found of items now (no media worker), as the last look had it.
    no_worker: Mutex<Option<String>>,
    /// The videos to look at for a preview copy, as the last refresh found them, made on
    /// a thread of their own ([`Copies::next`]; the state in [`META_FILE`]).
    copies: Copies,
    stop: Arc<AtomicBool>,
}

impl Library {
    pub fn new(dir: PathBuf, downloads: Arc<Downloads>, keeper: Option<Keeper>) -> Arc<Library> {
        let stop = Arc::new(AtomicBool::new(false));
        Arc::new(Library {
            copies: Copies::new(&dir, stop.clone()),
            dir,
            downloads,
            keeper,
            writing: Mutex::new(()),
            jobs: Mutex::new(BTreeMap::new()),
            finished: Mutex::new(HashSet::new()),
            ended: Mutex::new(BTreeMap::new()),
            unkept: Mutex::default(),
            probe_waits: Mutex::new(ProbeWaits::default()),
            no_worker: Mutex::new(None),
            stop,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Keeps it going: metadata for new and changed items looked for every 20 s, programs'
    /// download requests every second, abandoned uploads removed at start and each hour,
    /// preview copies one at a time. The requests on a thread of their own: a long
    /// refresh (a probe and a thumbnail an item at a time) held them up for minutes; the
    /// copies on another (each takes minutes).
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || {
            let mut k = 0u32;
            let mut last = None;
            while !me.stop.load(Ordering::Relaxed) {
                if k.is_multiple_of(20) {
                    me.refresh_if_changed(&mut last);
                }
                if k.is_multiple_of(UPLOAD_SWEEP_EVERY) {
                    sweep_uploads(&me.dir.join(META_DIR).join(UPLOADS_DIR), UPLOAD_ABANDONED);
                }
                k += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let me = self.clone();
        std::thread::spawn(move || {
            while !me.stop.load(Ordering::Relaxed) {
                me.requests();
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let me = self.clone();
        std::thread::spawn(move || {
            me.copies.sweep_parts();
            while !me.stop.load(Ordering::Relaxed) {
                if !me.copies.next(&*me) {
                    me.copies.idle(Duration::from_secs(5));
                }
            }
        });
    }

    /// Asks the index's keeper (`{"op", …}`).
    fn keep(&self, v: Value) -> Result<Value, String> {
        match &self.keeper {
            Some(k) => k(&v),
            None => Err(NO_KEEPER.into()),
        }
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join(META_DIR).join(META_FILE)
    }

    /// Changes the metadata with `f` (on the items' map), written atomically.
    fn edit(&self, f: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
        let _one = self.writing.lock_ok();
        // A damaged file is set aside (and said), and one that can't be read now left as it
        // is and the change refused: not read as empty and saved over with every title and
        // tag gone. Written to the disk before it takes the old one's place (a power cut
        // left it empty).
        let path = self.meta_path();
        let mut items: Map<String, Value> = match read_saved(&path, |b| {
            serde_json::from_slice::<Value>(b).ok()?["items"]
                .as_object()
                .cloned()
        }) {
            Saved::Read(m) => m.unwrap_or_default(),
            Saved::Unread(e) => return Err(e),
            Saved::Damaged(e) => {
                idn_open_protocol::log::log(&format!("library: {e}"));
                Map::new()
            }
        };
        f(&mut items);
        let d = self.dir.join(META_DIR);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        idn_common::fsutil::write_atomic(&path, json!({"items": items}).to_string().as_bytes())
            .map_err(|e| e.to_string())
    }

    /// What is found of each item made new where its file changed: its facts, a
    /// thumbnail (its preview copy goes, made again on the copies' thread). Items gone
    /// (and out of the trash) are forgotten, their thumbnails and copies too. The copies'
    /// thread is given the videos to look at.
    pub fn refresh(&self) {
        // (The keeper looks at the folder first: new files get their ids.)
        let _ = self.keep(json!({"op": "rescan"}));
        self.look_through();
    }

    /// [`refresh`](Self::refresh), but no item is looked at while there is nothing new: the
    /// library's files as at `last`, nothing found that is still to be written, no item whose
    /// probe is to be tried again, a media worker there or not as before. Every
    /// [`WHOLE_EVERY`] all the same. (The whole index was read every 20 s.) Whether they
    /// were looked at.
    fn refresh_if_changed(&self, last: &mut Option<Round>) -> bool {
        let _ = self.keep(json!({"op": "rescan"}));
        let meta = self.dir.join(META_DIR);
        // (Taken before they are read: what is written meanwhile is news to the next.)
        let now = Round {
            files: [lib::index::INDEX_FILE, lib::index::JOURNAL_FILE, META_FILE].map(|f| {
                let m = std::fs::metadata(meta.join(f)).ok()?;
                Some((m.len(), m.modified().ok()?))
            }),
            worker: make::can_thumb().is_ok(),
            at: Instant::now(),
        };
        let waits = !self.unkept.lock_ok().0.is_empty() || !self.probe_waits.lock_ok().is_empty();
        let same = |l: &Round| {
            l.files == now.files && l.worker == now.worker && l.at.elapsed() < WHOLE_EVERY
        };
        if !waits && last.as_ref().is_some_and(same) {
            return false;
        }
        *last = self.look_through().then_some(now);
        true
    }

    /// Why nothing can be found of items now, nor thumbnails or copies made: there is no
    /// media worker. `None`: there is one.
    pub fn no_worker(&self) -> Option<String> {
        self.no_worker.lock_ok().clone()
    }

    /// [`refresh`](Self::refresh)'s look at every item; `false`: the index can't be read now.
    fn look_through(&self) -> bool {
        let missing = make::can_thumb().err();
        self.no_worker.lock_ok().clone_from(&missing);
        let Ok(ix) = Index::load(&self.dir) else {
            return false;
        };
        let mut known = lib::read_meta(&self.dir);
        let null = Value::Null;
        // (Found before and not written yet: not looked for in the same files again.)
        let mut fresh = std::mem::take(&mut self.unkept.lock_ok().0);
        for e in ix.items() {
            // (A recording is a folder of tracks: its facts are the library's own.)
            // (One still being written: once it is whole.)
            if e.kind == lib::recording::KIND || lib::recording::path_growing(&self.dir, &e.path) {
                continue;
            }
            let k = fresh.get(&e.id).or(known.get(&e.id)).unwrap_or(&null);
            // (One looked at without a media worker: again once there is one.)
            if k["size"].as_u64() == Some(e.size)
                && k["modified"].as_u64() == Some(e.mtime)
                && !(missing.is_none() && k["unprobed"].is_string())
            {
                continue;
            }
            let name = e.path.rsplit('/').next().unwrap_or(&e.path);
            let (Some(kind), Some(path)) = (lib::kind_of(name), ix.full(&e.path)) else {
                continue;
            };
            let file = (e.size, e.mtime);
            // Its probe ran out of time lately, the file as it was: not yet again.
            if self.probe_waits.lock_ok().waiting(&e.id, file) {
                continue;
            }
            // (Without a media worker: kept as an item not looked at.)
            let p = match missing {
                Some(_) => None,
                None => probe(&path),
            };
            // (Nor is one whose file isn't there, renamed since the index was read, kept as an
            // item without details: its size and time stay, so it would never get any.)
            let later = || make::probe_timed_out() || !path.exists();
            if p.is_none() && missing.is_none() && later() {
                self.probe_waits.lock_ok().timed_out(&e.id, file);
                continue;
            }
            let p = p.unwrap_or_default();
            // A sound file's thumbnail is its cover, when it has one.
            let thumb = if missing.is_none() && wants_thumb(kind, &p) {
                let to = lib::thumb_file(&self.dir, &e.id);
                try_thumbnail(&path, kind, p["duration"].as_f64(), &to, &self.stop)
            } else {
                Thumb::Refused
            };
            // (Not made for now: looked at again after a wait.)
            if thumb == Thumb::Later {
                self.probe_waits.lock_ok().timed_out(&e.id, file);
                continue;
            }
            self.probe_waits.lock_ok().probed(&e.id);
            let thumb = thumb == Thumb::Made;
            fresh.insert(
                e.id.clone(),
                json!({
                    "size": e.size, "modified": e.mtime,
                    "duration": p["duration"], "width": p["width"], "height": p["height"],
                    "codec": p["codec"], "thumb": thumb, "alpha": p["alpha"],
                    "audio_tracks": p["audio_tracks"], "sound_tracks": p["sound_tracks"],
                    "unprobed": missing,
                }),
            );
        }
        // (By the facts as found before this refresh: an item probed now is looked at the
        // next time. A copy said ready but not there, removed while the program was down,
        // no longer told ready, and made again.)
        self.copies.forget_gone(self, &mut known);
        self.copies.plan(&ix, &known);
        let ids = kept_ids(&ix);
        self.probe_waits.lock_ok().retain(|id| ids.contains(id));
        let gone = known.keys().any(|k| !ids.contains(k));
        if fresh.is_empty() && !gone {
            return true;
        }
        // What is gone judged by the index now, not as read before the slow work.
        let now = Index::load(&self.dir).map_or(ids, |ix| kept_ids(&ix));
        let dir = self.dir.clone();
        let again = fresh.clone();
        let wrote = self.edit(|items| {
            let gone: Vec<String> = items
                .keys()
                .filter(|k| !now.contains(*k))
                .cloned()
                .collect();
            for id in gone {
                items.remove(&id);
                let _ = std::fs::remove_file(lib::thumb_file(&dir, &id));
                let _ = std::fs::remove_file(lib::proxy_file(&dir, &id));
            }
            for (id, v) in fresh {
                if now.contains(&id) {
                    // A copy of the file as it was: gone (under the same hold as the
                    // copies' thread puts one in place).
                    if items.get(&id).is_some_and(|o| !o["proxy"].is_null()) {
                        let _ = std::fs::remove_file(lib::proxy_file(&dir, &id));
                    }
                    items.insert(id, v);
                }
            }
        });
        // (Said once while it stays so.)
        let mut unkept = self.unkept.lock_ok();
        match wrote {
            Ok(()) => unkept.1 = None,
            Err(e) => {
                if unkept.1.as_ref() != Some(&e) {
                    idn_open_protocol::log::log(&format!(
                        "library: what was found of its items can't be written, tried again: {e}"
                    ));
                }
                *unkept = (again, Some(e));
            }
        }
        true
    }

    /// The downloads programs asked for (`requests/N.json` without `N.state`): started
    /// into the library; their state written to `N.state` as they go.
    fn requests(&self) {
        let rdir = self.dir.join(META_DIR).join("requests");
        let Ok(rd) = std::fs::read_dir(&rdir) else {
            return;
        };
        // The requests there now (a finished one whose files went is forgotten).
        let mut present = HashSet::new();
        for e in rd.filter_map(Result::ok) {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            present.insert(id.to_owned());
            if self.finished.lock_ok().contains(id) {
                continue;
            }
            let state = rdir.join(format!("{id}.state"));
            let ended = self.ended.lock_ok().get(id).cloned();
            if let Some(v) = ended {
                if idn_common::fsutil::write_quick(&state, v.to_string()).is_ok() {
                    self.ended.lock_ok().remove(id);
                    self.finished.lock_ok().insert(id.to_owned());
                }
                continue;
            }
            let job = self.jobs.lock_ok().get(id).copied();
            let v = match job {
                // Not a job of this run: finished (left as it is), or cut short by a
                // restart — said so, not "downloading 40%" for ever.
                None if state.exists() => {
                    let st: Value = std::fs::read(&state)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                        .unwrap_or_default();
                    if finished(&st) {
                        self.finished.lock_ok().insert(id.to_owned());
                        continue;
                    }
                    json!({"state": "failed", "error": "IDN Data restarted during the download: ask again"})
                }
                None => match std::fs::read(e.path())
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                {
                    // Being written still (the Node writes it in place): read again next
                    // time; one that stays unreadable fails (a
                    // half-written one failed for good).
                    None if written_lately(&e.path()) => continue,
                    None => json!({"state": "failed", "error": "the request can't be read"}),
                    Some(req) => {
                        let s = |k: &str| req[k].as_str().unwrap_or("").to_owned();
                        match self.downloads.start_in(
                            &s("url"),
                            &s("choice"),
                            &s("title"),
                            &s("folder"),
                        ) {
                            Ok(j) => {
                                self.jobs.lock_ok().insert(id.to_owned(), j);
                                json!({"state": "queued"})
                            }
                            // As many running as may: it waits its turn (asked again next
                            // time). (No state written: one is an earlier run's, cut short.)
                            Err(x) if x.contains("downloads are running") => continue,
                            Err(x) => json!({"state": "failed", "error": x}),
                        }
                    }
                },
                Some(j) => match self.downloads.job_state(j) {
                    Some(JobState::Starting) => json!({"state": "queued"}),
                    // Its job forgotten (the panel, the API) or pushed off the list before
                    // its end was seen here: ended, not queued for ever.
                    None => {
                        self.jobs.lock_ok().remove(id);
                        json!({"state": "failed", "error": "the download is no longer listed"})
                    }
                    Some(JobState::Downloading { done, total, .. }) => {
                        json!({"state": "downloading", "done": done, "total": total})
                    }
                    Some(JobState::Finishing) => json!({"state": "finishing"}),
                    Some(JobState::Done { file, size, .. }) => {
                        self.jobs.lock_ok().remove(id);
                        let item = file
                            .strip_prefix(&self.dir)
                            .ok()
                            .map(|p| p.to_string_lossy().replace('\\', "/"));
                        json!({"state": "done", "done": size, "total": size, "item": item})
                    }
                    Some(JobState::Failed(x)) => {
                        self.jobs.lock_ok().remove(id);
                        json!({"state": "failed", "error": x})
                    }
                    Some(JobState::Cancelled) => {
                        self.jobs.lock_ok().remove(id);
                        json!({"state": "cancelled"})
                    }
                },
            };
            // Every second while it downloads: whole, but not synced to the disk each time.
            let wrote = idn_common::fsutil::write_quick(&state, v.to_string()).is_ok();
            if finished(&v) {
                if wrote {
                    self.finished.lock_ok().insert(id.to_owned());
                } else {
                    self.ended.lock_ok().insert(id.to_owned(), v);
                }
            }
        }
        self.ended.lock_ok().retain(|id, _| present.contains(id));
        self.finished.lock_ok().retain(|id| present.contains(id));
    }

    /// The catalog (the folder looked at first by the keeper): `library::Catalog` as
    /// JSON. It lists the items whose files are here; while a restore of the library still
    /// brings others back, `coming` (`{"of", "here", "coming", "owed_bytes"}`, the keeper's)
    /// says how many.
    pub fn catalog(&self) -> Result<Value, String> {
        let looked = self.keep(json!({"op": "rescan"}));
        let mut c = lib::server::read_catalog(&self.dir, "")
            .map(|c| c.to_json())
            .map_err(|e| e.to_string())?;
        if let Some(coming) = looked.ok().and_then(|v| v.get("coming").cloned()) {
            c["coming"] = coming;
        }
        Ok(c)
    }

    /// Goes up when the catalog changes: the index or what IDN Data found written (their
    /// files' times, milliseconds).
    pub fn version(&self) -> u64 {
        let ms = |p: PathBuf| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64)
        };
        let meta = self.dir.join(META_DIR);
        ms(meta.join(lib::index::INDEX_FILE))
            .max(ms(meta.join(lib::index::JOURNAL_FILE)))
            .max(ms(meta.join(META_FILE)))
    }

    /// Item `id`'s thumbnail; else why it has none, when that is for want of a media worker.
    pub fn thumb(&self, id: &str) -> Result<Vec<u8>, String> {
        std::fs::read(lib::thumb_file(&self.dir, id)).map_err(|_| make::no_thumbnail(&self.dir, id))
    }

    /// Item `id`'s preview copy (MP4), when it has one.
    pub fn proxy(&self, id: &str) -> Option<PathBuf> {
        Some(lib::proxy_file(&self.dir, id)).filter(|p| p.is_file())
    }

    /// The preview copies' settings changed through the keeper (`{"on"?, "height"?,
    /// "kbps"?}`; none given: as they are): the settings now.
    pub fn previews(&self, v: &Value) -> Result<Value, String> {
        let mut op = json!({"op": "previews"});
        for k in ["on", "height", "kbps"] {
            if !v[k].is_null() {
                op[k] = v[k].clone();
            }
        }
        self.keep(op)
    }

    /// Gives item `id` a title (empty: its file's name) and tags: the item now.
    pub fn set_item(&self, id: &str, title: &str, tags: &[String]) -> Result<Value, String> {
        self.keep(json!({"op": "set", "id": id, "title": title, "tags": tags}))
    }

    /// Deletes item `id` into the library's trash (`by`: who). Refused while a program
    /// holds it in use unless `confirm` types back its file's name or id (`reason` for the
    /// log). The holders overridden.
    pub fn delete(
        &self,
        id: &str,
        by: &str,
        confirm: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Value, String> {
        self.keep(json!({"op": "delete", "id": id, "by": by, "confirm": confirm, "reason": reason}))
    }

    /// The library's trash, newest first: `{"trash_days", "items": [{"id", "path", "size",
    /// "sha256", "at", "by", "holders", "merged"}]}`.
    pub fn trash(&self) -> Result<Value, String> {
        self.keep(json!({"op": "trash"}))
    }

    /// Puts item `id` back from the trash; a copy merged into another as `how` says (`"new"`
    /// or `"unmerge"`). `{"id", "path"}`.
    pub fn restore(&self, id: &str, how: Option<&str>) -> Result<Value, String> {
        self.keep(json!({"op": "restore", "id": id, "how": how}))
    }

    /// Refused while the library's disk is away, as its keeper says: what was put into the
    /// folder then was on the disk under it, hidden once the library's was back.
    fn here(&self) -> Result<(), String> {
        match self.keep(json!({"op": "space"})) {
            Ok(v) if !v["away"].is_null() => Err(idn_common::code::LIBRARY_AWAY.into()),
            _ => Ok(()),
        }
    }

    /// Makes folder `path` ("Backgrounds/Easter").
    pub fn new_folder(&self, path: &str) -> Result<(), String> {
        if path.trim_matches('/').is_empty() {
            return Err("a folder's name".into());
        }
        let folder = folder_in(&self.dir, path)?;
        self.here()?;
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())
    }

    /// Removes folder `path` if it is empty.
    pub fn remove_folder(&self, path: &str) -> Result<(), String> {
        let p = folder_in(&self.dir, path)?;
        if p == self.dir {
            return Err("a folder's name".into());
        }
        std::fs::remove_dir(&p).map_err(|_| "only an empty folder can be removed".into())
    }

    /// Moves item `id` to `folder` (made if new; "NAME (2)" beside one of the same name),
    /// its id kept; refused while held in use unless `confirm` types back its file's name
    /// or id. `{"id", "path"}`.
    pub fn move_item(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Value, String> {
        self.keep(json!({"op": "move", "id": id, "folder": folder, "confirm": confirm}))
    }

    /// A piece of an upload (`offset` into the file `name` for `folder`): appended to its
    /// `.part` in the uploads folder; the last piece (`last`) hands the file to the
    /// keeper, which moves it into the folder ("NAME (2)" beside one of the name; the item
    /// already there when the same file is). The item's id then.
    pub fn upload(
        &self,
        folder: &str,
        name: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<Option<String>, String> {
        if self.keeper.is_none() {
            return Err(NO_KEEPER.into());
        }
        let name = name.rsplit(['/', '\\']).next().unwrap_or("");
        if name.is_empty() || name.starts_with('.') || lib::kind_of(name).is_none() {
            return Err("a video, picture or sound file".into());
        }
        // (Not `C:evil.mp4` or `a.mp4:x` on Windows: outside the library, or a hidden
        // stream.)
        if !lib::safe_name(name) || name.contains(':') {
            return Err("a file name without : or other special characters".into());
        }
        // (The folder checked before any piece is kept: the keeper checks it again.)
        folder_in(&self.dir, folder)?;
        // One upload of a name into a folder at a time: its pieces in a folder of its own.
        let key = idn_common::hex::hex(
            &idn_open_protocol::hash::sha256(format!("{folder}\n{name}").as_bytes())[..8],
        );
        let up = self.dir.join(META_DIR).join(UPLOADS_DIR).join(key);
        // (Asked at an upload's start; a later piece goes only after those before it.)
        if offset == 0 {
            self.here()?;
            std::fs::create_dir_all(&up).map_err(|e| e.to_string())?;
        }
        let part = up.join(format!("{name}.part"));
        let have = std::fs::metadata(&part).map_or(0, |m| m.len());
        if offset == 0 && have > 0 {
            let _ = std::fs::remove_file(&part);
        } else if offset != have {
            return Err(format!(
                "upload: expected the piece at {have}, not {offset}"
            ));
        }
        let free = idn_open_protocol::diag::free_room(&self.dir);
        room_for(free, data.len() as u64)?;
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .and_then(|mut f| f.write_all(data))
            .map_err(|e| e.to_string())?;
        if !last {
            return Ok(None);
        }
        let whole = up.join(name);
        let r = std::fs::rename(&part, &whole)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                self.keep(
                    json!({"op": "import", "path": whole.to_string_lossy(), "folder": folder}),
                )
            });
        // (Taken in, or refused: its pieces go either way.)
        let _ = std::fs::remove_dir_all(&up);
        let v = r?;
        Ok(Some(v["id"].as_str().unwrap_or("").to_owned()))
    }
}

/// The ids whose facts are kept: the items' and the trash's (put back with them).
fn kept_ids(ix: &Index) -> HashSet<String> {
    ix.items()
        .map(|e| e.id.clone())
        .chain(ix.trash().into_iter().map(|t| t.entry.id))
        .collect()
}

/// The preview copies' states kept in [`META_FILE`] with what IDN Data found of each item.
impl make::CopyStore for Library {
    fn facts(&self, id: &str) -> Value {
        lib::read_meta(&self.dir).remove(id).unwrap_or_default()
    }

    fn set_proxy(
        &self,
        id: &str,
        file: (u64, u64),
        v: Value,
        place: Option<make::Place<'_>>,
    ) -> bool {
        let mut done = false;
        // (Under the same hold as a refresh removes an old copy.)
        let _ = self.edit(|items| {
            let Some(e) = items.get_mut(id) else {
                return;
            };
            if e["size"].as_u64() != Some(file.0) || e["modified"].as_u64() != Some(file.1) {
                return;
            }
            e["proxy"] = make::placed(v, place);
            done = true;
        });
        done
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.copies.wake();
    }
}

#[cfg(test)]
mod tests;
