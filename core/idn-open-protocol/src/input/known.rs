//! Where this process last reached the sources the site's list named, for while the list
//! doesn't answer.

use super::*;
use std::collections::BTreeSet;

/// Sources remembered at most: past it, the one reached longest ago goes.
const KEPT: usize = 512;

/// Where a source was last reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Reached {
    pub(super) addr: SocketAddr,
    /// The name it announced there (`ndi_identify`): what is at the address must announce it
    /// again.
    pub(super) announced: String,
    /// Whether its discovery hint offered the link ([`Found::link`]).
    pub(super) link: Option<bool>,
}

/// The sources by the list that named them and their name there (in lower case), each with
/// when it was reached (a running number).
struct Known {
    by_name: BTreeMap<(String, String), (u64, Reached)>,
    reached: u64,
    /// The names each list was seen to have, for as long as the program runs.
    the_sites: BTreeSet<(String, String)>,
}

static KNOWN: Mutex<Known> = Mutex::new(Known::new());

impl Known {
    const fn new() -> Known {
        Known {
            by_name: BTreeMap::new(),
            reached: 0,
            the_sites: BTreeSet::new(),
        }
    }

    fn remember(&mut self, list: &str, source: &str, at: Reached) {
        self.reached += 1;
        self.by_name.insert(key(list, source), (self.reached, at));
        if self.by_name.len() > KEPT {
            let oldest = self.by_name.iter().min_by_key(|(_, (n, _))| *n);
            if let Some(k) = oldest.map(|(k, _)| k.clone()) {
                self.by_name.remove(&k);
            }
        }
    }
}

fn key(list: &str, source: &str) -> (String, String) {
    (list.to_owned(), source.to_ascii_lowercase())
}

/// `source`, named by `list`, was reached.
pub(super) fn remember(list: &str, source: &str, at: Reached) {
    KNOWN.lock_ok().remember(list, source, at);
}

/// Where `source` was last reached, as `list` named it.
pub(super) fn last(list: &str, source: &str) -> Option<Reached> {
    let known = KNOWN.lock_ok();
    known
        .by_name
        .get(&key(list, source))
        .map(|(_, at)| at.clone())
}

/// `list` has no such source any more, or another one is at its address.
pub(super) fn forget(list: &str, source: &str) {
    KNOWN.lock_ok().by_name.remove(&key(list, source));
}

/// `list` has `source` (only names an input looked for are noted, so they stay few).
pub(super) fn note_the_sites(list: &str, source: &str) {
    KNOWN.lock_ok().the_sites.insert(key(list, source));
}

/// Whether `list` had `source` at any time since this program started.
pub(super) fn is_the_sites(list: &str, source: &str) -> bool {
    KNOWN.lock_ok().the_sites.contains(&key(list, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sources_reached_last_are_kept() {
        let at = |port| Reached {
            addr: SocketAddr::from(([10, 0, 0, 5], port)),
            announced: "HOST (Cam)".into(),
            link: None,
        };
        let mut k = Known::new();
        k.remember("list", "HOST (Cam)", at(1));
        for n in 1..KEPT {
            k.remember("list", &format!("HOST ({n})"), at(2));
        }
        // Reached again, elsewhere: one entry, and not the oldest any more.
        k.remember("list", "host (cam)", at(3));
        assert_eq!(k.by_name.len(), KEPT);
        k.remember("another list", "HOST (Cam)", at(4));
        assert_eq!(k.by_name.len(), KEPT);
        assert!(!k.by_name.contains_key(&key("list", "HOST (1)")));
        assert_eq!(k.by_name[&key("list", "HOST (Cam)")].1, at(3));
        assert_eq!(k.by_name[&key("another list", "HOST (Cam)")].1, at(4));
    }
}
