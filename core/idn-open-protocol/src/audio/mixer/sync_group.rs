//! A mixer's adapting lanes held in line (R.30, idn-routing.md §A.14).

use super::*;

/// The adapting lanes of one mixer (R.30): each says what its path needs, and every one
/// holds the largest, so the sources mixed together stay in line (two microphones on one
/// voice a few ms apart would comb). A lane that stops saying is forgotten after
/// [`SYNC_FORGET`].
#[derive(Default)]
pub(crate) struct SyncGroup {
    /// Each lane's need, whether it has measured its path, and when it said so.
    wants: Mutex<Vec<(usize, f64, bool, Instant)>>,
    /// The site's floor for this mixer's receiver (its sync group across machines,
    /// idn-routing.md §A.14), ms as f64 bits; 0: none.
    pub(super) floor: AtomicU64,
}

pub(super) const SYNC_FORGET: Duration = Duration::from_secs(5);

/// What a lane hears back from its group ([`SyncGroup::publish`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Said {
    /// The group's target: the largest fresh need, at least the site's floor.
    pub(crate) group_ms: f64,
    /// The largest fresh need of the other lanes that have measured their paths (the
    /// floor left out). `None`: no such lane.
    pub(crate) others_ms: Option<f64>,
}

impl SyncGroup {
    /// Lane `id` needs `want_ms`, from its measured path (`measured`) or from what it has
    /// seen of it so far: the group's target, and what the other measured lanes need.
    pub(crate) fn publish(&self, id: usize, want_ms: f64, measured: bool, now: Instant) -> Said {
        let mut w = self.wants.lock_ok();
        w.retain(|(i, _, _, at)| *i != id && now.duration_since(*at) < SYNC_FORGET);
        let others_ms = w
            .iter()
            .filter(|(_, _, measured, _)| *measured)
            .map(|(_, m, _, _)| *m)
            .reduce(f64::max);
        w.push((id, want_ms, measured, now));
        let floor = f64::from_bits(self.floor.load(Ordering::Relaxed));
        let group_ms = w
            .iter()
            .map(|(_, m, _, _)| *m)
            .fold(want_ms.max(floor), f64::max);
        Said {
            group_ms,
            others_ms,
        }
    }

    /// The largest fresh need of its lanes (the floor left out): what the receiver tells
    /// the site. `None`: no adapting lane.
    pub(crate) fn need(&self, now: Instant) -> Option<f64> {
        let w = self.wants.lock_ok();
        w.iter()
            .filter(|(_, _, _, at)| now.duration_since(*at) < SYNC_FORGET)
            .map(|(_, m, _, _)| *m)
            .reduce(f64::max)
    }
}
