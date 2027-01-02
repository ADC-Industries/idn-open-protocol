//! The devices IDN's programs have encrypted with ("trusted devices"): listed, and forgotten
//! when one of them was replaced.
//!
//! Options: `idn trusted-devices --help`.

use idn_open_protocol::secure::{trusted_files, trusted_names};
use std::path::{Path, PathBuf};

pub fn main() -> std::io::Result<()> {
    let mut args = idn_open_protocol::cli::Args::new(
        "usage: idn trusted-devices [forget [NAME]] [--dir STATE]\n\
         A program refuses a device in plain text once it has encrypted with one of that name.\n\
         Lists the names each program remembers. forget: all of them, or those of the device\n\
         NAME (one replaced, or set up anew); programs that run take it at once.\n\
         \x20 --dir STATE   the state folder of another account's programs (the IDN Node's,\n\
         \x20               for its routers); this account's when left out",
    );
    let (mut dir, mut words) = (None::<PathBuf>, Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dir" => dir = Some(args.value::<String>("--dir").into()),
            "-h" | "--help" => args.help(),
            s if !s.starts_with('-') => words.push(s.to_owned()),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    let dir = dir.unwrap_or_else(idn_common::paths::state_dir_or_temp);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => list(&dir),
        ["forget"] => forget(&dir, None),
        ["forget", name] => forget(&dir, Some(*name)),
        _ => args.fail("unexpected argument"),
    }
}

fn list(dir: &Path) -> std::io::Result<()> {
    let files = trusted_files(dir)?;
    if files.is_empty() {
        println!("no trusted devices in {}", dir.display());
    }
    for f in files {
        println!("{}", f.file_stem().unwrap_or_default().to_string_lossy());
        for name in trusted_names(&f)? {
            println!("  {}", name.escape_debug());
        }
    }
    Ok(())
}

/// Every device forgotten, or the one of this name, by every program of the folder.
fn forget(dir: &Path, name: Option<&str>) -> std::io::Result<()> {
    let mut gone = 0;
    for f in trusted_files(dir)? {
        let text = std::fs::read_to_string(&f)?;
        let is_it =
            |l: &str| name.is_none_or(|n| l.split_once(' ').is_some_and(|(_, theirs)| theirs == n));
        let without = |text: &str| -> String {
            text.lines()
                .filter(|l| !is_it(l))
                .map(|l| format!("{l}\n"))
                .collect()
        };
        let n = text.lines().filter(|l| is_it(l)).count();
        gone += n;
        if without(&text).is_empty() {
            std::fs::remove_file(&f)?;
        } else if n > 0 {
            // (Still its account's, run as root on another's folder: its programs read it.)
            idn_common::fsutil::rewrite_private(&f, |b| {
                without(&String::from_utf8_lossy(b)).into_bytes()
            })?;
        }
    }
    println!("{gone} forgotten in {}", dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::secure::StickyStore;

    /// One device forgotten by name in every program's file, then all of them.
    #[test]
    fn devices_are_forgotten_by_name_and_all() {
        let dir = idn_common::testing::TempDir::new("idn-trusted");
        for app in ["desk", "player"] {
            let s = StickyStore::of_program(&dir, app);
            s.remember("k", "PC (Cam 1)");
            s.remember("k", "PC (Cam 2)");
            s.flush();
        }
        forget(&dir, Some("PC (Cam 1)")).unwrap();
        let files = trusted_files(&dir).unwrap();
        assert_eq!(files.len(), 2);
        for f in &files {
            let names = trusted_names(f).unwrap();
            assert_eq!(names.into_iter().collect::<Vec<_>>(), ["PC (Cam 2)"]);
        }
        forget(&dir, None).unwrap();
        assert!(trusted_files(&dir).unwrap().is_empty());
    }
}
