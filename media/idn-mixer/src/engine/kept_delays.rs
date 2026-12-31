//! What the desk has learned of the ways its network sources' sound takes, kept over a
//! restart ([`DELAYS_FILE`]): a source heard again begins with the delay it needed, and
//! does not click its way up to it once more.
//!
//! The list is kept by the desk's saving and watching thread: looked at once a minute, and
//! written when it says something new; and at the desk's end. A file that can't be read is
//! not written over, is a problem as the desk's other files are, and is taken in once it
//! can be read. Its form and its bounds: [`idn_audio::kept_delays`].

use super::*;
use idn_audio::kept_delays::{KeepSettings, KeptDelay, changed, merged, parse, to_bytes};

/// How often what was learned is looked at, to be kept.
const EVERY: Duration = Duration::from_secs(60);

/// What the desk remembers of its network sources.
pub(super) struct KeptDelays {
    /// Its writers take turns here (the watching thread and the stop hook).
    turn: Mutex<()>,
    lists: Mutex<Lists>,
}

struct Lists {
    /// All that is remembered now.
    all: Vec<KeptDelay>,
    /// As the file has it.
    written: Vec<KeptDelay>,
    /// When it is looked at next (`None`: not looked at yet).
    next: Option<Instant>,
}

/// How much is remembered, by the desk's settings.
fn bounds(s: &Settings) -> KeepSettings {
    KeepSettings {
        days: s.net_kept_days,
        ..Default::default()
    }
}

/// What `dir` has ([`load_state`]).
pub(super) fn load(dir: Option<&std::path::Path>) -> Result<Vec<KeptDelay>, String> {
    load_state(dir, DELAYS_FILE, parse)
}

impl KeptDelays {
    /// As the desk starts, with what its file holds.
    pub(super) fn new(file: Vec<KeptDelay>, s: &Settings) -> KeptDelays {
        let all = merged(
            file.clone(),
            Vec::new(),
            &bounds(s),
            idn_common::epoch::secs(),
        );
        KeptDelays {
            turn: Mutex::default(),
            lists: Mutex::new(Lists {
                all,
                written: file,
                next: None,
            }),
        }
    }

    /// All that is remembered now.
    pub(super) fn all(&self) -> Vec<KeptDelay> {
        self.lists.lock_ok().all.clone()
    }

    /// The file, read only now: what this desk has learned itself goes before it.
    pub(super) fn take_in(&self, file: Vec<KeptDelay>, s: &Settings) {
        let mut l = self.lists.lock_ok();
        let mine = std::mem::take(&mut l.all);
        l.all = merged(file.clone(), mine, &bounds(s), idn_common::epoch::secs());
        l.written = file;
    }

    /// Whether it is time to look again; then the next time is set.
    fn due(&self) -> bool {
        let now = Instant::now();
        let mut l = self.lists.lock_ok();
        let due = l.next.is_some_and(|t| now >= t);
        if due || l.next.is_none() {
            l.next = Some(now + EVERY);
        }
        due
    }
}

/// Keeps what the desk has learned, once a minute; `at_end`: now, and for the least change.
/// Not on the clock's thread.
pub(super) fn keep(sh: &Shared, at_end: bool) {
    let cards = &sh.card_engine;
    let kept = &sh.kept_delays;
    if !at_end && !kept.due() {
        return;
    }
    let _turn = kept.turn.lock_ok();
    let dir = sh.cfg.state_dir.as_deref();
    // (First: a file that can be read only now is taken in here.)
    let dir = dir.filter(|_| !not_to_save(sh, DELAYS_FILE));
    let now = idn_common::epoch::secs();
    let learned = cards.learned(now);
    let s = sh.said.settings();
    let (all, news) = {
        let mut l = kept.lists.lock_ok();
        let old = std::mem::take(&mut l.all);
        l.all = merged(old, learned, &bounds(&s), now);
        let news = changed(&l.written, &l.all) || (at_end && l.written != l.all);
        (l.all.clone(), news)
    };
    // (For a source that goes and comes back while the desk runs.)
    cards.set_kept(all.clone());
    let Some(dir) = dir else {
        return;
    };
    if !news {
        // (Back to what the file holds since a save that failed.)
        note_saved(sh, DELAYS_FILE, Ok(()));
        return;
    }
    let done = state_files::write(sh, dir, DELAYS_FILE, &to_bytes(&all));
    if done.is_ok() {
        kept.lists.lock_ok().written = all;
    }
    note_saved(sh, DELAYS_FILE, done);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delay(source: &str, late_ms: i64, heard_s: u64) -> KeptDelay {
        KeptDelay {
            source: source.into(),
            late_ns: late_ms * 1_000_000,
            seen_s: heard_s - 60,
            heard_s,
        }
    }

    /// A source not heard for longer than the desk's setting is let go of as the desk
    /// starts, and with 0 days every one is.
    #[test]
    fn the_desks_setting_says_how_long_a_source_is_remembered() {
        let now = idn_common::epoch::secs();
        let file = vec![delay("A", 9, now - 3 * 86_400), delay("B", 9, now - 3_600)];
        let names = |days: u32| -> Vec<String> {
            let mut s = Settings::new(2);
            s.net_kept_days = days;
            let kept = KeptDelays::new(file.clone(), &s);
            kept.all().into_iter().map(|k| k.source).collect()
        };
        assert_eq!(names(Settings::new(2).net_kept_days), ["A", "B"]);
        assert_eq!(names(2), ["B"]);
        assert!(names(0).is_empty());
    }

    /// A file that can be read only while the desk runs is taken in beside what the desk
    /// has learned meanwhile, which goes before it.
    #[test]
    fn a_file_read_late_goes_behind_what_was_learned() {
        let now = idn_common::epoch::secs();
        let s = Settings::new(2);
        let kept = KeptDelays::new(vec![delay("A", 4, now)], &s);
        kept.take_in(vec![delay("A", 30, now), delay("B", 9, now)], &s);
        assert_eq!(kept.all(), [delay("A", 4, now), delay("B", 9, now)]);
    }

    /// It is looked at a minute after the first look, not at it.
    #[test]
    fn it_is_looked_at_once_a_minute() {
        let kept = KeptDelays::new(Vec::new(), &Settings::new(2));
        assert!(!kept.due());
        assert!(!kept.due());
        kept.lists.lock_ok().next = Some(Instant::now());
        assert!(kept.due());
        assert!(!kept.due());
    }

    /// A damaged file is nothing remembered and is set aside; one that can't be read is an
    /// error, and is left where it is.
    #[test]
    fn a_damaged_file_is_nothing_remembered() {
        let dir = idn_common::testing::TempDir::new("mixer-delays");
        assert_eq!(load(None), Ok(Vec::new()));
        assert_eq!(load(Some(dir.path())), Ok(Vec::new()), "none yet");
        let file = dir.join(DELAYS_FILE);
        let list = vec![delay("A", 4, 1_000)];
        std::fs::write(&file, to_bytes(&list)).unwrap();
        assert_eq!(load(Some(dir.path())), Ok(list));
        std::fs::write(&file, "{\"version\": 1, \"sour").unwrap();
        assert_eq!(load(Some(dir.path())), Ok(Vec::new()));
        assert!(!file.exists(), "set aside");
        std::fs::create_dir(&file).unwrap();
        assert!(load(Some(dir.path())).is_err());
        assert!(file.is_dir());
    }
}
