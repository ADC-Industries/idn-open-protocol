//! Who listened to what: one entry's fields ([`Listened`]), what a read asks
//! ([`ListenedPick`]) and what it answers ([`ListenedPage`]), the same for the media
//! library's items and IDN Voice's recordings, so a program reads both logs with one piece
//! of code. Each keeps its entries where it keeps the rest (the library a file, Voice its
//! store); which of them a read gives, and its pages, are settled here
//! ([`ListenedPage::take`]).

use serde::{Deserialize, Serialize};

/// Entries a page holds when a read names no limit, and at most.
pub const LIMIT_DEFAULT: usize = 100;
pub const LIMIT_MAX: usize = 1000;

/// A play link made of an item.
pub const LINK: &str = "link";
/// A fetch begun of an item.
pub const FETCH: &str = "fetch";
/// A recording played, as the site's program reported it.
pub const PLAY: &str = "play";

/// One time somebody listened to an item or a recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listened {
    /// Its number in the log, growing.
    pub seq: u64,
    /// When, Unix seconds.
    pub at: u64,
    /// The library's item, or Voice's recording (its number as text); it may be gone since.
    pub id: String,
    /// Who ("" not known).
    pub user: String,
    /// The machine it was asked from ("" not known).
    pub machine: String,
    /// How: [`LINK`], [`FETCH`] or [`PLAY`].
    pub how: String,
    /// How much of it was played, ms; left out when nobody said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
}

/// Which entries a read gives, oldest first: every field may be left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListenedPick {
    /// This item's or recording's only (none or "": every one's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// This user's only (none or "": everybody's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// From this time to that, both in it (Unix seconds).
    pub from: u64,
    pub to: u64,
    /// Only entries numbered above this: a page's `next`, for the page after it.
    pub after: u64,
    /// At most this many (1 to [`LIMIT_MAX`]).
    pub limit: usize,
}

impl Default for ListenedPick {
    fn default() -> ListenedPick {
        ListenedPick {
            id: None,
            user: None,
            from: 0,
            to: u64::MAX,
            after: 0,
            limit: LIMIT_DEFAULT,
        }
    }
}

impl ListenedPick {
    /// Whether entry `e` is one of those asked for.
    pub fn takes(&self, e: &Listened) -> bool {
        let is = |asked: &Option<String>, v: &str| {
            asked.as_deref().is_none_or(|a| a.is_empty() || a == v)
        };
        e.seq > self.after
            && (self.from..=self.to).contains(&e.at)
            && is(&self.id, &e.id)
            && is(&self.user, &e.user)
    }
}

/// A page of the log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenedPage {
    /// Whether the log is being written now (Voice's always is).
    pub on: bool,
    /// Oldest first.
    pub entries: Vec<Listened>,
    /// What to give as `after` for the next page; none once there is no more.
    pub next: Option<u64>,
}

impl ListenedPage {
    /// An empty page of a log that is `on` or not.
    pub fn new(on: bool) -> ListenedPage {
        ListenedPage {
            on,
            ..ListenedPage::default()
        }
    }

    /// The log's next entry (given in the order of their numbers), kept when `pick` asks
    /// for it; `false` once the page is settled and no more need be read.
    pub fn take(&mut self, pick: &ListenedPick, e: Listened) -> bool {
        if !pick.takes(&e) {
            return true;
        }
        if self.entries.len() >= pick.limit.clamp(1, LIMIT_MAX) {
            // (One more than the page holds: there is a next page.)
            self.next = self.entries.last().map(|e| e.seq);
            return false;
        }
        self.entries.push(e);
        true
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(seq: u64, at: u64, id: &str, user: &str) -> Listened {
        Listened {
            seq,
            at,
            id: id.into(),
            user: user.into(),
            machine: String::new(),
            how: PLAY.into(),
            ms: None,
        }
    }

    /// The page of `log` that `pick` asks for.
    fn page(log: &[Listened], pick: &ListenedPick) -> ListenedPage {
        let mut p = ListenedPage::new(true);
        for e in log {
            if !p.take(pick, e.clone()) {
                break;
            }
        }
        p
    }

    /// An entry, a read and a page to JSON and back: how much was played left out when not
    /// known, `next` always there, every field of a read optional.
    #[test]
    fn the_shapes_go_to_json_and_back() {
        let mut e = entry(3, 1000, "7", "Sam");
        let v = json!(e);
        assert_eq!(
            v,
            json!({"seq": 3, "at": 1000, "id": "7", "user": "Sam", "machine": "", "how": "play"})
        );
        assert_eq!(serde_json::from_value::<Listened>(v).unwrap(), e);
        e.ms = Some(1200);
        let v = json!(e);
        assert_eq!(v["ms"], 1200);
        assert_eq!(serde_json::from_value::<Listened>(v).unwrap(), e);

        let none: ListenedPick = serde_json::from_value(json!({})).unwrap();
        assert_eq!(none, ListenedPick::default());
        let pick = ListenedPick {
            id: Some("7".into()),
            after: 2,
            ..ListenedPick::default()
        };
        let v = json!(pick);
        assert!(v.get("user").is_none());
        assert_eq!(serde_json::from_value::<ListenedPick>(v).unwrap(), pick);

        let p = page(&[e], &ListenedPick::default());
        let v = json!(p);
        assert!(v["next"].is_null() && v.get("next").is_some());
        assert_eq!(serde_json::from_value::<ListenedPage>(v).unwrap(), p);
    }

    /// Pages follow each other by `next` until there is no more; the filters by item, user
    /// and time (both ends in it), alone and together.
    #[test]
    fn pages_and_filters() {
        let log: Vec<Listened> = (1..=5)
            .map(|n| {
                let (id, user) = if n % 2 == 0 {
                    ("b", "Kim")
                } else {
                    ("a", "Sam")
                };
                entry(n, n * 10, id, user)
            })
            .collect();
        let seqs = |p: &ListenedPage| p.entries.iter().map(|e| e.seq).collect::<Vec<_>>();
        let mut pick = ListenedPick {
            limit: 2,
            ..ListenedPick::default()
        };
        let mut seen = Vec::new();
        loop {
            let p = page(&log, &pick);
            seen.push(seqs(&p));
            match p.next {
                Some(n) => pick.after = n,
                None => break,
            }
        }
        assert_eq!(seen, [vec![1, 2], vec![3, 4], vec![5]]);
        // A last page that is just full has none after it.
        pick.after = 3;
        assert_eq!(page(&log, &pick).next, None);
        // (No limit below one entry.)
        pick.limit = 0;
        assert_eq!(page(&log, &pick).len(), 1);

        let all = ListenedPick::default();
        let of = |id: &str, user: &str| ListenedPick {
            id: Some(id.into()),
            user: Some(user.into()),
            ..all.clone()
        };
        assert_eq!(seqs(&page(&log, &of("a", ""))), [1, 3, 5]);
        assert_eq!(seqs(&page(&log, &of("", "Kim"))), [2, 4]);
        assert!(page(&log, &of("a", "Kim")).is_empty());
        let range = ListenedPick {
            from: 20,
            to: 40,
            ..all
        };
        assert_eq!(seqs(&page(&log, &range)), [2, 3, 4]);
    }
}
