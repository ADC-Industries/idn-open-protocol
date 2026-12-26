//! Mix versions: a mix of a recording kept as a file of its own (`mix.<name>.jsonl`),
//! over its recorded moves. A version's lines set controls, as moves do, or release them:
//! a control the version has set follows the version until a release names it, then the
//! recorded moves again. The recorded moves are never written for a version.
//!
//! A version is kept in one of two places ([`Store`], [`NamedFiles::Mix`]): with the
//! recording (in its folder, so in the media library's copy when the recording is the
//! library's), or on this machine only, in the desk's own state folder ([`local_dir`]),
//! never beside the recording.

use super::*;
use idn_library::recording::NamedFiles;
pub use idn_library::recording::Store;

/// The name a version gets when none is given.
pub const DEFAULT_VERSION: &str = "follow";
/// The folder in a desk's state folder that holds its local versions, one folder a
/// recording.
pub const LOCAL_FOLDER: &str = "versions";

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
        let b = NamedFiles::Mix.read(dir, name)?;
        Ok(b.map(|b| Version::parse(name, &String::from_utf8_lossy(&b), rate)))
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
        NamedFiles::Mix.save(dir, &self.name, self.text().as_bytes())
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

    /// Each leaf's spans under the version: from a sample to another (`None`: on).
    fn spans(&self) -> Vec<(Keys, u64, Option<u64>)> {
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
        spans
    }

    /// What it makes of recorded moves that come after it was put over the others.
    pub fn held(&self) -> Held {
        let release = |l: &&VersionLine| matches!(l, VersionLine::Release { .. });
        Held {
            on: self
                .spans()
                .into_iter()
                .filter(|(_, _, to)| to.is_none())
                .map(|(k, from, _)| (k, from))
                .collect(),
            released: self.lines.iter().rfind(release).map(VersionLine::at),
            lines: self.lines.iter().map(VersionLine::at).collect(),
        }
    }

    /// The moves to play: `recorded` with this version over them. A leaf the version
    /// sets follows the version from that line until a release naming it (or a whole it
    /// is part of), where it is set as the recorded moves have it there (over `base`, the
    /// settings the recorded moves change) and follows them again.
    pub fn over(&self, base: &Value, recorded: &Log) -> Log {
        let spans = self.spans();
        let mut out = recorded.clone();
        let mut back = Vec::new();
        let player = spans
            .iter()
            .any(|s| s.2.is_some())
            .then(|| Player::new(base.clone(), recorded.clone()));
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

/// The controls a version holds to its end, for recorded moves added to those it is
/// already over ([`Version::held`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    /// Each leaf held, and from which sample.
    on: Vec<(Keys, u64)>,
    /// The last release's sample.
    released: Option<u64>,
    /// Every line's sample, in order.
    lines: Vec<u64>,
}

impl Held {
    /// Of the recorded moves `more`, what is played: as [`Version::over`] all of them would
    /// have it. `None` when that has to be made again: one at or before a release (what is
    /// given back there may be another value), or at the sample of a line (which comes
    /// after it).
    pub fn added(&self, more: Vec<Move>) -> Option<Vec<Move>> {
        let mut out = Vec::with_capacity(more.len());
        for m in more {
            if self.released.is_some_and(|r| m.at <= r) || self.lines.binary_search(&m.at).is_ok() {
                return None;
            }
            let held = |q: &[String]| {
                self.on
                    .iter()
                    .any(|(k, from)| *from <= m.at && q.starts_with(k))
            };
            if let Some(set) = filter(&m.set, |q| !held(q)) {
                out.push(Move { at: m.at, set });
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests;
