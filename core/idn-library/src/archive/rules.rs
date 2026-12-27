//! The archive's rules: what goes to the bucket, or leaves the folder, without being asked for.
//! Each is a setting of its own, all off by default:
//! - [`ArchiveSettings::copy_after_min`]: a copy of each item is sent this long after it came
//!   in or last changed, of the kinds [`ArchiveSettings::copy_kinds`] names, whatever its size;
//! - [`ArchiveSettings::after_days`] (recordings: `recordings_after_days`): items not read and
//!   not changed for this many days are archived, one in both places without being sent;
//! - [`ArchiveSettings::free_min_gb`]: while the library's disk has less free, items in both
//!   places are archived, the longest unread first, until it has. It never sends anything to
//!   make room.
//!
//! None takes a pinned item from the folder, or one in use ([`LibraryServer::keeps_file`]). An
//! item whose job failed lately, or was given up by someone, is left alone for a while
//! ([`ArchiveSettings::rule_every`]): a rule that looks each minute would try it each minute.

use super::ArchiveSettings;
use super::jobs::{Ask, Job, What};
use crate::index::{self, Entry};
use crate::server::LibraryServer;
use idn_common::code::Refusal;
use idn_common::sync::LockOk as _;
use serde_json::Value;
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// How often the copies to make, the room on the disk and the items held are looked at.
const LOOK_EVERY: Duration = Duration::from_secs(60);

/// When item `e` came in or last changed, as of `now` (Unix seconds). (A time that is yet to
/// come says nothing.)
fn since(e: &Entry, now: u64) -> u64 {
    let changed = if e.mtime > now { 0 } else { e.mtime };
    changed.max(e.added.min(now))
}

impl LibraryServer {
    /// The rules looked at, those that are due. On both of the archive's threads: whichever is
    /// free (a large upload under way doesn't keep the disk from being cleared).
    pub(super) fn look_at_rules(&self, set: &ArchiveSettings) {
        let due = |at: Option<Instant>, every: Duration| at.is_none_or(|t| t.elapsed() >= every);
        let (days, minutes) = {
            let mut j = self.archive.jobs.lock_ok();
            if j.waiting() {
                return;
            }
            let now = Some(Instant::now());
            let days = due(j.rule_at, set.rule_every);
            if days {
                j.rule_at = now;
            }
            let minutes = due(j.looked_at, LOOK_EVERY);
            if minutes {
                j.looked_at = now;
            }
            (days, minutes)
        };
        if !days && !minutes {
            return;
        }
        // (Refused, its disk away or its index not written: at the rules' next turn.)
        if self.may_change().is_err() {
            return;
        }
        self.note_held();
        let left = self.archive.jobs.lock_ok().left_alone(set.rule_every);
        if days {
            let _ = self.archive_by_days(set, &left);
        }
        if minutes {
            self.copy_by_rule(set, &left);
            if set.free_min_gb > 0
                && let Some(free) = idn_open_protocol::diag::free_room(&self.dir)
            {
                self.make_room(set, free, &left);
            }
        }
    }

    /// The items not read for [`ArchiveSettings::after_days`] queued now (none while it is off
    /// for both items and recordings, or with no archive): their ids. Refused while the
    /// library's disk is away.
    pub fn archive_rule_now(&self) -> Result<Vec<String>, String> {
        self.may_change()?;
        let set = self.archive.set.lock_ok().clone();
        set.map_or(Ok(Vec::new()), |set| {
            self.archive_by_days(&set, &HashSet::new())
        })
    }

    fn archive_by_days(
        &self,
        set: &ArchiveSettings,
        left: &HashSet<String>,
    ) -> Result<Vec<String>, String> {
        if set.after_days == 0 && set.recordings_after_days == 0 {
            return Ok(Vec::new());
        }
        let now = idn_common::epoch::secs();
        self.queue_by_rule(What::Archive, Ask::Rule(set, now), &|_, e| {
            !left.contains(&e.id)
        })
    }

    /// The items due for a copy ([`ArchiveSettings::copy_after_min`]) queued now.
    pub(super) fn copy_by_rule(&self, set: &ArchiveSettings, left: &HashSet<String>) {
        if set.copy_after_min == 0 {
            return;
        }
        let now = idn_common::epoch::secs();
        let after = u64::from(set.copy_after_min) * 60;
        // (Looked at first: most have their copy, and nothing is asked of their files.)
        let due = |_: &index::Index, e: &Entry| {
            e.archived.is_none()
                && e.copy.is_none()
                && !e.path.starts_with('@')
                && set.copy_kinds.contains(&e.kind)
                && now.saturating_sub(since(e, now)) >= after
                && !left.contains(&e.id)
        };
        let _ = self.queue_by_rule(What::Copy, Ask::CopyRule, &due);
    }

    /// The items that `due` and `ask` let through queued for `what`, as many as fit in the
    /// queue (the others at the rule's next look): their ids.
    fn queue_by_rule(
        &self,
        what: What,
        ask: Ask<'_>,
        due: &dyn Fn(&index::Index, &Entry) -> bool,
    ) -> Result<Vec<String>, String> {
        let max = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .map_or(0, |s| s.queue_max);
        let room = max.saturating_sub(self.archive.jobs.lock_ok().queued());
        let busy = self.busy();
        let ids: Vec<(String, Option<Refusal>)> = {
            let ix = self.index.lock_ok();
            ix.items()
                .filter(|e| due(&ix, e) && self.archive_refusal(&ix, e, &busy, ask).is_none())
                .take(room)
                .map(|e| (e.id.clone(), None))
                .collect()
        };
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let v = self.enqueue(ids, what)?;
        Ok(v["queued"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect())
    }

    /// Items in both places queued to be archived, the longest unread first and ahead of the
    /// other jobs, until the library's disk, which has `free` bytes free, will have
    /// [`ArchiveSettings::free_min_gb`]. Only those on that disk; never one pinned, in use,
    /// marked as in use, smaller than `min_bytes`, or whose copy isn't checked as
    /// [`ArchiveSettings::drop_needs_content_check`] asks. With less than half of it free an
    /// upload under way makes way for them.
    pub(super) fn make_room(&self, set: &ArchiveSettings, free: u64, left: &HashSet<String>) {
        let want = u64::from(set.free_min_gb) << 30;
        if free >= want {
            return;
        }
        let checked = set.drop_needs_content_check;
        let busy = self.busy();
        let ix = self.index.lock_ok();
        // (Those queued already, or under way, will free theirs.)
        let coming: u64 = {
            let j = self.archive.jobs.lock_ok();
            j.up.running
                .iter()
                .chain(&j.up.queue)
                .filter(|q| q.what == What::Archive)
                .map(|q| ix.droppable(&q.id, checked))
                .sum()
        };
        let mut need = (want - free).saturating_sub(coming);
        if need == 0 {
            return;
        }
        let mut items: Vec<(u64, &str, u64)> = ix
            .items()
            .filter(|e| {
                let here =
                    |c: &index::Archived| c.disk.as_ref().is_none_or(|d| d.folder.is_empty());
                e.copy.as_ref().is_some_and(here) && !left.contains(&e.id)
            })
            .map(|e| (e, ix.droppable(&e.id, checked)))
            .filter(|(e, bytes)| {
                *bytes > 0
                    && self
                        .archive_refusal(&ix, e, &busy, Ask::Room(set))
                        .is_none()
            })
            .map(|(e, bytes)| (e.used.max(e.added), e.id.as_str(), bytes))
            .collect();
        items.sort_unstable();
        let enough = items
            .iter()
            .position(|(_, _, bytes)| {
                need = need.saturating_sub(*bytes);
                need == 0
            })
            .map_or(items.len(), |i| i + 1);
        items.truncate(enough);
        let mut j = self.archive.jobs.lock_ok();
        // (Each is put ahead of the one before: the longest unread last.)
        for (_, id, _) in items.iter().rev() {
            let job = Job {
                id: (*id).to_owned(),
                what: What::Archive,
            };
            // (Also into a full queue: nothing is sent for them, and the disk needs it.)
            let _ = j.put(job, true, usize::MAX);
        }
        if !items.is_empty() && free < want / 2 {
            j.rest_upload();
        }
    }
}
