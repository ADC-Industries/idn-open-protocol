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

/// The folder of the local versions of the recording whose folder is named `recording`,
/// under the machine's folder of local versions `root`: `<root>/<recording>`.
pub fn local_dir(root: &Path, recording: &str) -> PathBuf {
    root.join(recording)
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
mod tests {
    use super::*;

    fn fader(at: u64, ch: usize, db: f64) -> Move {
        Move {
            at,
            set: json!({"channels": {ch.to_string(): {"fader": db}}}),
        }
    }

    fn base() -> Value {
        json!({"channels": [{"fader": 0.0, "mute": false}, {"fader": 0.0, "mute": false}]})
    }

    fn recorded() -> Log {
        let mut l = Log::new(48_000);
        l.add([
            fader(100, 0, -1.0),
            fader(200, 0, -2.0),
            fader(300, 0, -3.0),
            fader(400, 0, -4.0),
            fader(250, 1, -9.0),
        ]);
        l
    }

    fn fader_at(l: &Log, t: u64, ch: usize) -> f64 {
        Player::new(base(), l).at(t)["channels"][ch]["fader"]
            .as_f64()
            .unwrap()
    }

    #[test]
    fn names_and_files() {
        assert_eq!(
            version_file("Podcast_2").as_deref(),
            Some("mix.Podcast_2.jsonl")
        );
        for bad in ["", "a b", "a/b", "..", "a.b", &"x".repeat(41)] {
            assert!(version_file(bad).is_none(), "{bad}");
        }
    }

    /// A version's file read back as written, releases and all; a torn line skipped.
    #[test]
    fn a_version_is_read_as_written() {
        let mut v = Version::new("a", 48_000);
        v.merge(&[fader(150, 0, -20.0), fader(220, 0, -21.0)], 0);
        let text = v.text();
        assert!(text.starts_with(r#"{"at":0,"base":"moves.jsonl","rate":48000,"version":"a"}"#));
        assert_eq!(Version::parse("a", &text, 44_100), v);
        let torn = format!("{text}{{\"at\":900,\"se");
        assert_eq!(Version::parse("a", &torn, 44_100), v);
    }

    /// A touch on a control: the version has it for the touch, then the recorded moves
    /// again, from the value they have there; other controls are the recorded ones.
    #[test]
    fn a_touch_holds_a_control_then_gives_it_back() {
        let mut v = Version::new("a", 48_000);
        v.merge(&[fader(150, 0, -20.0), fader(320, 0, -21.0)], 0);
        assert_eq!(
            v.lines.last(),
            Some(&VersionLine::Release {
                at: 321,
                paths: vec![keys_of("channels.0.fader")]
            })
        );
        let l = v.over(&base(), &recorded());
        for (t, want) in [
            (120, -1.0),
            (150, -20.0),
            (200, -20.0),
            (300, -20.0),
            (320, -21.0),
            (321, -3.0),
            (400, -4.0),
        ] {
            assert_eq!(fader_at(&l, t, 0), want, "at {t}");
        }
        assert_eq!(fader_at(&l, 260, 1), -9.0);
        // (The recorded moves themselves are as they were.)
        assert_eq!(recorded().moves.len(), 5);
    }

    /// The same touch written again as it goes on (a save every few seconds): one
    /// release, at its end.
    #[test]
    fn a_touch_saved_as_it_goes_keeps_one_release() {
        let hand = [
            fader(150, 0, -20.0),
            fader(220, 0, -21.0),
            fader(390, 0, -22.0),
        ];
        let mut v = Version::new("a", 48_000);
        v.merge(&hand[..2], 0);
        v.merge(&hand, 0);
        v.merge(&hand, 0);
        let releases: Vec<u64> = v
            .lines
            .iter()
            .filter(|l| matches!(l, VersionLine::Release { .. }))
            .map(VersionLine::at)
            .collect();
        assert_eq!(releases, [391]);
        let l = v.over(&base(), &recorded());
        assert_eq!(fader_at(&l, 300, 0), -21.0);
        assert_eq!(fader_at(&l, 395, 0), -3.0);
        assert_eq!(fader_at(&l, 400, 0), -4.0);
    }

    /// A control set once by hand and held: it keeps its value to where the touch ends,
    /// also when the touch is saved on the way; then the recorded moves again.
    #[test]
    fn a_control_set_and_held_keeps_its_value_to_the_touchs_end() {
        let hand = [fader(150, 0, -20.0)];
        let mut v = Version::new("a", 48_000);
        v.merge(&hand, 200);
        v.merge(&hand, 320);
        v.merge(&hand, 390);
        let releases: Vec<u64> = v
            .lines
            .iter()
            .filter(|l| matches!(l, VersionLine::Release { .. }))
            .map(VersionLine::at)
            .collect();
        assert_eq!(releases, [391]);
        let l = v.over(&base(), &recorded());
        for t in [150, 151, 260, 390] {
            assert_eq!(fader_at(&l, t, 0), -20.0, "at {t}");
        }
        assert_eq!(fader_at(&l, 395, 0), -3.0);
        // (A place before the last change, a loop's turn: the last change ends it.)
        let mut v = Version::new("a", 48_000);
        v.merge(&[fader(150, 0, -20.0), fader(220, 0, -21.0)], 10);
        assert_eq!(v.lines.last().map(VersionLine::at), Some(221));
    }

    /// A control the version holds without an end (set by `moves_set`): a touch inside
    /// adds no release, and the recorded moves after it stay out.
    #[test]
    fn a_held_control_stays_held() {
        let mut v = Version::new("a", 48_000);
        v.add([VersionLine::Set {
            at: 50,
            set: fader(0, 0, -30.0).set,
        }]);
        v.merge(&[fader(150, 0, -20.0)], 0);
        assert!(v.lines.iter().all(|l| matches!(l, VersionLine::Set { .. })));
        let l = v.over(&base(), &recorded());
        assert_eq!(fader_at(&l, 60, 0), -30.0);
        assert_eq!(fader_at(&l, 400, 0), -20.0);
    }

    /// A release of a channel gives back every control of it the version held.
    #[test]
    fn a_release_of_a_whole_gives_its_parts_back() {
        let mut v = Version::new("a", 48_000);
        v.add([
            VersionLine::Set {
                at: 10,
                set: json!({"channels": {"0": {"fader": -40.0, "mute": true}}}),
            },
            VersionLine::Release {
                at: 210,
                paths: vec![keys_of("channels.0")],
            },
        ]);
        let p = Player::new(base(), &v.over(&base(), &recorded()));
        assert_eq!(
            p.at(205)["channels"][0],
            json!({"fader": -40.0, "mute": true})
        );
        assert_eq!(
            p.at(210)["channels"][0],
            json!({"fader": -2.0, "mute": false})
        );
        assert_eq!(p.at(300)["channels"][0]["fader"], json!(-3.0));
    }

    /// A ripple of an edit list moves the lines from its place on; one that closes a span
    /// takes the lines in it to the cut, and nothing before 0; one of some controls only
    /// moves their part of a line, a release by its paths.
    #[test]
    fn a_ripple_moves_the_lines_after_it() {
        let mut all = Version::new("a", 48_000);
        all.add([
            VersionLine::Set {
                at: 50,
                set: fader(0, 0, -1.0).set,
            },
            VersionLine::Set {
                at: 150,
                set: fader(0, 0, -2.0).set,
            },
            VersionLine::Set {
                at: 250,
                set: json!({"channels": {"0": {"fader": -3.0}, "1": {"fader": -4.0}}}),
            },
            VersionLine::Release {
                at: 300,
                paths: vec![keys_of("channels.0.fader"), keys_of("channels.1.fader")],
            },
        ]);
        let ats = |v: &Version| v.lines.iter().map(VersionLine::at).collect::<Vec<u64>>();
        // Every control: the 100 samples before 200 cut away, then opened again.
        let mut v = all.clone();
        assert!(v.rippled(200, -100, |_| true));
        assert_eq!(ats(&v), [50, 100, 150, 200]);
        assert!(v.rippled(100, 100, |_| true));
        assert_eq!(ats(&v), [50, 200, 250, 300]);
        assert!(!v.rippled(400, 50, |_| true), "nothing from there on");
        assert!(!v.rippled(100, 0, |_| true));
        // Not before 0.
        let mut v = all.clone();
        assert!(v.rippled(100, -500, |_| true));
        assert_eq!(ats(&v), [0, 0, 0, 0]);
        // Channel 1's controls only.
        let mut v = all.clone();
        assert!(v.rippled(200, 1000, |k| k.get(1).is_some_and(|n| n == "1")));
        assert_eq!(
            v.lines,
            [
                all.lines[0].clone(),
                all.lines[1].clone(),
                VersionLine::Set {
                    at: 250,
                    set: json!({"channels": {"0": {"fader": -3.0}}})
                },
                VersionLine::Release {
                    at: 300,
                    paths: vec![keys_of("channels.0.fader")]
                },
                VersionLine::Set {
                    at: 1250,
                    set: json!({"channels": {"1": {"fader": -4.0}}})
                },
                VersionLine::Release {
                    at: 1300,
                    paths: vec![keys_of("channels.1.fader")]
                },
            ]
        );
        assert!(
            !all.clone()
                .rippled(200, 1000, |k| k.first().is_some_and(|t| t == "main"))
        );
    }

    /// A ripple that closes a span says what it took to the cut (a line's part of the
    /// controls it moves, one at the cut itself too); turned back with that, every line
    /// is where it was, also one of other controls and one that came from the span's end.
    /// Turned back without it, what it took waits where the span ends.
    #[test]
    fn a_ripple_turned_back_puts_what_it_took_back() {
        let mut all = Version::new("a", 48_000);
        all.add([
            VersionLine::Set {
                at: 50,
                set: fader(0, 0, -1.0).set,
            },
            VersionLine::Set {
                at: 100,
                set: json!({"channels": {"0": {"fader": -2.0}, "1": {"fader": -5.0}}}),
            },
            VersionLine::Set {
                at: 150,
                set: json!({"channels": {"0": {"fader": -3.0}, "1": {"fader": -6.0}}}),
            },
            VersionLine::Release {
                at: 170,
                paths: vec![keys_of("channels.0.fader")],
            },
            VersionLine::Set {
                at: 200,
                set: fader(0, 0, -4.0).set,
            },
            VersionLine::Set {
                at: 250,
                set: fader(0, 0, -7.0).set,
            },
        ]);
        let ch0 = |k: &[String]| k.get(1).is_some_and(|n| n == "0");
        // The first channel's controls: 100 to 200 cut away.
        let mut v = all.clone();
        let (moved, taken) = v.rippled_taking(200, -100, ch0);
        assert!(moved);
        assert_eq!(
            taken,
            [
                VersionLine::Set {
                    at: 100,
                    set: json!({"channels": {"0": {"fader": -2.0}}})
                },
                VersionLine::Set {
                    at: 150,
                    set: json!({"channels": {"0": {"fader": -3.0}}})
                },
                VersionLine::Release {
                    at: 170,
                    paths: vec![keys_of("channels.0.fader")]
                },
            ]
        );
        let ats = |v: &Version| v.lines.iter().map(VersionLine::at).collect::<Vec<u64>>();
        assert_eq!(ats(&v), [50, 100, 100, 100, 100, 150, 150]);
        // (As a file keeps them.)
        let taken: Vec<VersionLine> = taken
            .iter()
            .map(|l| VersionLine::of(&l.json()).unwrap())
            .collect();
        let mut back = v.clone();
        assert!(back.unrippled(100, 100, &taken, ch0));
        let want = Player::new(base(), &all.over(&base(), &recorded()));
        let got = Player::new(base(), &back.over(&base(), &recorded()));
        for t in [50, 99, 100, 149, 150, 169, 170, 199, 200, 249, 250, 400] {
            assert_eq!(got.at(t), want.at(t), "at {t}");
        }
        // (The lines at 100 and 150 split as the ripple split them: one sample each.)
        assert_eq!(ats(&back), [50, 100, 100, 150, 150, 170, 200, 250]);
        // Without it: what it took waits where the span ends.
        let mut plain = v.clone();
        assert!(plain.rippled(100, 100, ch0));
        assert_eq!(ats(&plain), [50, 100, 150, 200, 200, 200, 200, 250]);
    }

    #[test]
    fn versions_are_listed_and_kept_with_a_backup() {
        let dir = idn_common::testing::TempDir::new("mix-versions");
        let mut v = Version::new("b", 48_000);
        v.save(dir.path()).unwrap();
        v.merge(&[fader(5, 0, -1.0)], 0);
        v.save(dir.path()).unwrap();
        Version::new("a", 48_000).save(dir.path()).unwrap();
        std::fs::write(dir.path().join("mix.not a name.jsonl"), "").unwrap();
        assert_eq!(versions(dir.path()), ["a", "b"]);
        assert!(dir.path().join("mix.b.jsonl.bak").is_file());
        assert_eq!(Version::load(dir.path(), "b", 44_100).unwrap(), Some(v));
        assert_eq!(Version::load(dir.path(), "c", 44_100).unwrap(), None);
    }

    /// A recording's versions listed from both places with their store; one moved between
    /// them whole, never over one of its name unless asked, the one replaced kept.
    #[test]
    fn versions_are_listed_and_moved_between_the_two_places() {
        let root = idn_common::testing::TempDir::new("mix-versions-stores");
        let rec = root.path().join("Sunday");
        let local = local_dir(&root.path().join("state").join(LOCAL_FOLDER), "Sunday");
        assert_eq!(local, root.path().join("state/versions/Sunday"));
        std::fs::create_dir_all(&rec).unwrap();
        let mut a = Version::new("a", 48_000);
        a.merge(&[fader(5, 0, -1.0)], 0);
        a.save(&local).unwrap();
        Version::new("b", 48_000).save(&rec).unwrap();
        assert_eq!(
            listing(&rec, Some(local.as_path())),
            [
                json!({"name": "a", "store": "local"}),
                json!({"name": "b", "store": "library"})
            ]
        );
        assert_eq!(
            listing(&rec, None),
            [json!({"name": "b", "store": "library"})]
        );
        // To the recording, and back.
        move_version("a", &local, &rec, false).unwrap();
        assert_eq!(versions(&local), Vec::<String>::new());
        assert_eq!(Version::load(&rec, "a", 0).unwrap(), Some(a.clone()));
        move_version("a", &rec, &local, false).unwrap();
        assert_eq!(versions(&rec), ["b"]);
        assert_eq!(Version::load(&local, "a", 0).unwrap(), Some(a.clone()));
        // Not over another of its name, unless asked.
        Version::new("a", 48_000).save(&rec).unwrap();
        let e = move_version("a", &local, &rec, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(local.join("mix.a.jsonl").is_file());
        move_version("a", &local, &rec, true).unwrap();
        assert_eq!(Version::load(&rec, "a", 0).unwrap(), Some(a));
        let kept = std::fs::read_to_string(rec.join("mix.a.jsonl.bak")).unwrap();
        assert_eq!(kept, Version::new("a", 48_000).text());
        assert!(!local.join("mix.a.jsonl").exists());
        // None there: nothing moved.
        let e = move_version("c", &local, &rec, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
