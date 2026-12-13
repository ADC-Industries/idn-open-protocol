//! When announcements go (RFC 6762 §8.3): pure, the time given.

use std::time::{Duration, Instant};

/// The least time between two bursts of announcements.
pub const BURST_EVERY: Duration = Duration::from_millis(250);

/// Announcements waiting: each instance named is announced as it is when sent (one renamed
/// again meanwhile isn't brought back), `repeats` times a second apart; at most a burst
/// every [`BURST_EVERY`] (bug run K1-4, K3-3: a thread a rename, each sending what was
/// current a second before; no limit). Names are compared without case.
#[derive(Debug, Clone)]
pub struct Schedule {
    /// Times each name is announced in all.
    repeats: u32,
    /// Names to announce for the first time.
    now: Vec<String>,
    /// Names to announce again, with how many more times after the next, and when: each
    /// its own second after it went (one merged with older names' repeat went again
    /// within the second; bug run 2026-12).
    later: Vec<(String, u32, Instant)>,
    /// When the last burst went.
    last_burst: Option<Instant>,
}

/// Adds the `names` not in `list` yet (case ignored).
fn add_once(list: &mut Vec<String>, names: impl IntoIterator<Item = String>) {
    for n in names {
        if !list.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
            list.push(n);
        }
    }
}

impl Schedule {
    /// Nothing waiting; each name announced `repeats` times (RFC 6762 §8.3: at least two).
    pub fn new(repeats: u32) -> Schedule {
        Schedule {
            repeats: repeats.max(1),
            now: Vec::new(),
            later: Vec::new(),
            last_burst: None,
        }
    }

    /// Names to announce, from the next burst on.
    pub fn add(&mut self, names: impl IntoIterator<Item = String>) {
        add_once(&mut self.now, names);
    }

    /// The names due now, if a burst may go: those added since the last one, and those
    /// waiting to go again whose second has come (together, as one burst).
    pub fn due(&mut self, now: Instant) -> Option<Vec<String>> {
        if self
            .last_burst
            .is_some_and(|t| now.duration_since(t) < BURST_EVERY)
        {
            return None;
        }
        let first = std::mem::take(&mut self.now);
        let mut names = first.clone();
        let mut again: Vec<(String, u32)> = Vec::new();
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.later)
            .into_iter()
            .partition(|(_, _, at)| now >= *at);
        self.later = waiting;
        for (n, left, _) in ready {
            add_once(&mut names, [n.clone()]);
            if left > 1 {
                again.push((n, left - 1));
            }
        }
        if names.is_empty() {
            return None;
        }
        // The ones sent the first time go again a second on (RFC 6762 §8.3).
        let more = self.repeats - 1;
        if more > 0 {
            again.extend(first.into_iter().map(|n| (n, more)));
        }
        let next = now + Duration::from_secs(1);
        for (n, left) in again {
            match self
                .later
                .iter_mut()
                .find(|(x, _, _)| x.eq_ignore_ascii_case(&n))
            {
                Some(e) => {
                    e.1 = e.1.max(left);
                    e.2 = next;
                }
                None => self.later.push((n, left, next)),
            }
        }
        self.last_burst = Some(now);
        Some(names)
    }
}
