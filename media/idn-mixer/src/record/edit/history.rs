//! An edit list's history: each step with what turns it back and what does it again,
//! kept beside the list (`edit.<name>.undo.jsonl`) through restarts.
//!
//! The file is written to at its end: a line for each step, and one for each change of
//! the place in the history (an undo or a redo). It is written whole again when the
//! lines no longer wanted (steps turned back and dropped, steps fallen off) outgrow the
//! ones kept.

use super::{EditList, Marker, Region};
use idn_library::recording::NamedFiles;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;

/// Steps kept when a desk's setting doesn't say.
pub const STEPS_DEFAULT: usize = 500;
/// A history's file, at most (bytes): older steps fall off above it.
pub const BYTES_MAX: usize = 64 << 20;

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
    pending: Option<Vec<String>>,
    /// Lines in the file now.
    lines: usize,
    /// Its file is there and couldn't be read: kept beside the new one at the next save.
    unread: bool,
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
        }
    }

    /// The history in a file's `text` (a torn last line is skipped).
    pub fn parse(text: &str, max: usize) -> History {
        let mut h = History::new(max);
        let mut lines = 0;
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            lines += 1;
            if let Some(p) = v["position"].as_u64() {
                h.position = usize::try_from(p).unwrap_or(usize::MAX).min(h.steps.len());
            } else if let Ok(s) = serde_json::from_value::<Step>(v["step"].clone()) {
                h.steps.truncate(h.position);
                h.steps.push(Arc::new(s));
                h.position = h.steps.len();
            } else if let Ok(s) = serde_json::from_value::<Step>(v["replace"].clone()) {
                h.steps.truncate(h.position);
                h.steps.pop();
                h.steps.push(Arc::new(s));
                h.position = h.steps.len();
            }
        }
        h.lines = lines;
        h.pending = Some(Vec::new());
        h.trim();
        h
    }

    /// The history of list `name` kept in folder `dir` (none there: empty). One that can't be
    /// read: empty too, said in the log, and its file not written over ([`save`](Self::save)).
    pub fn load(dir: &Path, name: &str, max: usize) -> History {
        let mut empty = History::new(max);
        let Some(path) = NamedFiles::Edit.history(name).map(|f| dir.join(f)) else {
            return empty;
        };
        match idn_common::fsutil::read_capped(&path, BYTES_MAX as u64 * 2) {
            Ok(b) => History::parse(&String::from_utf8_lossy(&b), max),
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
        if self.steps.len() > self.max {
            let n = self.steps.len() - self.max;
            self.steps.drain(..n);
            self.position = self.position.saturating_sub(n);
            self.pending = None;
        }
    }

    fn line(&mut self, v: &Value) {
        if let Some(p) = &mut self.pending {
            p.push(v.to_string());
        }
    }

    /// A new step done: what could be done again is dropped.
    pub fn push(&mut self, step: Step) {
        self.steps.truncate(self.position);
        self.line(&json!({"step": step}));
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
        self.line(&json!({"replace": step}));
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
            self.line(&line);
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
        self.line(&json!({"position": p}));
        Some(s)
    }

    /// One step forth: the step to do again.
    pub fn redo(&mut self) -> Option<Step> {
        let s = Step::clone(self.steps.get(self.position)?);
        self.position += 1;
        let p = self.position;
        self.line(&json!({"position": p}));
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

    fn whole(&self) -> String {
        let mut t = String::new();
        for s in &self.steps {
            t.push_str(&json!({"step": **s}).to_string());
            t.push('\n');
        }
        t.push_str(&json!({"position": self.position}).to_string());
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
        let add = self.pending.take();
        let grown = add.as_ref().map_or(0, Vec::len) + self.lines;
        match add {
            // (Added at the end while the file is mostly lines still wanted.)
            Some(add) if path.is_file() && grown <= 2 * self.steps.len() + 16 => {
                if !add.is_empty() {
                    let mut t = add.join("\n");
                    t.push('\n');
                    append(&path, t.as_bytes())?;
                }
                self.lines = grown;
            }
            _ => {
                let mut text = self.whole();
                while text.len() > BYTES_MAX && self.steps.len() > 1 {
                    self.steps.remove(0);
                    self.position = self.position.saturating_sub(1);
                    text = self.whole();
                }
                std::fs::create_dir_all(dir)?;
                idn_common::fsutil::write_atomic(&path, text.as_bytes())?;
                self.lines = self.steps.len() + 1;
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
