//! Sync of chosen top-level sets between campuses, through a shared place
//! (idn-extensions.md §E.12.11.3): a folder on a cloud remote, an on-site S3 store or a
//! plain folder on a share. Campuses never reach each other; each writes what changed in
//! its synced sets to the place and reads what the others wrote, so it works behind any
//! firewall and while a campus is offline (it catches up when it's back).
//!
//! What a synced set takes along: its sets under it, their items (with the items attached
//! to them), the items' titles, tags, kinds and programs' data, merges (as aliases),
//! deletes, and holders' in-use marks (so a delete at one campus warns about a use at
//! another). Items keep the same ids at every campus. Where a file sits is each campus's
//! own: a new item comes in under a folder named after the top-level set. A recording
//! (a desk's multitrack, [`crate::recording`]) and a file in the library's exports
//! ([`index::EXPORTS`]) never travel, in a synced set or not ([`Entry::local_only`]).
//!
//! The place, per synced set (named by the top-level set's id):
//! - `SET/c/CAMPUS/NNNNNNNNNNNN`: a campus's changes, numbered batches (CBOR, as the
//!   index's own records);
//! - `SET/c/CAMPUS/about`: the campus's name, the set's name and its holders' marks;
//! - `SET/c/CAMPUS/seen`: when the campus was last at the place (Unix ms by its own
//!   clock, as text), written at most every [`SEEN_EVERY`];
//! - `SET/f/SHA256`: the files' bytes, once each.
//!
//! Each campus keeps, per item and set, the state last agreed (what it sent or took). A
//! change it sends says the state it was made against; one that comes in made against
//! another while this campus changed the item too is not picked: both kept, the item
//! `needs_choice` ([`SetSync::choose`]). Sets are merged instead (items and sets added and
//! removed on both sides kept). An item's entry arrives before its bytes: it says "not
//! here" (`away`) until they have come.
//!
//! The size limit ([`Index::sync_max_mb`]): a file over it travels as an entry only. The
//! campus that has it sends its bytes to the place only when another campus asks for them
//! (`wants` in that campus's `about`: the files it waits for that the place hasn't got);
//! a campus fetches one over its own limit only when it is pinned or asked for there.

use crate::META_DIR;
use crate::index::{self, Entry, Index, Set};
use idn_common::sync::LockOk as _;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod api;
mod apply;
mod incoming;
mod merge3;
mod on_demand;
mod outgoing;
mod place;
mod rounds;
mod set_state;
mod state;
mod wire;

pub use api::SetSync;
use apply::*;
use incoming::*;
use merge3::*;
use on_demand::*;
use outgoing::*;
pub use place::{FolderPlace, Place};
pub(crate) use set_state::out_key;
use set_state::*;
pub(crate) use state::now_ms;
use state::*;
pub use state::{DELETED_KEPT, MAX_PIN_HOLDERS, MAX_PINS, Mode};
use wire::*;

/// A change is sent this long after it was made at most (changes meanwhile go together).
pub const SEND_AFTER: Duration = Duration::from_secs(5);
/// How often the place is looked at for other campuses' changes.
pub const LOOK_EVERY: Duration = Duration::from_secs(15);
/// A campus that asked what the place holds is given its place this long, syncing
/// nothing yet.
pub const LOOKING_FOR: Duration = Duration::from_secs(10 * 60);
/// A campus says it was at the place (its `seen`) at most this often per synced set, and
/// reads each other campus's at most this often.
pub const SEEN_EVERY: Duration = Duration::from_secs(15 * 60);
/// At most this many changes in one batch (a big set sent the first time: several)…
const BATCH_MAX: usize = 2000;
/// …and at most this many bytes, well inside what a cloud place reads whole (2 MiB).
const BATCH_BYTES: usize = 1 << 20;
/// The sync's own state, in the library's [`META_DIR`].
const STATE_FILE: &str = "sync.json";
/// At most this many files asked for in a campus's `about` at once (the rest after them).
const MAX_WANTS: usize = 1000;
/// Files on their way in, in the library's [`META_DIR`].
const INCOMING_DIR: &str = "sync-incoming";
/// What a change that came from another campus is said to be by (the trash's `by`).
const BY: &str = "sync";

#[cfg(test)]
mod tests;
