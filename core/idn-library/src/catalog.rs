//! What the library lists: file kinds, items, changes, the catalog, safe names, IDN Data's facts.

use super::*;

/// What an item is, by its file's ending.
pub fn kind_of(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        // (MPEG-1/2, Blu-ray and DVD files, 3GP, Ogg video and Flash video too:
        // formats a host's users added before.)
        "mp4" | "mov" | "mkv" | "m4v" | "webm" | "avi" | "mxf" | "ts" | "mts" | "wmv" | "mpg"
        | "mpeg" | "m2v" | "m2ts" | "vob" | "3gp" | "3g2" | "ogv" | "flv" | "f4v" | "dv"
        | "asf" => "video",
        "jpg" | "jpeg" | "jfif" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "heic"
        | "heif" | "avif" | "tga" => "picture",
        "mp3" | "m4a" | "aac" | "wav" | "flac" | "ogg" | "opus" | "aif" | "aiff" | "wma"
        | "ac3" | "mka" | "caf" => "sound",
        _ => {
            return EXTRA_KINDS.read_ok().get(&ext).copied();
        }
    })
}

/// Endings a host added ([`take_endings`]).
pub(super) static EXTRA_KINDS: std::sync::RwLock<BTreeMap<String, &'static str>> =
    std::sync::RwLock::new(BTreeMap::new());

/// Has every library in this program take files ending in each of `endings` as `kind`
/// (`"video"`, `"picture"` or `"sound"`), beside the endings it takes anyway
/// ([`kind_of`]): a host whose users bring other formats. An
/// ending is letters and digits, at most 8 (no dot); others, or another kind, are an
/// error and nothing is added.
pub fn take_endings(endings: &[&str], kind: &str) -> Result<(), String> {
    let kind: &'static str = match kind {
        "video" => "video",
        "picture" => "picture",
        "sound" => "sound",
        _ => return Err("kind: video, picture or sound".into()),
    };
    let ok =
        |e: &&str| !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric());
    if let Some(bad) = endings.iter().find(|e| !ok(e)) {
        return Err(format!(
            "{bad:?}: an ending is letters and digits, at most 8"
        ));
    }
    let mut extra = EXTRA_KINDS.write_ok();
    for e in endings {
        extra.insert(e.to_ascii_lowercase(), kind);
    }
    Ok(())
}

/// More sound tracks than any file has: a number past it, wherever it comes from, isn't
/// followed.
pub(crate) const SOUND_TRACKS_MOST: usize = 1000;

/// One of a file's sound tracks ([`Item::sound_tracks`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SoundTrack {
    /// Its language as the file says it (`eng`, `es`), if it does.
    pub language: Option<String>,
    /// Its name in the file ("Commentary"), if it has one.
    pub title: Option<String>,
    /// The languages it has transcripts in (the first track's: the item's own).
    pub transcripts: Vec<String>,
}

impl SoundTrack {
    /// The sound tracks facts `f` tell of (`audio_tracks` how many, `sound_tracks` what the
    /// file says of each): none for a file with one, or when it isn't known.
    pub(crate) fn of_facts(f: &Value) -> Vec<SoundTrack> {
        let n = f["audio_tracks"].as_u64().unwrap_or(0);
        let n = n.min(SOUND_TRACKS_MOST as u64) as usize;
        if n < 2 {
            return Vec::new();
        }
        (0..n)
            .map(|k| SoundTrack::from_json(&f["sound_tracks"][k]))
            .collect()
    }

    fn to_json(&self) -> Value {
        json!({"language": self.language, "title": self.title,
            "transcripts": self.transcripts})
    }

    fn from_json(v: &Value) -> SoundTrack {
        SoundTrack {
            language: v["language"].as_str().map(str::to_owned),
            title: v["title"].as_str().map(str::to_owned),
            transcripts: v["transcripts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
        }
    }
}

/// An item attached to another ([`Item::attachments`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attachment {
    pub id: String,
    /// `subtitle`, `lyric-timing`, `colour-table`…
    pub role: String,
}

/// What is still owed of an item a restore is bringing back ([`Item::coming`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coming {
    /// Its files the restore fetches, and those not in yet.
    pub files: u64,
    pub owed_files: u64,
    /// Their bytes, and those of the files not in yet.
    pub bytes: u64,
    /// (Of the file on its way, only what isn't here yet: it falls while one is fetched.)
    pub owed_bytes: u64,
    /// One of its files is on its way now (else it waits for its turn).
    pub fetching: bool,
}

impl Coming {
    /// `{"files", "owed_files", "bytes", "owed_bytes", "fetching"}`.
    pub fn to_json(&self) -> Value {
        json!({"files": self.files, "owed_files": self.owed_files,
            "bytes": self.bytes, "owed_bytes": self.owed_bytes, "fetching": self.fetching})
    }

    fn from_json(v: &Value) -> Option<Coming> {
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        v.is_object().then(|| Coming {
            files: n("files"),
            owed_files: n("owed_files"),
            bytes: n("bytes"),
            owed_bytes: n("owed_bytes"),
            fetching: v["fetching"] == true,
        })
    }
}

/// Where an item's bytes are, and what is under way for it ([`Item::cloud`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cloud {
    /// `local` (only in the library's folder), `both` (there and in the library's bucket, the
    /// same bytes) or `cloud` (only in the bucket: [`Item::archived`]).
    pub state: String,
    /// `up` while it is being sent, `down` while it is being fetched.
    pub moving: Option<String>,
    /// The bytes moved so far, of how many.
    pub done: u64,
    pub total: u64,
    /// In the queue, or held up by a cloud that doesn't answer.
    pub waiting: bool,
    /// Its last job failed, with nothing under way for it since.
    pub failed: Option<CloudFailed>,
    /// How its object was checked after it was sent: `sha256`, or another checksum of what the
    /// store holds (`md5`, `sha1`), or `size`. `None` with no object.
    pub verified: Option<String>,
}

/// A program that holds an item's file in its place ([`Item::held_by`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeldBy {
    /// What for, in the program's own words.
    pub why: String,
    /// The machine it asked from ("" the library's own).
    pub machine: String,
}

/// Why an item's last job in the archive failed ([`Cloud::failed`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CloudFailed {
    /// `copy`, `archive` or `restore`.
    pub what: String,
    pub error: String,
    /// One of [`crate::archive::FAILED_CODES`].
    pub code: String,
}

impl Default for Cloud {
    fn default() -> Cloud {
        Cloud {
            state: crate::index::LOCAL.to_owned(),
            moving: None,
            done: 0,
            total: 0,
            waiting: false,
            failed: None,
            verified: None,
        }
    }
}

impl Cloud {
    /// `{"state", "moving", "done", "total", "waiting", "failed", "verified"}`.
    pub fn to_json(&self) -> Value {
        let failed = self
            .failed
            .as_ref()
            .map(|f| json!({"what": f.what, "error": f.error, "code": f.code}));
        json!({"state": self.state, "moving": self.moving, "done": self.done,
            "total": self.total, "waiting": self.waiting, "failed": failed,
            "verified": self.verified})
    }

    /// As told; one a library that doesn't tell it has: by `archived` alone.
    fn from_json(v: &Value, archived: bool) -> Cloud {
        let text = |v: &Value| v.as_str().map(str::to_owned);
        let state = if archived {
            crate::index::CLOUD
        } else {
            crate::index::LOCAL
        };
        Cloud {
            state: text(&v["state"]).unwrap_or_else(|| state.to_owned()),
            moving: text(&v["moving"]),
            done: v["done"].as_u64().unwrap_or(0),
            total: v["total"].as_u64().unwrap_or(0),
            waiting: v["waiting"] == true,
            failed: v["failed"].is_object().then(|| CloudFailed {
                what: text(&v["failed"]["what"]).unwrap_or_default(),
                error: text(&v["failed"]["error"]).unwrap_or_default(),
                code: text(&v["failed"]["code"]).unwrap_or_default(),
            }),
            verified: text(&v["verified"]),
        }
    }
}

/// One item of the library.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Item {
    /// Its lasting id (16 hex digits): it stays through renames and moves.
    pub id: String,
    /// Its path in the library, with `/` between folders ("Sunday/Welcome.mp4").
    pub path: String,
    /// Its SHA-256 (64 hex digits), once the library worked it out (new big files take a
    /// while).
    pub sha256: Option<String>,
    /// What it is called (its file's name without the ending, unless given).
    pub title: String,
    /// `video`, `picture`, `sound`, `font`, `document`, `subtitle`, `package`, `other`,
    /// or `recording` (a desk's multitrack: a folder in `Recordings/`).
    pub kind: String,
    /// The item it goes with, and its role there (`subtitle`), if attached.
    pub attached_to: Option<String>,
    pub role: String,
    /// The items attached to it.
    pub attachments: Vec<Attachment>,
    /// Programs' own data on it, by holder.
    pub data: BTreeMap<String, Value>,
    /// Goes up with every change to it: a change sent with an older one is refused
    /// (`changed_elsewhere`) unless it says to overwrite.
    pub rev: u64,
    /// Ids merged into it: each answers as this item.
    pub aliases: Vec<String>,
    /// A font's names.
    pub font: Option<FontNames>,
    /// The folder it is in ("" at the top).
    pub folder: String,
    /// Bytes.
    pub size: u64,
    /// When the file last changed, Unix seconds.
    pub modified: u64,
    /// When it was last fetched or played from the library, Unix seconds (kept to the
    /// hour); 0 not known.
    pub used: u64,
    /// A recording, or a file in the library's `Exports/` ([`index::EXPORTS`]): known
    /// from its place.
    pub local_only: bool,
    /// Seconds (video and sound), when known.
    pub duration: Option<f64>,
    /// The picture's width in pixels, when known.
    pub width: Option<u32>,
    /// The picture's height in pixels, when known.
    pub height: Option<u32>,
    /// The video's codec ("h264"), when known.
    pub codec: Option<String>,
    /// Whether the picture has an alpha channel, when known.
    pub alpha: Option<bool>,
    /// How many sound tracks it has, when known.
    pub audio_tracks: Option<u32>,
    /// Its sound tracks, in the file's order, when it has more than one: a transcript's
    /// `track` is a place in this list ([`crate::transcripts`]). Empty for a file with one,
    /// or when it isn't known (then only as far as one has a transcript).
    pub sound_tracks: Vec<SoundTrack>,
    /// Words to find it by ("intro", "Christmas").
    pub tags: Vec<String>,
    /// Whether it has a thumbnail ([`Library::thumbnail`]).
    pub thumb: bool,
    /// Its preview copy, for a video ([`Library::proxy_link`]); `None` when none is known.
    pub proxy: Option<Proxy>,
    /// A recording's facts ([`recording::facts`] without the markers list): its rate,
    /// tracks, length, size, format, how many markers, start and whether it is still
    /// being made (the markers themselves: [`Library::recording`]). `None` for any other
    /// item.
    pub recording: Option<Value>,
    /// A recording in one file (a video switcher's) still being written: it can't be
    /// played, changed, moved or deleted, and its length and picture aren't known until it
    /// is whole. (A multitrack's is in its [`recording`](Self::recording).)
    pub growing: bool,
    /// Its bytes are kept in the library's bucket, not in its folder ([`crate::archive`]):
    /// it plays and fetches from there (slower to start); an edit or a replace needs it
    /// restored first ([`Library::archive_restore`]). The same as `cloud.state` `cloud`.
    pub archived: bool,
    /// Where its bytes are, and what is under way for it.
    pub cloud: Cloud,
    /// A restore is bringing it back and its files are not all here yet: what is owed. It
    /// is listed with its name, size and kind; it can't be played, fetched or changed
    /// until this is `None` ([`crate::COMING`]).
    pub coming: Option<Coming>,
    /// When it was archived (Unix seconds); 0 when it isn't.
    pub archived_at: u64,
    /// Never archived, by the library's rule or asked ([`Library::pin`]).
    pub pinned: bool,
    /// The programs that hold its file in its place now ([`crate::archive::Hold`]).
    pub held_by: Vec<HeldBy>,
    /// Kept from deletes, replaces, merges and rules until unprotected
    /// ([`Library::protect`]): by whom, when.
    pub protected: Option<crate::index::Protected>,
    /// The languages it has transcripts in ([`crate::transcripts`]; a file's with several
    /// sound tracks: its first's, the others' in [`sound_tracks`](Self::sound_tracks); a
    /// recording's: its mix's, its tracks' in its `recording` facts), made on request only.
    pub transcripts: Vec<String>,
}

impl Item {
    /// Its file's name (from its path).
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// As the library sends it.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "path": self.path, "sha256": self.sha256,
            "title": self.title, "kind": self.kind, "folder": self.folder,
            "size": self.size, "modified": self.modified, "used": self.used,
            "local_only": self.local_only,
            "duration": self.duration,
            "width": self.width, "height": self.height, "codec": self.codec,
            "alpha": self.alpha, "audio_tracks": self.audio_tracks,
            "sound_tracks": self.sound_tracks_json(),
            "tags": self.tags, "thumb": self.thumb, "proxy": self.proxy_json(),
            "attached_to": self.attached_to, "role": self.role,
            "attachments": self.attachments_json(), "data": self.data, "rev": self.rev,
            "aliases": self.aliases, "font": self.font_json(),
            "recording": self.recording, "growing": self.growing,
            "archived": self.archived, "archived_at": self.archived_at,
            "cloud": self.cloud.to_json(),
            "coming": self.coming_json(),
            "pinned": self.pinned, "held_by": self.held_by_json(),
            "protected": self.protected_json(),
            "transcripts": self.transcripts,
        })
    }

    pub(super) fn sound_tracks_json(&self) -> Value {
        self.sound_tracks.iter().map(SoundTrack::to_json).collect()
    }

    pub(super) fn coming_json(&self) -> Value {
        self.coming.as_ref().map_or(Value::Null, Coming::to_json)
    }

    fn held_by_json(&self) -> Value {
        json!(
            self.held_by
                .iter()
                .map(|h| json!({"why": h.why, "machine": h.machine}))
                .collect::<Vec<_>>()
        )
    }

    pub(super) fn protected_json(&self) -> Value {
        self.protected
            .as_ref()
            .map_or(Value::Null, |p| json!({"by": p.by, "at": p.at}))
    }

    pub(super) fn attachments_json(&self) -> Value {
        json!(
            self.attachments
                .iter()
                .map(|a| json!({"id": a.id, "role": a.role}))
                .collect::<Vec<_>>()
        )
    }

    pub(super) fn proxy_json(&self) -> Value {
        self.proxy.as_ref().map_or(Value::Null, Proxy::to_json)
    }

    pub(super) fn font_json(&self) -> Value {
        self.font.as_ref().map_or(
            Value::Null,
            |f| json!({"family": f.family, "style": f.style, "weight": f.weight}),
        )
    }

    /// As a program reads it.
    pub fn from_json(v: &Value) -> Option<Item> {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        Some(Item {
            attached_to: v["attached_to"].as_str().map(str::to_owned),
            role: s("role"),
            attachments: v["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| {
                    Some(Attachment {
                        id: a["id"].as_str()?.to_owned(),
                        role: a["role"].as_str().unwrap_or("").to_owned(),
                    })
                })
                .collect(),
            data: v["data"]
                .as_object()
                .map(|d| d.iter().map(|(k, x)| (k.clone(), x.clone())).collect())
                .unwrap_or_default(),
            rev: v["rev"].as_u64().unwrap_or(0),
            aliases: v["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            font: v["font"].as_object().map(|f| FontNames {
                family: f["family"].as_str().unwrap_or("").to_owned(),
                style: f["style"].as_str().unwrap_or("").to_owned(),
                weight: f["weight"].as_u64().unwrap_or(400).min(1000) as u16,
            }),
            id: v["id"].as_str()?.to_owned(),
            path: v["path"].as_str()?.to_owned(),
            sha256: v["sha256"].as_str().map(str::to_owned),
            title: s("title"),
            kind: s("kind"),
            folder: s("folder"),
            size: v["size"].as_u64().unwrap_or(0),
            modified: v["modified"].as_u64().unwrap_or(0),
            used: v["used"].as_u64().unwrap_or(0),
            local_only: v["local_only"] == true,
            duration: v["duration"].as_f64(),
            width: v["width"].as_u64().map(|x| x as u32),
            height: v["height"].as_u64().map(|x| x as u32),
            codec: v["codec"].as_str().map(str::to_owned),
            alpha: v["alpha"].as_bool(),
            audio_tracks: v["audio_tracks"].as_u64().map(|x| x as u32),
            sound_tracks: v["sound_tracks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(SoundTrack::from_json)
                .collect(),
            tags: v["tags"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            thumb: v["thumb"].as_bool().unwrap_or(false),
            proxy: Proxy::from_json(&v["proxy"]),
            recording: v["recording"].is_object().then(|| v["recording"].clone()),
            growing: v["growing"] == true,
            archived: v["archived"] == true,
            cloud: Cloud::from_json(&v["cloud"], v["archived"] == true),
            archived_at: v["archived_at"].as_u64().unwrap_or(0),
            coming: Coming::from_json(&v["coming"]),
            pinned: v["pinned"] == true,
            held_by: v["held_by"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|h| HeldBy {
                    why: h["why"].as_str().unwrap_or("").to_owned(),
                    machine: h["machine"].as_str().unwrap_or("").to_owned(),
                })
                .collect(),
            protected: v["protected"].as_object().map(|p| crate::index::Protected {
                by: p.get("by").and_then(Value::as_str).unwrap_or("").to_owned(),
                at: p.get("at").and_then(Value::as_u64).unwrap_or(0),
                // (Not told: only the library itself goes by it.)
                who: None,
            }),
            transcripts: v["transcripts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
        })
    }
}

/// What happened to an item or a set ([`Library::changes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Change {
    /// Its place.
    pub seq: u64,
    /// `added`, `removed`, `changed`, or `removed_in_use` (deleted although held in use,
    /// confirmed by a person); `set_changed`, `merged`, `unmerged`, `data_changed`.
    pub kind: String,
    /// The item's id (a set's for `set_changed`).
    pub id: String,
    /// The event's other fields (`merged`: `{"into"}`; `set_changed`: `{"what", "rev",
    /// …}`; `data_changed`: `{"holder"}`), if any.
    pub detail: Option<Value>,
}

impl Change {
    /// An event as the feed sends it: `{"seq", "kind", "id"}`, its other fields the
    /// detail.
    pub(crate) fn from_event(e: &Value) -> Change {
        Change {
            seq: e["seq"].as_u64().unwrap_or(0),
            kind: e["kind"].as_str().unwrap_or("").to_owned(),
            id: e["id"].as_str().unwrap_or("").to_owned(),
            detail: e.as_object().and_then(|o| {
                let rest: serde_json::Map<String, Value> = o
                    .iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "seq" | "kind" | "id"))
                    .map(|(k, x)| (k.clone(), x.clone()))
                    .collect();
                (!rest.is_empty()).then_some(Value::Object(rest))
            }),
        }
    }
}

/// The library's contents.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Catalog {
    /// Goes up when anything in it changes (the place of the index's newest change).
    pub version: u64,
    /// The library machine's name.
    pub name: String,
    /// Every folder, by its path ("Sunday", "Backgrounds/Easter").
    pub folders: Vec<String>,
    /// Every item, by id.
    pub items: Vec<Item>,
}

impl Catalog {
    /// As the library sends it.
    pub fn to_json(&self) -> Value {
        json!({
            "version": self.version, "name": self.name, "folders": self.folders,
            "items": self.items.iter().map(Item::to_json).collect::<Vec<_>>(),
        })
    }

    /// As the library sends it, as text: [`Catalog::to_json`] written straight out (a
    /// large library's catalog is megabytes; no tree of values made first).
    pub fn to_json_text(&self) -> Vec<u8> {
        fn put<T: serde::Serialize + ?Sized>(out: &mut Vec<u8>, key: &str, v: &T, first: bool) {
            if !first {
                out.push(b',');
            }
            out.push(b'"');
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(b"\":");
            // (Writing to a Vec doesn't fail; a float that isn't finite is written null.)
            let _ = serde_json::to_writer(&mut *out, v);
        }
        let mut out = Vec::with_capacity(64 + self.items.len() * 300);
        out.push(b'{');
        put(&mut out, "version", &self.version, true);
        put(&mut out, "name", &self.name, false);
        put(&mut out, "folders", &self.folders, false);
        out.extend_from_slice(b",\"items\":[");
        for (i, it) in self.items.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.push(b'{');
            put(&mut out, "id", &it.id, true);
            put(&mut out, "path", &it.path, false);
            put(&mut out, "sha256", &it.sha256, false);
            put(&mut out, "title", &it.title, false);
            put(&mut out, "kind", &it.kind, false);
            put(&mut out, "folder", &it.folder, false);
            put(&mut out, "size", &it.size, false);
            put(&mut out, "modified", &it.modified, false);
            put(&mut out, "used", &it.used, false);
            put(&mut out, "local_only", &it.local_only, false);
            put(&mut out, "duration", &it.duration, false);
            put(&mut out, "width", &it.width, false);
            put(&mut out, "height", &it.height, false);
            put(&mut out, "codec", &it.codec, false);
            put(&mut out, "alpha", &it.alpha, false);
            put(&mut out, "audio_tracks", &it.audio_tracks, false);
            put(&mut out, "sound_tracks", &it.sound_tracks_json(), false);
            put(&mut out, "tags", &it.tags, false);
            put(&mut out, "thumb", &it.thumb, false);
            put(&mut out, "proxy", &it.proxy_json(), false);
            put(&mut out, "attached_to", &it.attached_to, false);
            put(&mut out, "role", &it.role, false);
            put(&mut out, "attachments", &it.attachments_json(), false);
            put(&mut out, "data", &it.data, false);
            put(&mut out, "rev", &it.rev, false);
            put(&mut out, "aliases", &it.aliases, false);
            put(&mut out, "font", &it.font_json(), false);
            put(&mut out, "recording", &it.recording, false);
            put(&mut out, "growing", &it.growing, false);
            put(&mut out, "archived", &it.archived, false);
            put(&mut out, "archived_at", &it.archived_at, false);
            put(&mut out, "cloud", &it.cloud.to_json(), false);
            put(&mut out, "coming", &it.coming_json(), false);
            put(&mut out, "pinned", &it.pinned, false);
            put(&mut out, "held_by", &it.held_by_json(), false);
            put(&mut out, "protected", &it.protected_json(), false);
            put(&mut out, "transcripts", &it.transcripts, false);
            out.push(b'}');
        }
        out.extend_from_slice(b"]}");
        out
    }

    /// As a program reads it.
    pub fn from_json(v: &Value) -> Option<Catalog> {
        Some(Catalog {
            version: v["version"].as_u64().unwrap_or(0),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            folders: v["folders"]
                .as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            items: v["items"]
                .as_array()?
                .iter()
                .filter_map(Item::from_json)
                .collect(),
        })
    }

    /// The item `id`.
    pub fn item(&self, id: &str) -> Option<&Item> {
        // (Sorted by id as the library sends it: found by halves; a list in another order
        // looked through.)
        match self.items.binary_search_by(|i| i.id.as_str().cmp(id)) {
            Ok(i) => Some(&self.items[i]),
            Err(_) => self.items.iter().find(|i| i.id == id),
        }
    }
}

/// A file or folder name the library shows ([`filekinds::shown_name`]: not hidden, not
/// the system's own, not a temp file or a partial download).
pub(super) fn shown(name: &str) -> bool {
    filekinds::shown_name(name)
}

/// What IDN Data found of the item (`m`: its entry in [`META_FILE`]) taken in: only if
/// found for this very file (its size and time).
pub(super) fn apply_meta(it: &mut Item, m: &Value) {
    if m.is_object()
        && m["size"].as_u64() == Some(it.size)
        && m["modified"].as_u64() == Some(it.modified)
    {
        it.duration = m["duration"].as_f64();
        it.width = m["width"].as_u64().map(|x| x as u32);
        it.height = m["height"].as_u64().map(|x| x as u32);
        it.codec = m["codec"].as_str().map(str::to_owned);
        it.alpha = m["alpha"].as_bool();
        it.audio_tracks = m["audio_tracks"].as_u64().map(|x| x as u32);
        it.sound_tracks = SoundTrack::of_facts(m);
        it.thumb = m["thumb"].as_bool().unwrap_or(false);
        it.proxy = Proxy::from_json(&m["proxy"]);
    }
}

/// Whether `id` is a name that stays inside the library's folder on every system: parts
/// split by `/`, none empty, `..`, hidden or with `\\` or NUL, and on Windows no `:` (a
/// drive; Linux names may have one).
pub fn safe_name(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 1000
        && !id.contains(['\\', '\0'])
        && !(cfg!(windows) && id.contains(':'))
        && id
            .split('/')
            .all(|p| !p.is_empty() && p != ".." && shown(p))
}

/// A file name made safe to keep in a folder: no folders, nothing hidden or partial
/// (`.part`), else as [`idn_common::fsutil::to_safe_name`] makes it, at most 200 bytes;
/// `None` when nothing is left.
pub fn safe_file_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    idn_common::fsutil::to_safe_name(base, 200).filter(|s| shown(s))
}

/// The folder in [`META_DIR`] that holds the thumbnails.
pub(crate) const THUMBS_DIR: &str = "thumbs";

/// Where item `id`'s thumbnail is kept (IDN Data makes it, or a library a program serves
/// itself, [`server::LibraryServer::make_thumbnails`]; by its lasting id, so it goes with
/// the item when moved): `.library/thumbs/HASH.jpg`.
pub fn thumb_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(META_DIR)
        .join(THUMBS_DIR)
        .join(format!("{}.jpg", id_hash(id)))
}

/// The name an item's own files are kept by in [`META_DIR`] (its thumbnail, its preview
/// copy): its lasting id's SHA-256, the first 16 bytes in hex.
pub(crate) fn id_hash(id: &str) -> String {
    idn_common::hex::hex(&idn_open_protocol::hash::sha256(id.as_bytes())[..16])
}

/// The library's facts ([`META_FILE`]) as IDN Data writes them: by item id (the lasting
/// one), the file's size and time they were found for, and duration, size in pixels,
/// codec, alpha, sound tracks, thumbnail, preview copy.
pub fn read_meta(dir: &Path) -> BTreeMap<String, Value> {
    load_meta(dir)["items"]
        .as_object()
        .map(|o| o.clone().into_iter().collect())
        .unwrap_or_default()
}

/// [`META_FILE`] as it is, `Null` when there is none, or it can't be read now (said once; it
/// is only read here, and read again the next time). A damaged one is set aside and said
/// (IDN Data writes it again).
pub(super) fn load_meta(dir: &Path) -> Value {
    idn_common::fsutil::read_or_busy(
        &dir.join(META_DIR).join(META_FILE),
        |e| idn_open_protocol::log::log(&format!("library: {e}")),
        |b| serde_json::from_slice(b).ok(),
    )
    .ok()
    .flatten()
    .unwrap_or_default()
}
