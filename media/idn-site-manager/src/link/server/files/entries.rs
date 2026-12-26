//! The index's settings, and the names in the folder as the index holds them.

use super::*;

/// Until the folder has been still this long, its modified time alone isn't trusted: a
/// change in the same tick of the file system's clock (a second or two on some) leaves the
/// time as it was, so until then the folder is listed again at every ask (not needed while
/// the folder is watched). The default of `IDN_FILE_INDEX_STILL_MS`.
pub(in crate::link::server) const STILL_FOR: Duration = Duration::from_secs(2);

/// The index is made again from a full walk when asked this long after the last one: what
/// no time of the folder shows (a program outside writing into a kept file in place, a
/// file system that keeps no folder times) and no watch heard is counted from then on. The
/// default of `IDN_FILE_INDEX_REWALK_S`.
pub(in crate::link::server) const REWALK: Duration = Duration::from_secs(60);

/// The most names the index holds: each takes at most about 320 bytes with the names this
/// store makes (500 with a 255-byte name), so 32 MB for this many (50 MB were every name
/// 255 bytes long). A folder with more is walked at every ask, as before the index, and
/// indexed again [`REWALK`] later. The default of `IDN_FILE_INDEX_NAMES`.
pub(in crate::link::server) const MAX_NAMES: usize = 100_000;

/// The most file ids changed here (and names the watch heard) between two asks that are
/// kept to look at again; past that, the next ask walks the folder whole instead. The
/// default of `IDN_FILE_INDEX_CHANGED`.
pub(in crate::link::server) const MAX_TOUCHED: usize = 4096;

/// A number setting of the index: its name, lowest and highest values, and what it counts
/// (for the refusal).
pub(in crate::link::server) struct Bounds {
    pub(super) name: &'static str,
    pub(in crate::link::server) lo: u64,
    pub(in crate::link::server) hi: u64,
    pub(in crate::link::server) what: &'static str,
}

impl Bounds {
    /// `v` as this setting takes it, or why not.
    pub(super) fn parse(&self, v: &str) -> io::Result<u64> {
        match v.trim().parse::<u64>() {
            Ok(n) if (self.lo..=self.hi).contains(&n) => Ok(n),
            _ => Err(idn_common::err::invalid_input(format!(
                "{}: {v}: a number of {}, {} to {}",
                self.name, self.what, self.lo, self.hi
            ))),
        }
    }

    /// `n` brought within the bounds (a program's own setting).
    pub(super) fn clamp(&self, n: u64) -> u64 {
        n.clamp(self.lo, self.hi)
    }
}

/// `IDN_FILE_INDEX_STILL_MS`: below 100 ms a change in one tick of a coarse clock is missed.
pub(in crate::link::server) const STILL_MS: Bounds = Bounds {
    name: "IDN_FILE_INDEX_STILL_MS",
    lo: 100,
    hi: 60_000,
    what: "milliseconds",
};

/// `IDN_FILE_INDEX_REWALK_S`: a full walk at most a day apart.
pub(in crate::link::server) const REWALK_S: Bounds = Bounds {
    name: "IDN_FILE_INDEX_REWALK_S",
    lo: 5,
    hi: 86_400,
    what: "seconds",
};

/// `IDN_FILE_INDEX_NAMES`: 5 000 000 names are up to about 1.6 GB (2.5 GB with 255-byte
/// names).
pub(in crate::link::server) const NAMES: Bounds = Bounds {
    name: "IDN_FILE_INDEX_NAMES",
    lo: 100,
    hi: 5_000_000,
    what: "names",
};

/// `IDN_FILE_INDEX_CHANGED`.
pub(in crate::link::server) const CHANGED: Bounds = Bounds {
    name: "IDN_FILE_INDEX_CHANGED",
    lo: 16,
    hi: 1_000_000,
    what: "file ids",
};

/// `IDN_FILE_INDEX_WATCH` as typed: `auto` (`None`), else on or off; `on` refused where
/// this system has no folder watch.
pub(super) fn watch_setting(v: &str) -> io::Result<Option<bool>> {
    if v.trim().eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    match idn_common::text::parse_on_off(v) {
        Some(true) if !fw::AVAILABLE => Err(idn_common::err::invalid_input(format!(
            "IDN_FILE_INDEX_WATCH: {v}: this system has no folder watch here (Linux only so \
             far; the folder's time and a full walk every IDN_FILE_INDEX_REWALK_S are used); \
             auto or off"
        ))),
        Some(on) => Ok(Some(on)),
        None => Err(idn_common::err::invalid_input(format!(
            "IDN_FILE_INDEX_WATCH: {v}: auto, on or off"
        ))),
    }
}

/// The index's settings ([`FileLimits`]'s `index_…`).
#[derive(Debug, Clone, Copy)]
pub(super) struct IndexSettings {
    pub(super) still: Duration,
    pub(super) rewalk: Duration,
    /// The most names held.
    pub(super) names: usize,
    /// The most file ids (and names heard) kept to look at again.
    pub(super) changed: usize,
    /// `None`: watched where it can be; `Some(true)`: said when it can't; `Some(false)`: not.
    pub(super) watch: Option<bool>,
}

impl IndexSettings {
    /// From `cfg`, each brought within its bounds.
    pub(super) fn of(cfg: &Config) -> IndexSettings {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        IndexSettings {
            still: Duration::from_millis(STILL_MS.clamp(ms(cfg.files.index_still))),
            rewalk: Duration::from_secs(REWALK_S.clamp(cfg.files.index_rewalk.as_secs())),
            names: NAMES.clamp(cfg.files.index_names as u64) as usize,
            changed: CHANGED.clamp(cfg.files.index_changed as u64) as usize,
            watch: cfg.files.index_watch,
        }
    }

    /// Whether to watch the folder.
    pub(super) fn watching(&self) -> bool {
        fw::AVAILABLE && self.watch != Some(false)
    }
}

/// What a name in the folder is, as a walk of it ([`lf::dir_bytes`]) tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A plain file: its bytes counted.
    File,
    /// A folder: its bytes counted by walking it, at every ask (none is made here).
    Dir,
    /// Anything else (a link, a name gone or that couldn't be looked at): nothing counted.
    Other,
}

impl Kind {
    pub(super) fn of(t: Option<std::fs::FileType>) -> Kind {
        match t {
            Some(t) if t.is_dir() => Kind::Dir,
            Some(t) if t.is_file() => Kind::File,
            _ => Kind::Other,
        }
    }
}

/// One name in the folder, as the index holds it.
#[derive(Debug)]
pub(super) struct Entry {
    /// What tells this file from another put under the name since ([`ident_listed`]).
    pub(super) ident: Option<u64>,
    pub(super) kind: Kind,
    /// Its bytes when last looked at (a plain file's).
    pub(super) len: u64,
    /// The offer it holds (an `<id>.offer.json` read and understood, as [`pending_in`]
    /// reads it): [`committed_in`] counts what it promises, less what its fetch holds.
    pub(super) promise: Option<Box<Pending>>,
    /// Looked at again at every ask: a name that may grow in place (a fetch's `.part`, an
    /// upload's `.up.part`, a temporary file), one that isn't a plain file, or one that
    /// couldn't be read when last looked at.
    pub(super) live: bool,
    /// Seen in the listing under way.
    pub(super) seen: bool,
}

impl Entry {
    /// The name `name` in `dir`, of type `t` (`None`: not known), its metadata got from
    /// `meta` only when needed, `ident` telling it from another put under the name later.
    pub(super) fn look(
        dir: &Path,
        name: &OsStr,
        t: Option<std::fs::FileType>,
        meta: impl FnOnce() -> Option<std::fs::Metadata>,
        ident: Option<u64>,
    ) -> Entry {
        let mut e = Entry {
            ident,
            kind: Kind::of(t),
            len: 0,
            promise: None,
            live: false,
            seen: true,
        };
        let settled = settled_name(name);
        let mut read = true;
        // (A live name's bytes are looked at when counted.)
        if e.kind == Kind::File && settled {
            match meta() {
                Some(m) => e.len = m.len(),
                None => read = false,
            }
        }
        if offer_name(name) {
            read &= e.read_offer(dir, name);
        }
        e.live = e.kind != Kind::File || !settled || !read;
        e
    }

    /// A live name looked at again (its bytes now, its offer read again); false when it is
    /// gone or is something else now (the folder is then listed again at the next ask).
    pub(super) fn refresh(&mut self, dir: &Path, name: &OsStr) -> bool {
        let m = std::fs::symlink_metadata(dir.join(name)).ok();
        let kind = Kind::of(m.as_ref().map(|m| m.file_type()));
        let same = m.is_some() && kind == self.kind;
        self.kind = kind;
        self.len = m
            .as_ref()
            .filter(|_| kind == Kind::File)
            .map_or(0, |m| m.len());
        self.ident = m.as_ref().and_then(ident_of);
        let read = !offer_name(name) || self.read_offer(dir, name);
        self.live = kind != Kind::File || !settled_name(name) || !read;
        same
    }

    /// The offer kept under this name read (as [`pending_in`] reads it); false when it
    /// couldn't be read now (read again at the next ask, as the walk would).
    pub(super) fn read_offer(&mut self, dir: &Path, name: &OsStr) -> bool {
        match std::fs::read(dir.join(name)) {
            Ok(b) => {
                self.promise = serde_json::from_slice::<Pending>(&b).ok().map(Box::new);
                true
            }
            Err(_) => {
                self.promise = None;
                false
            }
        }
    }
}

/// Whether `name` is one this store only ever moves into place whole or removes: a file's
/// bytes `<id>`, its description `<id>.json` (and `<id>.json.new`), an offer
/// `<id>.offer.json`, the machines it was offered to `<id>.to.json`. Any other name may
/// grow in place.
pub(super) fn settled_name(name: &OsStr) -> bool {
    let Some(n) = name.to_str() else {
        return false;
    };
    let id = [".offer.json", ".to.json", ".json.new", ".json"]
        .iter()
        .find_map(|s| n.strip_suffix(s))
        .unwrap_or(n);
    lf::valid_id(id)
}

/// Whether `name` is an offer's, as [`all_pending_in`] finds them.
pub(super) fn offer_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.strip_suffix(".offer.json"))
        .is_some_and(lf::valid_id)
}

/// The file id a name of this store is under (`<id>`, `<id>.json`, `<id>.part`, ...).
pub(super) fn id_of(name: &OsStr) -> Option<&str> {
    let n = name.to_str()?;
    Some(
        [
            ".offer.json",
            ".to.json",
            ".json.new",
            ".json",
            ".v.part",
            ".part",
        ]
        .iter()
        .find_map(|s| n.strip_suffix(s))
        .unwrap_or(n),
    )
}

/// Every name this store keeps for file `id`.
pub(super) fn names_of(id: &str) -> [String; 7] {
    [
        id.to_owned(),
        format!("{id}.json"),
        format!("{id}.json.new"),
        format!("{id}.part"),
        format!("{id}.v.part"),
        format!("{id}.offer.json"),
        format!("{id}.to.json"),
    ]
}

/// The folder's modified time (none: no folder there, or no time kept).
pub(super) fn folder_time(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}
