//! Names that differ only in their letters' case, in a place that takes them for one
//! ([`idn_rclone::Place::ignores_case`]): which of them a copy holds ([`clashes`]), how the
//! folders are named there ([`Folders`]), and which are to be named anew ([`renames`]).

use idn_rclone::path::join;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The folders `path` is in, the top one first.
fn folders_of(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(n, _)| &path[..n])
}

/// Those of `paths` (in byte order) a copy leaves out, as another one before them differs
/// from them only in its letters' case. Two folders whose names differ so are never made one:
/// all of the second is left out. Of each path left out: the part of it that clashes (a
/// folder of its, or all of it), and what it clashes with.
pub(crate) fn clashes<'a>(
    paths: impl Iterator<Item = &'a str>,
) -> HashMap<&'a str, (&'a str, &'a str)> {
    let mut first: HashMap<String, &'a str> = HashMap::new();
    let mut out = HashMap::new();
    for path in paths {
        for part in folders_of(path).chain([path]) {
            let had = *first.entry(part.to_lowercase()).or_insert(part);
            if had != part {
                out.insert(path, (part, had));
                break;
            }
        }
    }
    out
}

/// What [`clashes`] found, to be told: each file or folder (ending in `/`) once, with what it
/// clashes with, sorted.
pub(super) fn told(clashes: &HashMap<&str, (&str, &str)>) -> Vec<(String, String)> {
    let each = clashes.iter().map(|(path, (part, had))| {
        let end = if part.len() < path.len() { "/" } else { "" };
        (format!("{part}{end}"), format!("{had}{end}"))
    });
    each.collect::<BTreeSet<_>>().into_iter().collect()
}

/// The folders of a copy as they are named there, by their paths in small letters.
#[derive(Default)]
pub(super) struct Folders(HashMap<String, String>);

impl Folders {
    /// Those the files `paths` are in.
    pub(super) fn of<'a>(paths: impl Iterator<Item = &'a String>) -> Folders {
        let mut out = HashMap::new();
        for dir in paths.flat_map(|p| folders_of(p)) {
            out.entry(dir.to_lowercase())
                .or_insert_with(|| dir.to_owned());
        }
        Folders(out)
    }

    /// `path` in its folders as they are named there: where a file sent to it comes to lie.
    pub(super) fn placed(&self, path: &str) -> String {
        let mut parts = path.split('/').peekable();
        let mut out = String::new();
        while let Some(part) = parts.next() {
            out = join(&out, part);
            if parts.peek().is_some()
                && let Some(there) = self.0.get(&out.to_lowercase())
            {
                out.clone_from(there);
            }
        }
        out
    }
}

/// The folders of `there`, a file's path in the copy, that aren't named as in `wanted`, the
/// path it is to have (another only in its letters' case): each put into `out` by its path
/// there, with that path under its new name. To be named anew the deepest first, so that
/// each is still where it says.
pub(super) fn renames(there: &str, wanted: &str, out: &mut BTreeMap<String, String>) {
    if there == wanted {
        return;
    }
    for (old, new) in folders_of(there).zip(folders_of(wanted)) {
        let name = &new[super::folder_of(new).len()..];
        let dir = super::folder_of(old);
        if &old[dir.len()..] != name && !out.contains_key(old) {
            out.insert(old.to_owned(), format!("{dir}{name}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_of_two_names_that_differ_in_case_is_copied() {
        let paths = [
            "A.txt",
            "Songs/B/1",
            "Songs/a",
            "Songs/b/2",
            "a.txt",
            "b.txt",
            "songs/a",
            "songs/c",
        ];
        let found = clashes(paths.into_iter());
        assert_eq!(found.len(), 4);
        assert_eq!(found["a.txt"], ("a.txt", "A.txt"));
        assert_eq!(found["Songs/b/2"], ("Songs/b", "Songs/B"));
        assert_eq!(found["songs/c"], ("songs", "Songs"));
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            told(&found),
            [
                pair("Songs/b/", "Songs/B/"),
                pair("a.txt", "A.txt"),
                pair("songs/", "Songs/")
            ]
        );
    }

    #[test]
    fn folders_are_named_as_they_are_there_until_named_anew() {
        let there = ["Songs/Live/a".to_owned(), "b".to_owned()];
        let folders = Folders::of(there.iter());
        assert_eq!(folders.placed("songs/live/New/C"), "Songs/Live/New/C");
        assert_eq!(folders.placed("SONGS"), "SONGS", "a file");
        let mut out = BTreeMap::new();
        renames("Songs/Live/a", "songs/live/a", &mut out);
        renames("Songs/Live/b", "songs/live/b", &mut out);
        renames("Songs/x", "songs/x", &mut out);
        let deepest_first: Vec<_> = out.into_iter().rev().collect();
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            deepest_first,
            [pair("Songs/Live", "Songs/live"), pair("Songs", "songs")]
        );
    }
}
