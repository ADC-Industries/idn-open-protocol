//! Holds: a program that uses an item's file from its path says so, and the file stays while
//! it does. The library can't see another program's own `open`; it knows of the reads that go
//! through it ([`super::Archive::reads`]) and of these.
//!
//! A hold is given, or refused, in one step with the item's path, under the index; the removal
//! of a file asks for holds under it too. So a hold given a moment earlier always keeps the
//! file, and one asked for a moment later is told that the file is gone. Several holds on one
//! item count each on its own.
//!
//! They are kept in memory: none outlives the library, nor whoever asked for it. One taken in
//! Rust ends with its [`Hold`]; one of a program connected to the IDN Node as it disconnects
//! ([`LibraryServer::program_gone`]); one of another machine of the site, whose going isn't
//! told, once nothing was heard from that machine for [`HOLD_KEPT`].
//!
//! A hold is a use of its item, from when it is given and for as long as it lasts
//! ([`LibraryServer::note_held`]): what is played so is read behind the library's back.

use crate::server::LibraryServer;
use crate::server::{Caller, refuse_unknown_fields};
use crate::{HeldBy, kinds};
use idn_common::code::{Code, LIBRARY_ITEM_AWAY, LIBRARY_ITEM_BUSY, LIBRARY_NO_ITEM, Refusal};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the holds of another machine of the site last after the last request of any kind
/// from it. (One that waits for changes is heard from all the time.)
pub const HOLD_KEPT: Duration = Duration::from_secs(180);

/// The most holds at once: a program that never releases one is told so.
const HOLDS_MOST: usize = 10_000;

/// The longest `why` kept, in characters.
const WHY_MOST: usize = 200;

/// How often a read under way is noted.
const READ_NOTED: Duration = Duration::from_secs(5);

/// Whose a hold is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum By {
    /// The program the library runs in.
    Host,
    /// A program connected to it, by its connection's number.
    Program(u64),
    /// A machine of the site by its key's fingerprint, or a user of the Site Manager by
    /// theirs ("": one nobody knows, whose hold runs out by itself).
    Machine(String),
}

impl By {
    fn of(who: &Caller) -> By {
        if who.fingerprint.is_empty() && who.machine.is_empty() {
            By::Host
        } else {
            By::Machine(who.fingerprint.clone())
        }
    }
}

/// One hold.
struct Held {
    item: String,
    why: String,
    by: By,
    /// The name of the machine it is asked from ("" the library's own).
    machine: String,
    /// When its asker was last heard from.
    heard: Instant,
}

impl Held {
    /// Whether it still counts.
    fn counts(&self) -> bool {
        !matches!(self.by, By::Machine(_)) || self.heard.elapsed() < HOLD_KEPT
    }
}

/// The holds there are, by their ids.
#[derive(Default)]
pub(crate) struct Holds(Mutex<BTreeMap<String, Held>>);

impl Holds {
    /// Item `item` held, for `why`, by `by`: the hold's id.
    fn take(&self, item: &str, why: &str, by: By, machine: &str) -> Result<String, Refusal> {
        let mut all = self.0.lock_ok();
        all.retain(|_, h| h.counts());
        if all.len() >= HOLDS_MOST {
            return Err(Code::TooMany.why(format!(
                "{HOLDS_MOST} holds are kept already: release those no longer needed"
            )));
        }
        let id = idn_open_protocol::random::token_hex(8);
        let why: String = why
            .chars()
            .filter(|c| !c.is_control())
            .take(WHY_MOST)
            .collect();
        all.insert(
            id.clone(),
            Held {
                item: item.to_owned(),
                why,
                by,
                machine: machine.to_owned(),
                heard: Instant::now(),
            },
        );
        Ok(id)
    }

    /// Hold `id` released, by `by` (`None`: whoever's it is). Whether there was one of theirs.
    fn release(&self, id: &str, by: Option<&By>) -> bool {
        let mut all = self.0.lock_ok();
        // (No key: two callers nobody knows aren't one.)
        let known = |by: &By| !matches!(by, By::Machine(f) if f.is_empty());
        let theirs = all
            .get(id)
            .is_some_and(|h| by.is_none_or(|by| known(by) && h.by == *by));
        if theirs {
            all.remove(id);
        }
        theirs
    }

    /// Every hold of `by` released.
    fn gone(&self, by: &By) {
        self.0.lock_ok().retain(|_, h| h.by != *by);
    }

    /// The machine with the key `fingerprint` heard from now: its holds go on.
    pub(crate) fn heard(&self, fingerprint: &str) {
        let mut all = self.0.lock_ok();
        if fingerprint.is_empty() || all.is_empty() {
            return;
        }
        for h in all.values_mut() {
            // (One that ran out stays so: the file may be gone since.)
            if h.counts() && matches!(&h.by, By::Machine(f) if f == fingerprint) {
                h.heard = Instant::now();
            }
        }
    }

    /// Why item `item` is held (`None`: it isn't).
    pub(crate) fn why(&self, item: &str) -> Option<String> {
        let all = self.0.lock_ok();
        let h = all.values().find(|h| h.item == item && h.counts())?;
        Some(if h.why.is_empty() {
            "a program".to_owned()
        } else {
            h.why.clone()
        })
    }

    /// The items held, each once.
    pub(crate) fn items(&self) -> std::collections::BTreeSet<String> {
        let all = self.0.lock_ok();
        let now = all.values().filter(|h| h.counts());
        now.map(|h| h.item.clone()).collect()
    }

    /// Who holds what, said in each of `items`.
    pub(crate) fn annotate(&self, items: &mut [crate::Item]) {
        let all = self.0.lock_ok();
        if all.is_empty() {
            return;
        }
        let mut of: BTreeMap<&str, Vec<HeldBy>> = BTreeMap::new();
        for h in all.values().filter(|h| h.counts()) {
            of.entry(&h.item).or_default().push(HeldBy {
                why: h.why.clone(),
                machine: h.machine.clone(),
            });
        }
        for it in items {
            if let Some(held) = of.get(it.id.as_str()) {
                it.held_by.clone_from(held);
            }
        }
    }
}

/// An item's file held in its place ([`LibraryServer::hold`]) until this is dropped.
pub struct Hold {
    holds: Arc<Holds>,
    id: String,
    path: PathBuf,
}

impl Hold {
    /// The item's file (a recording's folder): there for as long as this is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hold").field("path", &self.path).finish()
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.holds.release(&self.id, None);
    }
}

impl LibraryServer {
    /// Item `id`'s file held for `why` (said with the item, [`crate::Item::held_by`]), and its
    /// path: neither the archive's rules nor an asked [`archive`](Self::archive) removes it
    /// until the [`Hold`] is dropped. For a program that plays or edits a file from its path.
    /// Refused with [`Code::Cloud`] (its file isn't here), [`Code::Busy`] (its new bytes are
    /// coming in) or [`Code::NoSuchItem`].
    pub fn hold(&self, id: &str, why: &str) -> Result<Hold, Refusal> {
        let (id, path) = self.held(id, why, By::Host, "")?;
        Ok(Hold {
            holds: self.archive.holds.clone(),
            id,
            path,
        })
    }

    /// [`hold`](Self::hold) for `by`: the hold's id, and the path.
    fn held(
        &self,
        id: &str,
        why: &str,
        by: By,
        machine: &str,
    ) -> Result<(String, PathBuf), Refusal> {
        // (Nothing in the folder can be told while its disk is away.)
        self.not_away()?;
        let held = self.held_still(|busy| {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or(LIBRARY_NO_ITEM)?;
            if e.archived.is_some() {
                return Err(LIBRARY_ITEM_AWAY.into());
            }
            if busy.arriving.contains(&e.id) {
                return Err(LIBRARY_ITEM_BUSY.into());
            }
            let path = ix
                .full(&e.path)
                .ok_or_else(|| Code::NotFound.why("the item's file isn't there now"))?;
            if ix.seen(&path).map_err(|e| e.to_string())?.is_none() {
                return Err(Code::NotFound.why("the item's file isn't there now"));
            }
            let hold = self.archive.holds.take(&e.id, why, by, machine)?;
            Ok((hold, path))
        });
        if held.is_ok() {
            self.note_used(id);
        }
        held
    }

    /// The items held now used now ([`note_used`](Self::note_used)). (One played every day from
    /// its path under one long hold counted as unread since that began, and the rules took its
    /// file as soon as it ended.)
    pub(super) fn note_held(&self) {
        for id in self.archive.holds.items() {
            self.note_used(&id);
        }
    }

    /// The requests [`kinds::HOLD`] and [`kinds::RELEASE`] of `who`.
    pub(super) fn hold_request(
        &self,
        who: &Caller,
        kind: &str,
        v: &Value,
    ) -> Result<Value, String> {
        self.hold_asked(By::of(who), &who.machine, who.admin(), kind, v)
    }

    fn hold_asked(
        &self,
        by: By,
        machine: &str,
        admin: bool,
        kind: &str,
        v: &Value,
    ) -> Result<Value, String> {
        if kind == kinds::RELEASE {
            refuse_unknown_fields(kind, v, &["hold"])?;
            let id = v["hold"].as_str().ok_or("hold: a hold's id")?;
            // (An administrator any: one left by a program that hangs.)
            let by = (!admin).then_some(&by);
            return Ok(json!({"released": self.archive.holds.release(id, by)}));
        }
        refuse_unknown_fields(kind, v, &["id", "why"])?;
        let id = v["id"].as_str().ok_or("id: an item's id")?;
        let (hold, path) = self.held(id, v["why"].as_str().unwrap_or(""), by, machine)?;
        Ok(json!({"hold": hold, "path": path.display().to_string()}))
    }

    /// [`local`](Self::local) for the program connected as `program` (a number no other has
    /// while this runs): its holds are its own, and end as it goes
    /// ([`program_gone`](Self::program_gone)).
    pub fn local_of(&self, program: u64, v: &Value) -> Result<Value, String> {
        let kind = match v["op"].as_str() {
            Some("hold") => kinds::HOLD,
            Some("release") => kinds::RELEASE,
            _ => return self.local(v),
        };
        let admin = Caller::local(v).admin();
        self.hold_asked(By::Program(program), "", admin, kind, v)
    }

    /// The program connected as `program` ([`local_of`](Self::local_of)) is gone: its holds
    /// released.
    pub fn program_gone(&self, program: u64) {
        self.archive.holds.gone(&By::Program(program));
    }

    /// The file `id` of the file channel (`lib:<id>`, `lib:<id>/<file>`) is being read by a
    /// machine now: not archived meanwhile, nor shortly after
    /// ([`super::ArchiveSettings::drop_idle`]). For a program that serves the library's files
    /// itself, as each piece goes out.
    pub fn note_reading(&self, id: &str) {
        if let Some(rest) = id.strip_prefix(crate::FILE_PREFIX) {
            let item = rest.split_once('/').map_or(rest, |(i, _)| i);
            // (Said for each piece: the index isn't asked every time.)
            let lately = self.archive.read_ago(item);
            if lately.is_none_or(|ago| ago >= READ_NOTED) {
                self.note_item_read(item);
            }
        }
    }

    /// Item `id`'s file is read now, or about to be: noted before its path is looked up, so
    /// that it isn't removed in between. (Nothing for an id of no item.)
    pub fn note_item_read(&self, id: &str) {
        let ix = self.index.lock_ok();
        if let Some(e) = ix.get(id) {
            self.archive.note_read(&e.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The holds of a machine last as long as it is heard from; the others until they are
    /// released, each by whose it is.
    #[test]
    fn a_hold_ends_with_whoever_asked_for_it() {
        let holds = Holds::default();
        let booth = By::Machine("ab".into());
        let there = holds.take("one", "plays\n", booth, "BOOTH").unwrap();
        let here = holds.take("one", "", By::Program(7), "").unwrap();
        assert!(!holds.release(&there, Some(&By::Program(7))));
        assert!(holds.release(&here, Some(&By::Program(7))));
        assert_eq!(holds.why("one").as_deref(), Some("plays"));
        let long_ago = |h: &Holds| {
            for held in h.0.lock_ok().values_mut() {
                held.heard = Instant::now().checked_sub(HOLD_KEPT).unwrap();
            }
        };
        holds.heard("ab");
        assert!(holds.why("one").is_some());
        long_ago(&holds);
        assert!(holds.why("one").is_none() && holds.items().is_empty());
        // (One with no key lets go of nothing: it runs out.)
        let nobody = || By::Machine(String::new());
        let whose = holds.take("two", "", nobody(), "Site Manager").unwrap();
        assert!(!holds.release(&whose, Some(&nobody())));
        long_ago(&holds);
        assert!(holds.why("two").is_none());
        // (Heard from again: what ran out stays so.)
        holds.heard("ab");
        assert!(holds.why("one").is_none());
        holds.take("two", "", By::Program(7), "").unwrap();
        holds.take("two", "", By::Host, "").unwrap();
        long_ago(&holds);
        holds.gone(&By::Program(7));
        assert_eq!(holds.why("two").as_deref(), Some("a program"));
        holds.gone(&By::Host);
        assert!(holds.why("two").is_none());
    }
}
