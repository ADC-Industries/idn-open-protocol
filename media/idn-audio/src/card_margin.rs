//! What a receiver's delay holds on top of its path's need, measured on this machine.
//!
//! How evenly a sound card's calls come differs from machine to machine and from card to
//! card. A receiver measures it while it plays (`crate::timed_recv`): the lateness its
//! card's calls reached in two seconds apart. That figure is kept for each card, for its
//! last few runs, in a small file of its own in the state folder
//! (`audio/cards/NAME.txt`, a figure in nanoseconds a line, oldest first).
//!
//! The rule ([`margin_ns`]): a run starts with **the worst figure of the last runs**, at
//! least a small fixed room and at most a limit. A card nothing is known of starts with a
//! fixed value. The margin then stays as it is until the card is opened again: what is
//! learned in a run moves nobody's delay in that run.

use idn_common::fsutil;
use std::path::{Path, PathBuf};

/// How the margin is taken from what was measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarginSettings {
    /// For a card nothing is known of, in nanoseconds.
    pub first_ns: i64,
    /// Never less than this, in nanoseconds: a card whose calls came evenly so far may
    /// still be late once.
    pub least_ns: i64,
    /// Never more than this, in nanoseconds: a machine that stood still now and then does
    /// not get a long delay for it.
    pub most_ns: i64,
    /// How many runs are looked at, the newest.
    pub runs: usize,
}

impl Default for MarginSettings {
    fn default() -> Self {
        Self {
            first_ns: 3_000_000,
            least_ns: 1_000_000,
            most_ns: 10_000_000,
            runs: 8,
        }
    }
}

/// The margin for a card whose calls were late by `runs` (each run's figure in
/// nanoseconds, oldest first): see the module's text.
pub fn margin_ns(runs: &[i64], settings: &MarginSettings) -> i64 {
    let newest = &runs[runs.len().saturating_sub(settings.runs)..];
    newest
        .iter()
        .max()
        .map_or(settings.first_ns, |worst| (*worst).max(settings.least_ns))
        .min(settings.most_ns)
        .max(0)
}

/// A figure is written again only when it has grown by more than this, in nanoseconds.
const STEP_NS: i64 = 50_000;
/// The largest file that is read.
const MOST_BYTES: u64 = 64 * 1024;

/// What is kept of one card. Reads and writes a file: not for a sound thread.
#[derive(Debug)]
pub struct CardHistory {
    /// `None`: nothing is kept (a card whose name makes no file name).
    file: Option<PathBuf>,
    settings: MarginSettings,
    /// The runs before this one, and this one's figure.
    before: Vec<i64>,
    own: Option<i64>,
}

impl CardHistory {
    /// What is known of the card `name` on this machine.
    pub fn open(name: &str, settings: MarginSettings) -> Self {
        let file = fsutil::to_safe_name(name, 120).map(|name| {
            idn_common::paths::program_dir("audio")
                .join("cards")
                .join(format!("{name}.txt"))
        });
        Self::at(file, settings)
    }

    fn at(file: Option<PathBuf>, settings: MarginSettings) -> Self {
        // (No file yet, or one that cannot be read: nothing is known, and the next figure
        // is written in its place. It holds nothing that cannot be measured again.)
        let before = file.as_deref().and_then(read).unwrap_or_default();
        Self {
            file,
            settings,
            before,
            own: None,
        }
    }

    /// The margin for the card's next start, this run's figure counted too.
    pub fn margin_ns(&self) -> i64 {
        margin_ns(&self.runs(), &self.settings)
    }

    /// This run's figure so far, in nanoseconds: kept when it is this run's first or its
    /// worst.
    pub fn note(&mut self, late_ns: i64) -> std::io::Result<()> {
        if self.own.is_some_and(|own| late_ns <= own + STEP_NS) {
            return Ok(());
        }
        self.own = Some(late_ns.max(0));
        let Some(file) = &self.file else {
            return Ok(());
        };
        let lines: String = self.runs().iter().map(|ns| format!("{ns}\n")).collect();
        fsutil::write(file, lines)
    }

    /// The runs that count, oldest first.
    fn runs(&self) -> Vec<i64> {
        let mut runs = self.before.clone();
        runs.extend(self.own);
        let old = runs.len().saturating_sub(self.settings.runs.max(1));
        runs.drain(..old);
        runs
    }
}

/// The figures in a file. What is no figure is passed over.
fn read(file: &Path) -> Option<Vec<i64>> {
    let bytes = fsutil::read_capped(file, MOST_BYTES).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(
        text.lines()
            .filter_map(|line| line.trim().parse::<i64>().ok())
            .filter(|ns| *ns >= 0)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    /// The margin is the worst of the last runs, held between the least and the most; a
    /// card nothing is known of gets the fixed value, and a bad run is forgotten once
    /// enough others followed it.
    #[test]
    fn the_margin_is_the_worst_of_the_last_runs() {
        let s = MarginSettings::default();
        assert_eq!(margin_ns(&[], &s), 3 * MS);
        assert_eq!(margin_ns(&[2 * MS, 5 * MS, 4 * MS], &s), 5 * MS);
        assert_eq!(margin_ns(&[10_000], &s), MS, "never less than the least");
        assert_eq!(
            margin_ns(&[80 * MS], &s),
            10 * MS,
            "never more than the most"
        );
        let mut runs = vec![9 * MS];
        runs.extend([2 * MS; 7]);
        assert_eq!(margin_ns(&runs, &s), 9 * MS, "the eighth last still counts");
        runs.push(2 * MS);
        assert_eq!(margin_ns(&runs, &s), 2 * MS, "the ninth last does not");
        let low = MarginSettings { most_ns: 0, ..s };
        assert_eq!(margin_ns(&[5 * MS], &low), 0, "no margin allowed");
        assert_eq!(margin_ns(&[], &low), 0, "for a card not known either");
    }

    /// What one run measured is there for the next; within a run only its worst is kept;
    /// the file never holds more than the runs that count.
    #[test]
    fn a_run_is_kept_for_the_next() {
        let dir = idn_common::testing::TempDir::new("card-margin");
        let file = dir.join("cards/Speakers.txt");
        let open = || CardHistory::at(Some(file.clone()), MarginSettings::default());
        let mut first = open();
        assert_eq!(first.margin_ns(), 3 * MS);
        first.note(4 * MS).unwrap();
        first.note(6 * MS).unwrap();
        first.note(2 * MS).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "6000000\n");
        for _ in 0..8 {
            let mut next = open();
            next.note(2 * MS).unwrap();
            assert!(open().before.len() <= 8);
        }
        assert_eq!(open().margin_ns(), 2 * MS, "the first run is forgotten");
        // A damaged file says what it still can.
        std::fs::write(&file, "x\n5000000\n-4\n").unwrap();
        assert_eq!(open().margin_ns(), 5 * MS);
    }
}
