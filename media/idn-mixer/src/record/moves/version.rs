//! Mix versions: a mix of a recording kept as a file of its own (`mix.<name>.jsonl`),
//! over its recorded moves. A version's lines set controls, as moves do, or release them:
//! a control the version has set follows the version until a release names it, then the
//! recorded moves again. The recorded moves are never written for a version.
//!
//! A version is kept in one of two places ([`Store`]): with the recording (in its folder,
//! so in the media library's copy when the recording is the library's), or on this
//! machine only, in the desk's own state folder ([`local_dir`]), never beside the
//! recording.

use super::*;

/// A version's file: `mix.<name>.jsonl`.
const PREFIX: &str = "mix.";
const SUFFIX: &str = ".jsonl";
/// The name a version gets when none is given.
pub const DEFAULT_VERSION: &str = "follow";
/// The folder in a desk's state folder that holds its local versions, one folder a
/// recording.
pub const LOCAL_FOLDER: &str = "versions";

/// Where a mix version is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    /// On this machine only, in the desk's state folder: never with the recording, so
    /// never sent to the library's copy nor seen by another machine. A new version starts
    /// here.
    Local,
    /// With the recording, in its folder (for a recording of the media library, or its
    /// mirror on another machine, that is the library's copy).
    Library,
}

impl Store {
    /// As the API names it: `"local"` or `"library"`.
    pub fn name(self) -> &'static str {
        match self {
            Store::Local => "local",
            Store::Library => "library",
        }
    }

    /// From the API's name.
    pub fn parse(s: &str) -> Option<Store> {
        match s {
            "local" => Some(Store::Local),
            "library" => Some(Store::Library),
            _ => None,
        }
    }
}

/// The folder of the local versions of the recording in the folder `recording`, under the
/// machine's folder of local versions `root`: named by the recording's id
/// ([`crate::record::id_of`]), so another recording that gets its name later has none of
/// them; by its folder's name for a recording without one.
pub fn local_dir(root: &Path, recording: impl AsRef<Path>) -> PathBuf {
    let dir = recording.as_ref();
    match crate::record::id_of(dir) {
        Some(id) => root.join(id),
        None => root.join(dir.file_name().unwrap_or_default()),
    }
}

/// A recording's versions as they are listed: `{"name", "store"}` each, those with the
/// recording (in `dir`, its folder) and those in `local` (this desk's folder for it), by
/// name.
pub fn listing(dir: &Path, local: Option<&Path>) -> Vec<Value> {
    let mut all: Vec<(String, Store)> = versions(dir)
        .into_iter()
        .map(|n| (n, Store::Library))
        .collect();
    if let Some(l) = local {
        all.extend(versions(l).into_iter().map(|n| (n, Store::Local)));
    }
    all.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name().cmp(b.1.name())));
    all.into_iter()
        .map(|(n, s)| json!({"name": n, "store": s.name()}))
        .collect()
}

/// The version `name`'s file moved from folder `from` to folder `to`: written whole there
/// (through a temporary file), then the one in `from` removed (its `.bak` too). Refused
/// (`AlreadyExists`) when `to` has a version of that name, unless `replace`: then the
/// one replaced is kept there as `.bak`. An error leaves the version where it was.
pub fn move_version(name: &str, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let file = version_file(name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a version's name"))?;
    let bak = format!("{file}.bak");
    let (src, dst) = (from.join(&file), to.join(&file));
    let bytes = std::fs::read(&src)?;
    let replaced = match std::fs::read(&dst) {
        Ok(_) if !replace => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a version of that name is there",
            ));
        }
        Ok(old) => Some(old),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    // (The one before: the version replaced there, else this one's own.)
    match &replaced {
        Some(old) => idn_common::fsutil::write_atomic(&to.join(&bak), old)?,
        None => {
            if let Ok(b) = std::fs::read(from.join(&bak)) {
                idn_common::fsutil::write_atomic(&to.join(&bak), &b)?;
            }
        }
    }
    idn_common::fsutil::write_atomic(&dst, &bytes)?;
    if let Err(e) = std::fs::remove_file(&src) {
        // (Not in two places: the new copy taken back, the one replaced put back.)
        let _ = match &replaced {
            Some(old) => idn_common::fsutil::write_atomic(&dst, old),
            None => std::fs::remove_file(&dst),
        };
        return Err(e);
    }
    let _ = std::fs::remove_file(from.join(&bak));
    Ok(())
}

/// Whether `name` names a version: 1–40 of `A–Z a–z 0–9 - _`.
pub fn version_name_ok(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The file of the version `name` in the folder that keeps it (`None`: not a name).
pub fn version_file(name: &str) -> Option<String> {
    version_name_ok(name).then(|| format!("{PREFIX}{name}{SUFFIX}"))
}

/// The versions kept in folder `dir` (a recording's, or a desk's local folder for one),
/// by name.
pub fn versions(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let name = n.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
            version_name_ok(name).then(|| name.to_owned())
        })
        .collect();
    out.sort();
    out
}

/// A control's path by dots (`channels.2.fader`) as keys.
fn keys_of(path: &str) -> Keys {
    path.split('.')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The value at `keys` in `v` (an array's elements by their index).
fn value_at<'a>(v: &'a Value, keys: &[String]) -> Option<&'a Value> {
    keys.iter().try_fold(v, |v, k| match v {
        Value::Object(m) => m.get(k),
        Value::Array(a) => a.get(k.parse::<usize>().ok()?),
        _ => None,
    })
}

/// One line of a version: controls set, or controls given back to the recorded moves.
#[derive(Debug, Clone, PartialEq)]
pub enum VersionLine {
    Set { at: u64, set: Value },
    Release { at: u64, paths: Vec<Keys> },
}

impl VersionLine {
    pub fn at(&self) -> u64 {
        match self {
            VersionLine::Set { at, .. } | VersionLine::Release { at, .. } => *at,
        }
    }

    fn at_mut(&mut self) -> &mut u64 {
        match self {
            VersionLine::Set { at, .. } | VersionLine::Release { at, .. } => at,
        }
    }

    /// As the file and the `moves` command have it.
    pub fn json(&self) -> Value {
        match self {
            VersionLine::Set { at, set } => json!({"at": at, "set": set}),
            VersionLine::Release { at, paths } => {
                let paths: Vec<String> = paths.iter().map(|k| k.join(".")).collect();
                json!({"at": at, "release": paths})
            }
        }
    }

    /// A line as [`Self::json`] gives it (`None`: not one).
    pub fn of(v: &Value) -> Option<VersionLine> {
        let at = v["at"].as_u64()?;
        if let Some(set) = v.get("set") {
            return Some(VersionLine::Set {
                at,
                set: set.clone(),
            });
        }
        let paths: Vec<Keys> = v["release"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(keys_of)
            .filter(|k| !k.is_empty())
            .collect();
        (!paths.is_empty()).then_some(VersionLine::Release { at, paths })
    }

    /// The line in two at its sample: the part of the controls `moves` names not, and
    /// the part it names (a line all of one kind whole, on its side).
    fn split(
        self,
        moves: impl Fn(&[String]) -> bool,
    ) -> (Option<VersionLine>, Option<VersionLine>) {
        match self {
            VersionLine::Set { at, set } => {
                let (go, stay): (Vec<_>, Vec<_>) =
                    leaves(&set).into_iter().partition(|(k, _)| moves(k));
                if go.is_empty() {
                    (Some(VersionLine::Set { at, set }), None)
                } else if stay.is_empty() {
                    (None, Some(VersionLine::Set { at, set }))
                } else {
                    (
                        Some(VersionLine::Set {
                            at,
                            set: from_leaves(stay),
                        }),
                        Some(VersionLine::Set {
                            at,
                            set: from_leaves(go),
                        }),
                    )
                }
            }
            VersionLine::Release { at, paths } => {
                let (go, stay): (Vec<Keys>, Vec<Keys>) = paths.into_iter().partition(|p| moves(p));
                let part = |paths: Vec<Keys>| {
                    (!paths.is_empty()).then_some(VersionLine::Release { at, paths })
                };
                (part(stay), part(go))
            }
        }
    }
}

/// A mix version, as its file holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub name: String,
    /// The recording's rate (samples a second).
    pub rate: u32,
    /// In order of their samples (those at one sample in the file's order).
    pub lines: Vec<VersionLine>,
    /// The edit list whose timeline its samples are on (§M.37): made with that list
    /// open. `None`: in recording time.
    pub edit: Option<String>,
}

impl Version {
    pub fn new(name: &str, rate: u32) -> Version {
        Version {
            name: name.to_owned(),
            rate,
            lines: Vec::new(),
            edit: None,
        }
    }

    /// The lines in `text` (lines that are neither skipped: a torn last one); `rate` when
    /// the file doesn't say.
    pub fn parse(name: &str, text: &str, rate: u32) -> Version {
        let mut v = Version::new(name, rate);
        for line in text.lines() {
            let Ok(l) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            let Some(at) = l["at"].as_u64() else {
                continue;
            };
            if let Some(set) = l.get("set") {
                v.lines.push(VersionLine::Set {
                    at,
                    set: set.clone(),
                });
            }
            if let Some(r) = l["release"].as_array() {
                let paths: Vec<Keys> = r
                    .iter()
                    .filter_map(Value::as_str)
                    .map(keys_of)
                    .filter(|k| !k.is_empty())
                    .collect();
                if !paths.is_empty() {
                    v.lines.push(VersionLine::Release { at, paths });
                }
            } else if l.get("set").is_none()
                && let Some(r) = l["rate"].as_u64().and_then(|r| u32::try_from(r).ok())
            {
                v.rate = r;
                v.edit = l["edit"].as_str().map(str::to_owned);
            }
        }
        v.sort();
        v
    }

    /// The version `name` kept in folder `dir`: `None` when it has none of that name.
    pub fn load(dir: &Path, name: &str, rate: u32) -> io::Result<Option<Version>> {
        let file = version_file(name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a version's name"))?;
        match idn_common::fsutil::read_capped(&dir.join(file), FILE_MAX) {
            Ok(b) => Ok(Some(Version::parse(
                name,
                &String::from_utf8_lossy(&b),
                rate,
            ))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// As the file holds it.
    pub fn text(&self) -> String {
        let mut head = json!({"at": 0, "rate": self.rate, "base": FILE, "version": self.name});
        if let Some(e) = &self.edit {
            head["edit"] = json!(e);
        }
        let mut t = head.to_string();
        t.push('\n');
        for l in &self.lines {
            t.push_str(&l.json().to_string());
            t.push('\n');
        }
        t
    }

    /// Written whole into folder `dir` (made when it isn't there; through a temporary
    /// file), the file it replaces kept beside it as `.bak`.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let file = version_file(&self.name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a version's name"))?;
        let path = dir.join(&file);
        match std::fs::read(&path) {
            Ok(old) => idn_common::fsutil::write_atomic(&dir.join(format!("{file}.bak")), &old)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        idn_common::fsutil::write_atomic(&path, self.text().as_bytes())
    }

    /// Its samples brought to another rate.
    pub fn at_rate(mut self, rate: u32) -> Version {
        if self.rate != rate && self.rate > 0 {
            let (from, to) = (u128::from(self.rate), u128::from(rate));
            for l in &mut self.lines {
                let at = l.at_mut();
                *at = u64::try_from(u128::from(*at) * to / from).unwrap_or(u64::MAX);
            }
            self.rate = rate;
        }
        self
    }

    /// In order of their samples (stable: a later one at a sample still wins).
    pub fn sort(&mut self) {
        self.lines.sort_by_key(VersionLine::at);
    }

    /// Whether the version has the leaf at `keys` (or a part or a whole of it) after its
    /// lines up to sample `upto` (in): set, and not released since.
    pub fn holds(&self, keys: &[String], upto: u64) -> bool {
        let mut held = false;
        for l in self.lines.iter().filter(|l| l.at() <= upto) {
            match l {
                VersionLine::Set { set, .. } => {
                    if leaves(set)
                        .iter()
                        .any(|(k, _)| k.starts_with(keys) || keys.starts_with(k))
                    {
                        held = true;
                    }
                }
                VersionLine::Release { paths, .. } => {
                    if paths.iter().any(|p| keys.starts_with(p)) {
                        held = false;
                    }
                }
            }
        }
        held
    }

    /// The lines from sample `from` to `to` (both in), their sets of `sel` only (releases
    /// whole): at most `max`, and whether there were more.
    pub fn select(&self, from: u64, to: u64, sel: &Select, max: usize) -> (Vec<Value>, bool) {
        let mut out = Vec::new();
        for l in self.lines.iter().filter(|l| (from..=to).contains(&l.at())) {
            let v = match l {
                VersionLine::Set { at, set } if !sel.all() => {
                    filter(set, |k| sel.matches(k)).map(|set| json!({"at": at, "set": set}))
                }
                VersionLine::Release { paths, .. }
                    if !sel.all() && !paths.iter().any(|p| sel.matches(p)) =>
                {
                    None
                }
                l => Some(l.json()),
            };
            if let Some(v) = v {
                if out.len() == max {
                    return (out, true);
                }
                out.push(v);
            }
        }
        (out, false)
    }

    /// The sets of the leaves `matches` names taken out from sample `from` to `to` (both
    /// in), and the releases of exactly those leaves; lines left empty go.
    pub fn remove(&mut self, from: u64, to: u64, matches: impl Fn(&[String]) -> bool) {
        self.lines.retain_mut(|l| {
            if !(from..=to).contains(&l.at()) {
                return true;
            }
            match l {
                VersionLine::Set { set, .. } => match filter(set, |k| !matches(k)) {
                    Some(kept) => {
                        *set = kept;
                        true
                    }
                    None => false,
                },
                VersionLine::Release { paths, .. } => {
                    paths.retain(|p| !matches(p));
                    !paths.is_empty()
                }
            }
        });
    }

    /// Lines added, in order (after those at the same sample).
    pub fn add(&mut self, lines: impl IntoIterator<Item = VersionLine>) {
        self.lines.extend(lines);
        self.sort();
    }

    /// Moves made by hand written into the version ("touch"), the hand still on them up
    /// to sample `until` (where the touch ended, or where it is now): for each leaf they
    /// change, the version's lines of it from their first change to `until` (their last
    /// change, when that is later) taken out, theirs added, and the leaf released just
    /// after unless the version held it there already. So a control set once and held
    /// keeps its value to `until`. The same moves merged again (with more after them, or
    /// a later `until`) leave one release.
    pub fn merge(&mut self, overlay: &[Move], until: u64) {
        let mut spans: BTreeMap<Keys, (u64, u64)> = BTreeMap::new();
        for m in overlay {
            for (k, _) in leaves(&m.set) {
                let s = spans.entry(k).or_insert((m.at, m.at));
                s.0 = s.0.min(m.at);
                s.1 = s.1.max(m.at);
            }
        }
        for s in spans.values_mut() {
            s.1 = s.1.max(until);
        }
        let mut release: BTreeMap<u64, Vec<Keys>> = BTreeMap::new();
        for (k, (a, b)) in &spans {
            // (Its release of an earlier merge, just after that one's end, goes too.)
            self.remove(*a, b.saturating_add(1), |q| q.starts_with(k));
            if !self.holds(k, b.saturating_add(1)) {
                release
                    .entry(b.saturating_add(1))
                    .or_default()
                    .push(k.clone());
            }
        }
        self.add(overlay.iter().map(|m| VersionLine::Set {
            at: m.at,
            set: m.set.clone(),
        }));
        self.add(
            release
                .into_iter()
                .map(|(at, paths)| VersionLine::Release { at, paths }),
        );
    }

    /// Its lines moved as a ripple of an edit list moved the sound on its timeline
    /// (§M.37): those from sample `from` on by `by`; a ripple that closes a span (`by`
    /// below 0) takes those in it to where it was cut (`from + by`). Only the controls
    /// `moves` names go (a set by its leaves, a release by its paths): a line of those and
    /// others is split in two, the others' part staying. Nothing goes before 0. Whether
    /// any line moved.
    pub fn rippled(&mut self, from: u64, by: i64, moves: impl Fn(&[String]) -> bool) -> bool {
        self.rippled_taking(from, by, moves).0
    }

    /// As [`Self::rippled`]; with the parts of lines a ripple that closes a span took to
    /// the cut (those in the span, of the controls it moves), where they were: what
    /// [`Self::unrippled`] puts back.
    pub fn rippled_taking(
        &mut self,
        from: u64,
        by: i64,
        moves: impl Fn(&[String]) -> bool,
    ) -> (bool, Vec<VersionLine>) {
        if by == 0 {
            return (false, Vec::new());
        }
        let cut = from.saturating_add_signed(by.min(0));
        let place = |at: u64| {
            if at >= from {
                Some(at.saturating_add_signed(by))
            } else if at >= cut {
                Some(cut)
            } else {
                None
            }
        };
        let mut moved = false;
        let mut taken = Vec::new();
        let mut out = Vec::with_capacity(self.lines.len());
        for l in std::mem::take(&mut self.lines) {
            let at = l.at();
            let Some(to) = place(at) else {
                out.push(l);
                continue;
            };
            let closed = (cut..from).contains(&at);
            if to == at {
                // (Where it is already: kept whole. In the span, its part taken all the same.)
                if closed && let (_, Some(go)) = l.clone().split(&moves) {
                    taken.push(go);
                }
                out.push(l);
                continue;
            }
            let (stay, go) = l.split(&moves);
            out.extend(stay);
            if let Some(mut go) = go {
                if closed {
                    taken.push(go.clone());
                }
                *go.at_mut() = to;
                out.push(go);
                moved = true;
            }
        }
        self.lines = out;
        self.sort();
        (moved, taken)
    }

    /// A ripple that closed a span turned back (it opened again): the lines from sample
    /// `from` (where it was cut) on moved by `by` (the span's length) as
    /// [`Self::rippled`] moves them, but those of `taken` ([`Self::rippled_taking`]'s)
    /// still at the cut put back where they were. Whether any line moved.
    pub fn unrippled(
        &mut self,
        from: u64,
        by: i64,
        taken: &[VersionLine],
        moves: impl Fn(&[String]) -> bool,
    ) -> bool {
        if taken.is_empty() {
            return self.rippled(from, by, moves);
        }
        // (The lines at the cut split as the ripple split them: each taken is one line.)
        let mut lines = Vec::with_capacity(self.lines.len() + taken.len());
        for l in std::mem::take(&mut self.lines) {
            if l.at() == from {
                let (stay, go) = l.split(&moves);
                lines.extend(stay);
                lines.extend(go);
            } else {
                lines.push(l);
            }
        }
        let mut back = Vec::new();
        for t in taken {
            let mut there = t.clone();
            *there.at_mut() = from;
            if let Some(i) = lines.iter().position(|l| *l == there) {
                lines.remove(i);
                back.push(t.clone());
            }
        }
        self.lines = lines;
        let moved = self.rippled(from, by, moves);
        let put = !back.is_empty();
        self.add(back);
        moved || put
    }

    /// The moves to play: `recorded` with this version over them. A leaf the version
    /// sets follows the version from that line until a release naming it (or a whole it
    /// is part of), where it is set as the recorded moves have it there (over `base`, the
    /// settings the recorded moves change) and follows them again.
    pub fn over(&self, base: &Value, recorded: &Log) -> Log {
        // Each leaf's spans under the version: from a sample to another (`None`: on).
        let mut open: BTreeMap<Keys, u64> = BTreeMap::new();
        let mut spans: Vec<(Keys, u64, Option<u64>)> = Vec::new();
        for l in &self.lines {
            match l {
                VersionLine::Set { at, set } => {
                    for (k, _) in leaves(set) {
                        open.entry(k).or_insert(*at);
                    }
                }
                VersionLine::Release { at, paths } => {
                    let closed: Vec<Keys> = open
                        .keys()
                        .filter(|k| paths.iter().any(|p| k.starts_with(p)))
                        .cloned()
                        .collect();
                    for k in closed {
                        if let Some(from) = open.remove(&k) {
                            spans.push((k, from, Some(*at)));
                        }
                    }
                }
            }
        }
        spans.extend(open.into_iter().map(|(k, from)| (k, from, None)));
        let mut out = recorded.clone();
        let mut back = Vec::new();
        let player = spans
            .iter()
            .any(|s| s.2.is_some())
            .then(|| Player::new(base.clone(), recorded));
        for (k, from, to) in &spans {
            let last = to.map_or(u64::MAX, |t| t.saturating_sub(1));
            if to.is_none_or(|t| t > *from) {
                out.remove(*from, last, |q| q.starts_with(k));
            }
            if let (Some(t), Some(p)) = (to, &player)
                && let Some(v) = value_at(&p.at(*t), k)
            {
                back.push(Move {
                    at: *t,
                    set: from_leaves([(k.clone(), v.clone())]),
                });
            }
        }
        // (A leaf given back and set again at one sample: the set after.)
        out.add(back);
        out.add(self.lines.iter().filter_map(|l| match l {
            VersionLine::Set { at, set } => Some(Move {
                at: *at,
                set: set.clone(),
            }),
            VersionLine::Release { .. } => None,
        }));
        out
    }
}

#[cfg(test)]
mod tests;
