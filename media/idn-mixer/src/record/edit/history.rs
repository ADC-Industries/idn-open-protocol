//! An edit list's history: each step with what turns it back and what does it again,
//! kept beside the list (`edit.<name>.undo.jsonl`) through restarts.
//!
//! The file is written to at its end: a line for each step, and one for each change of
//! the place in the history (an undo or a redo). It is written whole again when the
//! lines no longer wanted (steps turned back and dropped, steps fallen off) outgrow the
//! ones kept, and when it would grow over its limit.
//!
//! What one save adds ends with the list's `rev` it belongs to. The list is saved first:
//! a power cut between the two leaves a history that isn't the list's, and undoing with
//! it would make a list nobody made. Such a history is set aside, never used.

use super::{EditList, Marker, Region};
use idn_library::recording::NamedFiles;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;

/// Steps kept when a desk's setting doesn't say.
pub const STEPS_DEFAULT: usize = 500;
/// A history's file, at most (bytes): older steps fall off above it.
pub const BYTES_MAX: usize = 64 << 20;
/// The line of the place in the history, at most (bytes).
const PLACE_BYTES: usize = 80;

/// The difference between a list before a step and after it, by region.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Delta {
    /// Regions the step removed or changed, as they were.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<Region>,
    /// Regions the step made or changed, as they are after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<Region>,
    /// Regions the step only moved on the timeline: by how much, and which.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shifted: Vec<(i64, Vec<String>)>,
    /// The timeline's markers before and after, when the step changed them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markers: Option<(Vec<Marker>, Vec<Marker>)>,
    /// The next id's number before and after.
    #[serde(default)]
    pub next: (u64, u64),
}

/// Whether two regions differ in their place on the timeline alone.
fn only_moved(a: &Region, b: &Region) -> bool {
    a.at != b.at && {
        let mut c = a.clone();
        c.at = b.at;
        c == *b
    }
}

impl Delta {
    /// What turns list `a` into list `b`.
    pub fn between(a: &EditList, b: &EditList) -> Delta {
        let old: HashMap<&str, &Region> = a.regions.iter().map(|r| (r.id.as_str(), r)).collect();
        let new: HashMap<&str, &Region> = b.regions.iter().map(|r| (r.id.as_str(), r)).collect();
        let mut d = Delta {
            next: (a.next, b.next),
            ..Delta::default()
        };
        let mut shifted: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        for r in &a.regions {
            match new.get(r.id.as_str()) {
                Some(n) if *n == r => {}
                Some(n) if only_moved(r, n) => {
                    let by = i64::try_from(n.at).unwrap_or(i64::MAX)
                        - i64::try_from(r.at).unwrap_or(i64::MAX);
                    shifted.entry(by).or_default().push(r.id.clone());
                }
                Some(n) => {
                    d.before.push(r.clone());
                    d.after.push((*n).clone());
                }
                None => d.before.push(r.clone()),
            }
        }
        d.after.extend(
            b.regions
                .iter()
                .filter(|r| !old.contains_key(r.id.as_str()))
                .cloned(),
        );
        d.shifted = shifted.into_iter().collect();
        if a.markers != b.markers {
            d.markers = Some((a.markers.clone(), b.markers.clone()));
        }
        d
    }

    /// Whether it changes nothing.
    pub fn is_empty(&self) -> bool {
        self.before.is_empty()
            && self.after.is_empty()
            && self.shifted.is_empty()
            && self.markers.is_none()
    }

    /// The regions it changed, removed and made, by id.
    pub fn ids(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        let was: Vec<&str> = self.before.iter().map(|r| r.id.as_str()).collect();
        let is: Vec<&str> = self.after.iter().map(|r| r.id.as_str()).collect();
        let mut changed: Vec<String> = was
            .iter()
            .filter(|i| is.contains(i))
            .map(|i| (*i).to_owned())
            .collect();
        changed.extend(self.shifted.iter().flat_map(|(_, ids)| ids.iter().cloned()));
        let removed = was
            .iter()
            .filter(|i| !is.contains(i))
            .map(|i| (*i).to_owned())
            .collect();
        let added = is
            .iter()
            .filter(|i| !was.contains(i))
            .map(|i| (*i).to_owned())
            .collect();
        (changed, removed, added)
    }

    fn turn(
        list: &mut EditList,
        out: &[Region],
        put: &[Region],
        shifted: &[(i64, Vec<String>)],
        sign: i64,
    ) {
        let gone: std::collections::HashSet<&str> = out.iter().map(|r| r.id.as_str()).collect();
        list.regions.retain(|r| !gone.contains(r.id.as_str()));
        list.regions.extend(put.iter().cloned());
        let by: HashMap<&str, i64> = shifted
            .iter()
            .flat_map(|(by, ids)| ids.iter().map(move |i| (i.as_str(), *by * sign)))
            .collect();
        if !by.is_empty() {
            for r in &mut list.regions {
                if let Some(by) = by.get(r.id.as_str()) {
                    r.at = r.at.saturating_add_signed(*by);
                }
            }
        }
    }

    /// The step done on `list` (a redo).
    pub fn forth(&self, list: &mut EditList) {
        Delta::turn(list, &self.before, &self.after, &self.shifted, 1);
        if let Some((_, m)) = &self.markers {
            list.markers.clone_from(m);
        }
        // (Ids are never used again: the number never goes back, an undo's neither.)
        list.next = list.next.max(self.next.1);
    }

    /// The step turned back on `list` (an undo).
    pub fn back(&self, list: &mut EditList) {
        Delta::turn(list, &self.after, &self.before, &self.shifted, -1);
        if let Some((m, _)) = &self.markers {
            list.markers.clone_from(m);
        }
        list.next = list.next.max(self.next.1);
    }
}

/// One step of the history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub description: String,
    /// When it was done (milliseconds since 1970).
    pub at_ms: u64,
    /// How many ops it held.
    pub ops: usize,
    pub delta: Delta,
    /// What it moved along the timeline: what else lies on it (the place played, mix
    /// versions) goes with it, and back with an undo.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ripples: Vec<super::Ripple>,
    /// The mix versions' lines its ripples took to the cut of a span they closed, where
    /// they were: an undo puts them back there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taken: Vec<Taken>,
}

/// Lines of a mix version on the list's timeline that a step's ripple closing a span took
/// to its cut, where they were (§M.37).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Taken {
    /// The ripple's place in the step's.
    pub ripple: usize,
    /// The version's name.
    pub version: String,
    /// The lines, as the version's file has them.
    pub lines: Vec<Value>,
}

/// What a ripple of a step, an undo or a redo does to the mix versions on the timeline,
/// besides moving them.
#[derive(Debug, Clone, PartialEq)]
pub enum Turn {
    /// Done (a step, a redo): what it takes to a cut kept with step `step` of the
    /// history, as its ripple `ripple`'s.
    Forth { step: usize, ripple: usize },
    /// Turned back (an undo): what its doing took, put back.
    Back(Vec<Taken>),
}

impl Step {
    pub fn new(description: &str, ops: usize, delta: Delta, ripples: Vec<super::Ripple>) -> Step {
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Step {
            description: description.to_owned(),
            at_ms,
            ops,
            delta,
            ripples,
            taken: Vec::new(),
        }
    }

    /// Its ripples done, as step `step` of the history.
    pub fn turns_forth(&self, step: usize) -> Vec<Turn> {
        (0..self.ripples.len())
            .map(|ripple| Turn::Forth { step, ripple })
            .collect()
    }

    /// Its ripples turned back, the last first ([`super::Ripple::all_back`]'s order).
    pub fn turns_back(&self) -> Vec<Turn> {
        (0..self.ripples.len())
            .rev()
            .map(|i| {
                Turn::Back(
                    self.taken
                        .iter()
                        .filter(|t| t.ripple == i)
                        .cloned()
                        .collect(),
                )
            })
            .collect()
    }
}

/// A list's history: its steps, and the place in them (the steps before it are done,
/// those from it on are turned back and can be done again). Its steps are shared with its
/// copies: a copy costs little, to be changed and kept only once it is saved.
#[derive(Debug, Clone)]
pub struct History {
    steps: Vec<Arc<Step>>,
    position: usize,
    max: usize,
    /// Lines to add to the file at the next save; `None`: the file is written whole.
    pending: Option<Vec<Value>>,
    /// Lines in the file now.
    lines: usize,
    /// Its file is there and couldn't be read: kept beside the new one at the next save.
    unread: bool,
    /// The file's length as last read or written: one of another length is written whole.
    bytes: u64,
    /// The file's size, at most.
    bytes_max: usize,
    /// The list's `rev` this history belongs to (`None`: its file doesn't say).
    rev: Option<u64>,
    /// Lines came after the last one with a `rev`, or its last line is half a one: a save
    /// that didn't come to its end.
    unended: bool,
}

/// A history's line, read.
enum Line {
    Position(u64),
    Step(Box<Step>),
    Replace(Box<Step>),
    /// Of another kind.
    Other,
}

impl Line {
    /// `None`: not one that can be read.
    fn read(line: &str) -> Option<(Line, Option<u64>)> {
        let mut v: Value = serde_json::from_str(line).ok()?;
        let rev = v["rev"].as_u64();
        let what = if let Some(p) = v["position"].as_u64() {
            Line::Position(p)
        } else if let Some(s) = v.get_mut("step") {
            Line::Step(serde_json::from_value(s.take()).ok()?)
        } else if let Some(s) = v.get_mut("replace") {
            Line::Replace(serde_json::from_value(s.take()).ok()?)
        } else {
            Line::Other
        };
        Some((what, rev))
    }
}

impl History {
    /// An empty one keeping `max` steps.
    pub fn new(max: usize) -> History {
        History {
            steps: Vec::new(),
            position: 0,
            max: max.max(1),
            pending: None,
            lines: 0,
            unread: false,
            bytes: 0,
            bytes_max: BYTES_MAX,
            rev: None,
            unended: false,
        }
    }

    /// The history in a file's `text`. A torn last line is skipped, and the file written
    /// whole at the next save (a line added after half a one would be lost with it). With a
    /// line that can't be read before its last one, a step is missing in the middle and the
    /// places after it count wrong: empty, and the file set aside at the next save.
    pub fn parse(text: &str, max: usize) -> History {
        let mut h = History::new(max);
        let mut torn = false;
        for line in text.lines() {
            if torn {
                let mut none = History::new(max);
                none.unread = true;
                return none;
            }
            let Some((what, rev)) = Line::read(line) else {
                torn = true;
                continue;
            };
            h.lines += 1;
            match what {
                Line::Position(p) => {
                    h.position = usize::try_from(p).unwrap_or(usize::MAX).min(h.steps.len());
                }
                Line::Step(s) => {
                    h.steps.truncate(h.position);
                    h.steps.push(Arc::from(s));
                    h.position = h.steps.len();
                }
                Line::Replace(s) => {
                    h.steps.truncate(h.position);
                    h.steps.pop();
                    h.steps.push(Arc::from(s));
                    h.position = h.steps.len();
                }
                Line::Other => {}
            }
            h.unended = rev.is_none();
            h.rev = rev.or(h.rev);
        }
        // (A file cut down to its newest steps for sending says no `rev` at all.)
        h.unended = if h.rev.is_none() { torn } else { h.unended };
        h.bytes = text.len() as u64;
        h.pending = (!torn && text.ends_with('\n')).then(Vec::new);
        h.trim();
        h
    }

    /// This history if it is the one of the list at `rev`; else an empty one, said in the
    /// log, its file set aside at the next save.
    pub fn of_list(self, rev: u64, dir: &Path, name: &str) -> History {
        if !self.unread && !self.unended && self.rev.is_none_or(|r| r == rev) {
            return self;
        }
        if !self.unread {
            idn_open_protocol::log::log(&format!(
                "mixer: {}: the history of edit list {name} isn't the one of the list as saved \
                 (a save was cut short): its steps can't be undone; it is kept as .bak",
                dir.display()
            ));
        }
        let mut empty = History::new(self.max);
        empty.unread = true;
        empty
    }

    /// It belongs to the list at `rev` from its next save.
    pub fn set_rev(&mut self, rev: u64) {
        self.rev = Some(rev);
    }

    /// The history of list `name` kept in folder `dir` (none there: empty). One that can't be
    /// read: empty too, said in the log, and its file not written over ([`save`](Self::save)).
    pub fn load(dir: &Path, name: &str, max: usize) -> History {
        let mut empty = History::new(max);
        let Some(path) = NamedFiles::Edit.history(name).map(|f| dir.join(f)) else {
            return empty;
        };
        match idn_common::fsutil::read_capped(&path, BYTES_MAX as u64 * 2) {
            Ok(b) => {
                let mut h = History::parse(&String::from_utf8_lossy(&b), max);
                h.bytes = b.len() as u64;
                if h.unread {
                    idn_open_protocol::log::log(&format!(
                        "mixer: {}: an edit list's history has a line that can't be read: its \
                         steps can't be undone; it is kept as .bak",
                        path.display()
                    ));
                }
                h
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => empty,
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "mixer: {}: an edit list's history not read: {e}",
                    path.display()
                ));
                empty.unread = true;
                empty
            }
        }
    }

    /// Steps over the most kept fall off, the oldest first.
    fn trim(&mut self) {
        while self.steps.len() > self.max {
            self.drop_one();
            self.pending = None;
        }
    }

    /// The oldest step dropped; with none done, the last one to do again (the next redo
    /// needs the ones before it).
    fn drop_one(&mut self) {
        if self.position > 0 {
            self.steps.remove(0);
            self.position -= 1;
        } else {
            self.steps.pop();
        }
    }

    fn line(&mut self, v: Value) {
        if let Some(p) = &mut self.pending {
            p.push(v);
        }
    }

    /// A new step done: what could be done again is dropped.
    pub fn push(&mut self, step: Step) {
        self.steps.truncate(self.position);
        self.line(json!({"step": step}));
        self.steps.push(Arc::new(step));
        self.position = self.steps.len();
        self.trim();
    }

    /// The last step done replaced (a gesture's next command).
    pub fn replace_last(&mut self, step: Step) {
        if self.position == 0 {
            return self.push(step);
        }
        self.steps.truncate(self.position);
        self.line(json!({"replace": step}));
        self.steps.pop();
        self.steps.push(Arc::new(step));
        self.position = self.steps.len();
    }

    /// The last step done.
    pub fn last(&self) -> Option<&Step> {
        self.position
            .checked_sub(1)
            .and_then(|i| self.steps.get(i))
            .map(|s| &**s)
    }

    /// The place in the steps: those before it are done.
    pub fn position(&self) -> usize {
        self.position
    }

    /// What step `i`'s ripples took to a cut ([`Step::taken`]). Whether that changed.
    pub fn set_taken(&mut self, i: usize, taken: Vec<Taken>) -> bool {
        let last = i + 1 == self.position && self.position == self.steps.len();
        let Some(s) = self.steps.get_mut(i).filter(|s| s.taken != taken) else {
            return false;
        };
        let s = Arc::make_mut(s);
        s.taken = taken;
        if last {
            let line = json!({"replace": s});
            self.line(line);
        } else {
            // (Another step than the last: the file written whole.)
            self.pending = None;
        }
        true
    }

    pub fn can_undo(&self) -> bool {
        self.position > 0
    }

    pub fn can_redo(&self) -> bool {
        self.position < self.steps.len()
    }

    /// The description of the step an undo would turn back now.
    pub fn undo_words(&self) -> Option<&str> {
        self.last().map(|s| s.description.as_str())
    }

    /// The description of the step a redo would do now.
    pub fn redo_words(&self) -> Option<&str> {
        self.steps
            .get(self.position)
            .map(|s| s.description.as_str())
    }

    /// One step back: the step to turn back.
    pub fn undo(&mut self) -> Option<Step> {
        let s = self.last()?.clone();
        self.position -= 1;
        let p = self.position;
        self.line(json!({"position": p}));
        Some(s)
    }

    /// One step forth: the step to do again.
    pub fn redo(&mut self) -> Option<Step> {
        let s = Step::clone(self.steps.get(self.position)?);
        self.position += 1;
        let p = self.position;
        self.line(json!({"position": p}));
        Some(s)
    }

    /// As `edit_history` answers it.
    pub fn json(&self) -> Value {
        let steps: Vec<Value> = self
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                json!({"n": i + 1, "description": s.description, "at_ms": s.at_ms, "ops": s.ops})
            })
            .collect();
        json!({"steps": steps, "position": self.position})
    }

    /// `v` as the last line of a save: with the list's `rev`.
    fn ending(&self, mut v: Value) -> Value {
        if let (Some(rev), Some(o)) = (self.rev, v.as_object_mut()) {
            o.insert("rev".into(), json!(rev));
        }
        v
    }

    /// The whole file. Over its limit, steps fall off until a quarter of it is free (else
    /// every step from then on would write it whole).
    fn whole(&mut self) -> String {
        let mut lines: VecDeque<String> = self
            .steps
            .iter()
            .map(|s| format!("{}\n", json!({"step": **s})))
            .collect();
        let mut size: usize = lines.iter().map(String::len).sum();
        if size + PLACE_BYTES > self.bytes_max {
            while size + PLACE_BYTES > self.bytes_max / 4 * 3 && lines.len() > 1 {
                let gone = if self.position > 0 {
                    lines.pop_front()
                } else {
                    lines.pop_back()
                };
                self.drop_one();
                size -= gone.map_or(0, |l| l.len());
            }
        }
        let mut t = String::with_capacity(size + PLACE_BYTES);
        t.extend(lines);
        t.push_str(&self.ending(json!({"position": self.position})).to_string());
        t.push('\n');
        t
    }

    /// Brought up to date in folder `dir` for list `name`. An error leaves its file as it
    /// was; this history, saved again, is then written whole. A file that couldn't be read
    /// is kept beside it first, as `.bak`.
    pub fn save(&mut self, dir: &Path, name: &str) -> io::Result<()> {
        let file = NamedFiles::Edit
            .history(name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a list's name"))?;
        let path = dir.join(file);
        if self.unread {
            match std::fs::rename(&path, path.with_extension("jsonl.bak")) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => self.unread = false,
            }
        }
        let add = self.pending.take().map(|mut add| {
            let last = add.pop().map(|v| self.ending(v));
            let n = add.len() + usize::from(last.is_some());
            let text: String = add.iter().chain(&last).map(|v| format!("{v}\n")).collect();
            (n, text)
        });
        // (Added at the end while the file is as this history left it, mostly lines still
        // wanted, and stays under its limit.)
        let here = std::fs::metadata(&path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len());
        match add {
            Some((n, add))
                if here == Some(self.bytes)
                    && self.lines + n <= 2 * self.steps.len() + 16
                    && self.bytes + add.len() as u64 <= self.bytes_max as u64 =>
            {
                if n > 0 {
                    append(&path, add.as_bytes())?;
                }
                self.lines += n;
                self.bytes += add.len() as u64;
            }
            _ => {
                let text = self.whole();
                std::fs::create_dir_all(dir)?;
                idn_common::fsutil::write_atomic(&path, text.as_bytes())?;
                self.lines = self.steps.len() + 1;
                self.bytes = text.len() as u64;
            }
        }
        self.pending = Some(Vec::new());
        Ok(())
    }
}

/// `bytes` added at the end of the file at `path`, on the disk; at an error (a full disk)
/// what came of them is taken off again: half a line there would spoil the next one.
fn append(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new().append(true).open(path)?;
    let was = f.metadata()?.len();
    let done = f.write_all(bytes).and_then(|()| f.sync_data());
    if done.is_err() {
        // (A handle that only appends can't shorten the file everywhere.)
        drop(f);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|f| f.set_len(was));
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A history stays under its size as steps are added at its end, not only when it is
    /// written whole: the newest steps are kept. (It grew past what is read back, and was
    /// then empty at the next start.)
    #[test]
    fn a_history_stays_under_its_size() {
        let dir = idn_common::testing::TempDir::new("mixer-edit-history-size");
        let path = dir.path().join(NamedFiles::Edit.history("cut").unwrap());
        let mut h = History::new(1000);
        h.bytes_max = 10_000;
        for i in 0..100 {
            let words = format!("{i} {}", "x".repeat(500));
            h.push(Step::new(&words, 1, Delta::default(), Vec::new()));
            h.set_rev(i + 1);
            h.save(dir.path(), "cut").unwrap();
            let len = std::fs::metadata(&path).unwrap().len();
            assert!(len <= 10_000, "{len} bytes after step {i}");
        }
        let mut again = History::load(dir.path(), "cut", 1000).of_list(100, dir.path(), "cut");
        assert!((5..100).contains(&again.steps.len()));
        assert_eq!(again.position(), again.steps.len());
        let last = again.undo().unwrap().description;
        assert!(last.starts_with("99 "), "{last}");
    }

    /// With every step turned back, the last ones to do again fall off: the next redo is
    /// still the one that follows.
    #[test]
    fn steps_to_do_again_fall_off_from_the_end() {
        let mut h = History::new(10);
        for i in 0..4 {
            h.push(Step::new(&i.to_string(), 1, Delta::default(), Vec::new()));
        }
        while h.undo().is_some() {}
        h.max = 2;
        h.trim();
        assert_eq!((h.steps.len(), h.redo_words()), (2, Some("0")));
    }
}
