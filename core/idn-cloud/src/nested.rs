//! A copy whose place and source are one inside the other ([`check`]): never made.

use crate::Plan;
use idn_common::code::{Code, Refusal};
use idn_common::offlimits::followed;
use idn_rclone::Remote;
use std::path::{Path, PathBuf};

/// Whether the folder `source` may be copied by `plan`, as far as the two are apart: refused
/// when the plan's copies go into `source` (each copy would copy the ones before it), and when
/// `source` is in one of those copies (that copy's own run moves away what it doesn't know, and
/// would be copied again by this one). Compared as they really are, links followed; what isn't
/// there yet, as it is written. A place that isn't a folder here is apart from every source.
pub fn check(plan: &Plan, source: &Path) -> Result<(), Refusal> {
    let top = match &plan.location.remote {
        Remote::Folder { path, .. } => Path::new(path),
        // (One of rclone's own that is a folder of this machine.)
        Remote::Rclone { fs } => Path::new(fs),
        _ => return Ok(()),
    };
    if !top.is_absolute() || source.as_os_str().is_empty() {
        return Ok(());
    }
    // (Looking at a path on another computer connects to it.)
    let real = |p: &Path| -> PathBuf {
        match idn_common::fsutil::on_network(p) {
            true => p.to_owned(),
            false => followed(p),
        }
    };
    let folder = plan.folder.trim_matches('/');
    let copies = match folder.is_empty() {
        true => real(top),
        false => real(&top.join(folder)),
    };
    let source_is = real(source);
    if copies.starts_with(&source_is) {
        return Err(Code::Conflict.why(format!(
            "the copies would go to {}, which is in {}, the folder to copy: each copy would copy \
             the ones before it. Choose a storage location outside that folder",
            copies.display(),
            source.display()
        )));
    }
    // JOB/MACHINE/current/…, and `removed` beside it.
    let within: Vec<&str> = source_is
        .strip_prefix(&copies)
        .map(|rest| rest.iter().filter_map(|p| p.to_str()).collect())
        .unwrap_or_default();
    if let [_, machine, part, ..] = within.as_slice()
        && matches!(*part, "current" | "removed")
        // (With no folder of their own, others' folders are beside the copies.)
        && (!folder.is_empty() || *machine == plan.machine)
    {
        return Err(Code::Conflict.why(format!(
            "the folder to copy, {}, is in the copies in {}: it would be copied into itself, and \
             its files moved away as unknown there. Copy a folder outside the storage location",
            source.display(),
            copies.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::unlisted;
    use idn_common::testing::TempDir;

    /// To `IDN` (or `folder`) in the folder `path`, for the machine `box`.
    fn plan(path: &Path, folder: &str) -> Plan {
        let remote = Remote::Folder {
            path: path.to_string_lossy().into_owned(),
            mount: None,
            create: false,
        };
        Plan {
            location: unlisted(remote, ""),
            folder: folder.into(),
            machine: "box".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_place_in_its_source_and_a_source_in_its_copy_are_refused() {
        let d = TempDir::new("idn-cloud-nested");
        let media = d.join("disk/media");
        std::fs::create_dir_all(media.join("backup")).unwrap();
        let code = |p: &Plan, source: &Path| check(p, source).map_err(|e| e.code);
        // In the source, or the source itself; there already or not.
        assert_eq!(
            code(&plan(&media.join("backup"), "IDN"), &media),
            Err(Code::Conflict)
        );
        assert_eq!(
            code(&plan(&media.join("not/yet"), "IDN"), &media),
            Err(Code::Conflict)
        );
        assert_eq!(code(&plan(&media, "IDN"), &media), Err(Code::Conflict));
        // Beside it, on the same disk; a name that only begins alike.
        assert_eq!(code(&plan(&d.join("disk"), "IDN"), &media), Ok(()));
        assert_eq!(code(&plan(&d.join("disk"), ""), &media), Ok(()));
        assert_eq!(code(&plan(&d.join("disk/media 2"), "IDN"), &media), Ok(()));
        // The source in a copy.
        let disk = d.join("disk");
        let held = disk.join("IDN/library/other/current/Songs");
        assert_eq!(code(&plan(&disk, "IDN"), &held), Err(Code::Conflict));
        assert_eq!(code(&plan(&disk, "IDN"), &disk.join("IDN/own")), Ok(()));
        // (With no folder of the copies' own: only what is surely this machine's.)
        assert_eq!(code(&plan(&disk, ""), &disk.join("a/b/current")), Ok(()));
        let own = disk.join("library/box/current");
        assert_eq!(code(&plan(&disk, ""), &own), Err(Code::Conflict));
    }

    /// A link to the source, or in it, is where it leads.
    #[cfg(unix)]
    #[test]
    fn links_are_followed() {
        let d = TempDir::new("idn-cloud-nested-link");
        let media = d.join("media");
        std::fs::create_dir_all(media.join("backup")).unwrap();
        std::os::unix::fs::symlink(media.join("backup"), d.join("nas")).unwrap();
        let refused = check(&plan(&d.join("nas"), "IDN"), &media).unwrap_err();
        assert!(refused.text.contains("outside that folder"), "{refused}");
    }
}
