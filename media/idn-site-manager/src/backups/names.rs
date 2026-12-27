//! The backups' files: their names, the order they were made in, and which go when there are more
//! than are kept.

use super::*;
use idn_cloud::site_names::{PREFIX, SUFFIX, own_made, stamp_secs};

/// How far ahead of now a backup's time may be for the next to be named after it
/// ([`far_ahead`]), in seconds: the clocks changed, or another time zone (the furthest two
/// are 26 hours apart).
const AHEAD_MOST_S: i64 = 26 * 3600;

/// The backup files in `folder`, oldest first: (name, size, modified seconds).
pub(super) fn files_in(folder: &Path) -> Vec<(String, u64, u64)> {
    let mut l: Vec<(String, u64, u64)> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with(PREFIX) && name.ends_with(SUFFIX)) {
                return None;
            }
            let m = e.metadata().ok()?;
            let at = m
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some((name, m.len(), at))
        })
        .collect();
    l.sort_by(|a, b| (a.2, &a.0).cmp(&(b.2, &b.0)));
    l
}

/// How a backup of the site `site` made on `host` starts: the site's id last, so that its
/// backups are known by it whatever the host is called ([`own_made`]).
pub(super) fn own_prefix(host: &str, site: &str) -> String {
    format!("{PREFIX}{host}-{site}-")
}

/// Now, as a backup's name has it: `YYYYMMDD-HHMMSS`, local time.
pub(super) fn stamp_now() -> String {
    idn_open_protocol::localtime::now().file_stamp()
}

/// Whether a backup that says it was made at `made` is further ahead of `now` than local
/// time can go back ([`AHEAD_MOST_S`]): the machine's clock was wrong then, or is now. Such a
/// one counts as older than every other. (It counted as the newest: it was never removed, and
/// each later backup was named after it.)
fn far_ahead(made: &str, now: &str) -> bool {
    stamp_secs(made) - stamp_secs(now) > AHEAD_MOST_S
}

/// The file name in `folder` of a new backup of the site `site`, begun with `own`
/// ([`own_prefix`]) and made at `now` ([`stamp_now`]): always the last of the site's there, as
/// [`prune`] and [`to_place`] order them. After one of the same second, or of a later one (local time went back:
/// the clocks changed, another time zone), it has that one's time and the next counter:
/// `…-2.idnsite`, `…-3.idnsite`. (Named by its own time it counted as older than that one:
/// it was removed at once, or never sent.) Backups are made one at a time: nothing takes the
/// name between this look and its rename.
pub(super) fn new_name(folder: &Path, site: &str, own: &str, now: &str) -> String {
    let there = files_in(folder);
    let last = there
        .iter()
        .filter_map(|(n, _, _)| own_made(n, site))
        .filter(|(made, _)| !far_ahead(made, now))
        .max();
    match last {
        Some((made, n)) if made >= now => format!("{own}{made}-{}{SUFFIX}", n.saturating_add(1)),
        _ => format!("{own}{now}{SUFFIX}"),
    }
}

/// Removes the oldest of the backups of the site `site` in `folder` beyond `keep` (by when
/// they were made, then the counter of those of one second; one [`far_ahead`] of `now` before
/// the others); no other file is touched.
pub(super) fn prune(folder: &Path, site: &str, keep: usize, now: &str) {
    // (By the time in the name, as in a place: a file's own time may be a copy's.)
    let mut l: Vec<(bool, String, u32, String)> = files_in(folder)
        .into_iter()
        .filter_map(|(name, _, _)| {
            let (made, n) = own_made(&name, site)?;
            Some((!far_ahead(made, now), made.to_owned(), n, name))
        })
        .collect();
    l.sort();
    for (_, _, _, old) in l.iter().take(l.len().saturating_sub(keep)) {
        let _ = std::fs::remove_file(folder.join(old));
    }
}

/// What is to be done for the place to hold the newest `keep` of the site `site`'s backups,
/// of those `here` and those `there` (names), ordered at `now` as [`prune`] does: the ones to
/// send, oldest first, and the ones there to remove.
pub(super) fn to_place(
    here: &[String],
    there: &[String],
    site: &str,
    keep: usize,
    now: &str,
) -> (Vec<String>, Vec<String>) {
    let mut all: Vec<(bool, &str, u32, &String)> = here
        .iter()
        .chain(there.iter().filter(|n| !here.contains(n)))
        .filter_map(|n| own_made(n, site).map(|(at, c)| (!far_ahead(at, now), at, c, n)))
        .collect();
    all.sort();
    let kept = all.split_off(all.len().saturating_sub(keep));
    let names = |l: Vec<(bool, &str, u32, &String)>, want: bool| -> Vec<String> {
        l.into_iter()
            .filter(|(_, _, _, n)| there.contains(n) == want)
            .map(|(_, _, _, n)| n.clone())
            .collect()
    };
    (names(kept, false), names(all, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Oldest first by when they were made, the name only breaking a tie: named against
    /// their age here (the test passed on name order alone).
    #[test]
    fn only_backup_files_are_listed_oldest_first() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups");
        let aged = |name: &str, data: &[u8], secs_ago: u64| {
            let p = d.join(name);
            std::fs::write(&p, data).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
            f.set_modified(at).unwrap();
        };
        aged("site-backup-a-20261102-000000.idnsite", b"1", 120);
        aged("site-backup-a-20261101-000000.idnsite", b"22", 60);
        std::fs::write(d.join("notes.txt"), b"x").unwrap();
        let l = files_in(&d);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].0, "site-backup-a-20261102-000000.idnsite");
        assert_eq!(l[1].1, 2);
    }

    /// The place holds the newest of those here and there; another's are left alone.
    #[test]
    fn the_location_is_brought_up_to_date() {
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let n = |day: u32| format!("{own}2026110{day}-000000{SUFFIX}");
        let second = format!("{own}20261103-000000-2{SUFFIX}");
        let other = "site-backup-a-fedcba9876543210-20261101-000000.idnsite".to_owned();
        let here = [n(2), n(3), second.clone(), other.clone()];
        let there = [n(1), n(2), other];
        let now = "20261104-000000";
        assert_eq!(
            to_place(&here, &there, site, 3, now),
            (vec![n(3), second.clone()], vec![n(1)])
        );
        // One here so old that it wouldn't stay isn't sent.
        assert_eq!(
            to_place(&[n(1), n(3)], &[n(2)], site, 2, now),
            (vec![n(3)], vec![])
        );
        assert_eq!(to_place(&[], &[n(1)], site, 2, now), (vec![], vec![]));
        // Those made under another host name are of the same series: they age out.
        let old = |day: u32| {
            format!(
                "{}2026110{day}-000000{SUFFIX}",
                own_prefix("4f1c-box", site)
            )
        };
        assert_eq!(
            to_place(&[n(3), n(4)], &[old(1), old(2), n(3)], site, 2, now),
            (vec![n(4)], vec![old(1), old(2)])
        );
        assert_eq!(
            to_place(&[n(3)], &[old(1), old(2)], site, 2, now),
            (vec![n(3)], vec![old(1)])
        );
    }

    /// A shared folder: only this site's own backups are pruned, from whichever host, never
    /// another site's, a hand-made download or anything else.
    #[test]
    fn pruning_takes_only_our_own_backups() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-prune");
        let site = "0123456789abcdef";
        let others = [
            "site-backup-a-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-0123456789abcdef-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-a-0123456789abcdef-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-0123456789abcdef-20261101-000000.idnsite",
            "site-backup-a-20261101-000000.idnsite",
            "site-backup-a-20261101.idnsite",
            "site-backup-a-0123456789abcdef-20261101-000000x.idnsite",
        ];
        for n in others {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let own = |day: u32| {
            let host = ["a", "a-b", "b", "0123456789abcdef"][day as usize - 1];
            format!("{}2026110{day}-000000{SUFFIX}", own_prefix(host, site))
        };
        for day in 1..=4 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(d.join(own(day)), b"1").unwrap();
        }
        prune(&d, site, 2, "20261104-000000");
        for n in others {
            assert!(d.join(n).exists(), "{n} kept");
        }
        let mut ours: Vec<String> = files_in(&d)
            .into_iter()
            .map(|(n, _, _)| n)
            .filter(|n| own_made(n, site).is_some())
            .collect();
        ours.sort();
        let mut kept = vec![own(3), own(4)];
        kept.sort();
        assert_eq!(ours, kept);
    }

    /// Two backups within one second get two names (the second's with a counter), both
    /// ours, the second pruned last; the usual name is unchanged.
    #[test]
    fn two_backups_in_one_second_get_two_names() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-same-second");
        std::fs::create_dir_all(&*d).unwrap();
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let now = "20261212-101010";
        let stamp = format!("{own}{now}");
        let first = new_name(&d, site, &own, now);
        assert_eq!(first, format!("{stamp}{SUFFIX}"), "the usual name");
        std::fs::write(d.join(&first), b"1").unwrap();
        let second = new_name(&d, site, &own, now);
        assert_eq!(second, format!("{stamp}-2{SUFFIX}"));
        std::fs::write(d.join(&second), b"2").unwrap();
        assert_eq!(new_name(&d, site, &own, now), format!("{stamp}-3{SUFFIX}"));
        assert_eq!(own_made(&first, site), Some(("20261212-101010", 1)));
        assert_eq!(own_made(&second, site), Some(("20261212-101010", 2)));
        assert_eq!(
            own_made(&format!("{stamp}-{SUFFIX}"), site),
            None,
            "no counter after the dash"
        );
        // Made in the same second: the first goes first.
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        for n in [&first, &second] {
            let f = std::fs::File::options()
                .write(true)
                .open(d.join(n))
                .unwrap();
            f.set_modified(at).unwrap();
        }
        prune(&d, site, 1, now);
        assert!(!d.join(&first).exists() && d.join(&second).exists());
    }

    /// Local time went back: the new backup is still the last by name, so it is the one kept
    /// here and sent; a counter that was pruned isn't used again.
    #[test]
    fn a_backup_made_after_local_time_went_back_is_the_newest() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-time-back");
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let ahead = format!("{}20261101-015000-3{SUFFIX}", own_prefix("b", site));
        std::fs::write(d.join(&ahead), b"1").unwrap();
        let new = new_name(&d, site, &own, "20261101-011000");
        assert_eq!(new, format!("{own}20261101-015000-4{SUFFIX}"));
        std::fs::write(d.join(&new), b"2").unwrap();
        prune(&d, site, 1, "20261101-011000");
        assert!(d.join(&new).exists() && !d.join(&ahead).exists());
        assert_eq!(
            to_place(
                std::slice::from_ref(&new),
                std::slice::from_ref(&ahead),
                site,
                1,
                "20261101-011000"
            ),
            (vec![new.clone()], vec![ahead])
        );
        // Past that time: its own again.
        assert_eq!(
            new_name(&d, site, &own, "20261101-015001"),
            format!("{own}20261101-015001{SUFFIX}")
        );
    }

    /// A backup made while the clock was far ahead gives the later ones neither its time nor
    /// its place: they are named by their own, sent, and it is the first to go.
    #[test]
    fn a_backup_from_a_clock_far_ahead_is_the_first_to_go() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-far-ahead");
        std::fs::create_dir_all(&*d).unwrap();
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let ahead = format!("{own}20360101-000000{SUFFIX}");
        std::fs::write(d.join(&ahead), b"1").unwrap();
        let mut made = Vec::new();
        for now in ["20261230-235900", "20261231-235900"] {
            let new = new_name(&d, site, &own, now);
            assert_eq!(new, format!("{own}{now}{SUFFIX}"));
            std::fs::write(d.join(&new), b"2").unwrap();
            prune(&d, site, 2, now);
            assert!(d.join(&new).exists(), "the one just made stays");
            made.push(new);
        }
        assert!(!d.join(&ahead).exists(), "gone first");
        assert_eq!(
            to_place(
                &made,
                std::slice::from_ref(&ahead),
                site,
                2,
                "20261231-235900"
            ),
            (made.clone(), vec![ahead])
        );
        assert!(!far_ahead("20270101-015900", "20261231-235900"));
        assert!(far_ahead("20270102-020000", "20261231-235900"));
    }
}
