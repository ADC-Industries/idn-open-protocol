//! The check of the library's files against their items ([`LibraryServer::check_start`]):
//! every file read again and its SHA-256 compared with its item's, then the items that
//! carry another file's put right in one step ([`Index::put_right`]). For a library where
//! files of one size and time were once taken for one another, or files were edited with
//! their size and time kept. Asked for by a program;
//! kept in memory: one cut by the library's end is asked for again.

use super::*;
use crate::index::Checked;
use std::collections::VecDeque;

/// The check under way, or how the last one went.
#[derive(Default)]
pub(super) struct Check {
    /// `running`, `finishing`, `done` or `stopped`; "": none since the start.
    state: &'static str,
    /// The items whose files are still to be read.
    todo: VecDeque<Checked>,
    /// Those whose file has another SHA-256.
    wrong: Vec<Checked>,
    /// Set when this check is stopped: the file being read is given up.
    halt: Arc<AtomicBool>,
    files: u64,
    hashed: u64,
    bytes: u64,
    hashed_bytes: u64,
    skipped: u64,
    put_right: u64,
    new_ids: u64,
    edited: u64,
    kept_aside: u64,
    started: u64,
    ended: u64,
}

impl Check {
    fn under_way(&self) -> bool {
        matches!(self.state, "running" | "finishing")
    }

    fn to_json(&self) -> Value {
        let state = if self.state.is_empty() {
            "none"
        } else {
            self.state
        };
        json!({"state": state, "files": self.files, "hashed": self.hashed,
            "bytes": self.bytes, "hashed_bytes": self.hashed_bytes, "skipped": self.skipped,
            "put_right": self.put_right, "new_ids": self.new_ids, "edited": self.edited,
            "kept_aside": self.kept_aside, "started": self.started, "ended": self.ended})
    }
}

impl LibraryServer {
    /// Starts the check: every file of an item with a SHA-256 is read again in the
    /// background, once new files are hashed, at [`HASH_RATE`] at most (about 26 s a GB).
    /// Only when all are read is anything changed, at once: each file whose item carries
    /// another file's SHA-256 is given the item its bytes are (id, title, tags, programs'
    /// data, sets), else a new id; one edited where it is, its size and time kept, keeps its
    /// item (only when that is certain: its SHA-256 was read from the file at that place
    /// before, [`Entry::sha_here`](index::Entry::sha_here)); an item no file is found for
    /// is kept aside, as one
    /// whose file went away. Not recordings (they have no SHA-256) nor archived items (no
    /// file here). A file that changed meanwhile or can't be read is passed over
    /// (`skipped`). Refused while one is under way. Its state now
    /// ([`check_status`](Self::check_status)).
    pub fn check_start(&self) -> Result<Value, String> {
        let todo: VecDeque<Checked> = self.index.lock_ok().to_check().into();
        let mut c = self.check.lock_ok();
        if c.under_way() {
            return Err("a check of the library is under way already".into());
        }
        *c = Check {
            state: "running",
            files: todo.len() as u64,
            bytes: todo.iter().map(|x| x.at.0).sum(),
            todo,
            started: idn_common::epoch::secs(),
            ..Default::default()
        };
        Ok(c.to_json())
    }

    /// Stops the check under way, nothing changed by it (one already putting items right
    /// ends by itself). Its state now.
    pub fn check_stop(&self) -> Value {
        let mut c = self.check.lock_ok();
        if c.state == "running" {
            c.halt.store(true, Ordering::Relaxed);
            c.state = "stopped";
            c.ended = idn_common::epoch::secs();
            c.todo.clear();
            c.wrong.clear();
        }
        c.to_json()
    }

    /// The check under way, or the last one since the library was opened: `{"state":
    /// "none" | "running" | "finishing" | "done" | "stopped", "files", "hashed", "bytes",
    /// "hashed_bytes", "skipped", "put_right", "new_ids", "edited", "kept_aside",
    /// "started", "ended"}` (times in Unix seconds, 0: not yet).
    pub fn check_status(&self) -> Value {
        self.check.lock_ok().to_json()
    }

    /// Whether a check is under way.
    pub(super) fn checking(&self) -> bool {
        self.check.lock_ok().under_way()
    }

    /// Every file read: the items put right, and how it went kept and logged.
    fn check_finish(&self) {
        let wrong = {
            let mut c = self.check.lock_ok();
            if c.state != "running" {
                return;
            }
            c.state = "finishing";
            std::mem::take(&mut c.wrong)
        };
        let mut r = index::Righted::default();
        if !wrong.is_empty() {
            // (Files changed since they were read are seen first.)
            self.rescan();
            // (The facts locked before the index, as everywhere.)
            let mut facts = self.known.facts.lock_ok();
            let mut ix = self.index.lock_ok();
            r = ix.put_right(&wrong);
            // What was found of each one's file, and made of it, may be the other file's
            // (of the same size and time): found and made again.
            for id in &r.given {
                if let Some((_, _, f)) = facts.remove(id) {
                    forget_made_here(&self.dir, id, &f);
                    self.work.facts_dirty.store(true, Ordering::Relaxed);
                }
            }
            self.saved(&ix);
        }
        let mut c = self.check.lock_ok();
        c.state = "done";
        c.ended = idn_common::epoch::secs();
        c.skipped += r.skipped;
        (c.put_right, c.new_ids, c.kept_aside) = (r.put_right, r.new_ids, r.kept_aside);
        c.edited = r.edited;
        idn_open_protocol::log::log(&format!(
            "library: checked {} files against their items: {} put right, {} given a new id, \
             {} edited in place, {} items without a file kept aside, {} files passed over",
            c.files, c.put_right, c.new_ids, c.edited, c.kept_aside, c.skipped
        ));
    }
}

/// The next step of the check under way: one file read (the library not held meanwhile),
/// or, when all are, the items put right. The library back when there was nothing to do;
/// `None`: something was done, or the library is gone.
pub(super) fn step(
    s: Arc<LibraryServer>,
    lib: &Weak<LibraryServer>,
    stop: &AtomicBool,
) -> Option<Arc<LibraryServer>> {
    if !s.checking() {
        return Some(s);
    }
    let (next, halt) = {
        let mut c = s.check.lock_ok();
        (c.todo.pop_front(), c.halt.clone())
    };
    let Some(mut x) = next else {
        s.check_finish();
        return None;
    };
    // (Where it is now: the library may have moved it since the start.)
    let file = {
        let ix = s.index.lock_ok();
        ix.items.get(&x.id).filter(|e| x.is_still(e)).and_then(|e| {
            x.path.clone_from(&e.path);
            ix.full(&e.path)
        })
    };
    drop(s);
    let same =
        |f: &Path| std::fs::metadata(f).is_ok_and(|m| (m.len(), index::mtime_of(&m)) == x.at);
    let given_up = || stop.load(Ordering::Relaxed) || halt.load(Ordering::Relaxed);
    let sha = file.filter(|f| same(f)).and_then(|f| {
        let sha = index::sha256_paced(&f, HASH_RATE, &given_up).ok()?;
        same(&f).then_some(sha)
    });
    let s = lib.upgrade()?;
    if given_up() {
        return None;
    }
    if sha.as_ref() == Some(&x.was) {
        // (One just moved: its SHA-256 is checked with this.)
        let mut ix = s.index.lock_ok();
        if ix.sha_found_here(&x) {
            s.touched(&ix);
        }
    }
    let mut c = s.check.lock_ok();
    // (Stopped just now: this file is not that check's any more, or of one begun since.)
    if halt.load(Ordering::Relaxed) {
        return None;
    }
    match sha {
        Some(sha) => {
            c.hashed += 1;
            c.hashed_bytes += x.at.0;
            if sha != x.was {
                x.sha = sha;
                c.wrong.push(x);
            }
        }
        None => c.skipped += 1,
    }
    None
}

/// `idn.library.check` `{"how"?: "status" | "start" | "stop"}` → the check's state
/// ([`LibraryServer::check_status`]); `None` when `kind` isn't it. A viewer only asks how it
/// is.
pub(super) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    if kind != kinds::CHECK {
        return None;
    }
    Some(refuse_unknown_fields(kind, v, &["how"]).and_then(|()| {
        let how = match &v["how"] {
            Value::Null => "status",
            h => h.as_str().unwrap_or(""),
        };
        match how {
            "status" => Ok(lib.check_status()),
            "start" | "stop" if who.role == "viewer" => {
                Err("a read-only token doesn't change the library".into())
            }
            "start" => lib.check_start(),
            "stop" => Ok(lib.check_stop()),
            _ => Err("how: status, start or stop".into()),
        }
    }))
}
