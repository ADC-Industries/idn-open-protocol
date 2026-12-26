//! Whose program names a path the Node is to read or write by ([`Asker`]): the Node works
//! with its own account's rights, which are more than another account's when it runs as the
//! system's service.

use idn_common::fsutil::on_network;
use idn_common::offlimits::followed;
use idn_open_protocol::diag::Owner;
use std::path::Path;

/// The account a request comes from, as far as the paths it names go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asker {
    /// The Node's own account (a Node in an application: that application's user), or root /
    /// an elevated administrator: it could do itself what it asks.
    Own,
    /// Another account (`None`: which one isn't known): only what is its own.
    Other(Option<Owner>),
}

impl Asker {
    /// The asker whose program connected as `owner`, `own`: known to be the Node's own
    /// account, or an administrator.
    pub(crate) fn of(own: bool, owner: Option<Owner>) -> Asker {
        if own { Asker::Own } else { Asker::Other(owner) }
    }

    /// Whether it may name the folder `p`: another account only one that is its own, or
    /// whose nearest folder there is (links followed); never one on another computer, which
    /// the Node would sign in to with the machine's account.
    pub fn may_name(&self, p: &Path) -> bool {
        let owner = match self {
            Asker::Own => return true,
            Asker::Other(None) => return false,
            Asker::Other(Some(o)) => o,
        };
        if on_network(p) {
            return false;
        }
        let real = followed(p);
        let there = real.ancestors().find(|d| d.symlink_metadata().is_ok());
        there.is_some_and(|d| owns(d, owner))
    }
}

/// Whether the folder `d` (no link) is `owner`'s.
#[cfg(unix)]
fn owns(d: &Path, owner: &Owner) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Owner::Uid(uid) = owner else { return false };
    d.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == *uid)
}

/// Whether the folder `d` (no link) is `owner`'s.
#[cfg(windows)]
fn owns(d: &Path, owner: &Owner) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    /// `READ_CONTROL` and `FILE_READ_ATTRIBUTES`: whose it is, and what.
    const LOOK: u32 = 0x0002_0000 | 0x0080;
    /// `FILE_FLAG_BACKUP_SEMANTICS` (a folder is opened with it only) and
    /// `FILE_FLAG_OPEN_REPARSE_POINT` (a link itself, not what it leads to).
    const FOLDER: u32 = 0x0200_0000 | 0x0020_0000;
    let mut o = std::fs::OpenOptions::new();
    o.access_mode(LOOK).custom_flags(FOLDER);
    o.open(d).is_ok_and(|f| {
        f.metadata()
            .is_ok_and(|m| m.is_dir() && idn_open_protocol::diag::owned_by(&f, &m, owner))
    })
}

#[cfg(not(any(unix, windows)))]
fn owns(_: &Path, _: &Owner) -> bool {
    false
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    /// The account whose folders the tests make, as another than the Node's.
    pub(crate) fn this_account(at: &Path) -> Asker {
        Asker::Other(Some(Owner::Uid(at.metadata().unwrap().uid())))
    }

    #[test]
    fn another_account_names_only_folders_of_its_own() {
        let d = idn_common::testing::TempDir::new("idn-node-asker");
        let mine = this_account(d.path());
        assert!(mine.may_name(d.path()) && mine.may_name(&d.join("not/yet")));
        // Not another's, also through a link of its own.
        let nobody = Asker::Other(Some(Owner::Uid(u32::MAX - 7)));
        std::os::unix::fs::symlink("/", d.join("top")).unwrap();
        assert!(!nobody.may_name(d.path()));
        if d.path().metadata().unwrap().uid() != 0 {
            assert!(!mine.may_name(Path::new("/etc")));
            assert!(!mine.may_name(&d.join("top")));
        }
        // An account that isn't known: none. The Node's own, or an administrator: any.
        assert!(!Asker::Other(None).may_name(d.path()));
        assert!(Asker::Own.may_name(Path::new("/etc")));
    }
}
