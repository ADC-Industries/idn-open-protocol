//! Backup to cloud storage (idn-extensions.md §E.12.11, "Backup"): copies of folders (a
//! site's backups, the media library, recordings) kept in a cloud store, readable without
//! IDN (files under their real names). A folder and an S3 store are reached by IDN's own
//! code (no other program needed); Google Drive, an SMB share and any other rclone remote
//! through **rclone** ([`idn_rclone`]: the program, started again when it stops, so a hung
//! upload can't stop the program that uses it).
//!
//! - [`Runner`]: all of a program's cloud copy in one object, made by each program that
//!   has folders to copy (a machine's Node, the Site Manager): the copy following what the
//!   program wants, and one look, restore or check at a time. The program says its plan
//!   and its folders ([`Program`], [`Folder`]).
//! - [`Backup`]: the nightly copy of some folders to a destination
//!   ([`idn_rclone::Remote`]: Google Drive, an S3 store, an SMB share, a folder, any
//!   rclone remote), in the hours it may run, at the speed it may take, each machine's
//!   in folders of its own; files deleted or replaced here kept in the destination's
//!   dated `removed` folder for a number of days.
//! - [`Rules`], [`Parts`]: a plan's settings, with their defaults and ranges.
//! - [`Asked`]: a restore as it is asked for.
//! - [`Sealed`]: sign-ins kept encrypted with a key of this machine.
//! - [`Speed`]: a plan's speed shared by the copies sending for it on one machine
//!   (together within it; a change holds for transfers under way).
//! - [`verify`]: a restore rehearsal: the copies in a destination read back without
//!   restoring them (every file read whole, a library's copy against the index it
//!   carries), nothing written there.

pub mod asked;
pub mod backup;
pub mod folders;
pub mod gate;
pub mod machine;
mod own;
pub mod restore;
pub mod rules;
pub mod runner;
pub mod sealed;
pub mod speed;
pub mod verify;

pub use asked::{Act, Asked};
pub use backup::{Backup, Job, Plan};
pub use folders::{Folder, Part, Parts};
pub use rules::Rules;
pub use runner::{Program, Runner, Source, Timing, Wanted};
pub use sealed::Sealed;
pub use speed::Speed;

// (For this crate's own modules.)
use idn_rclone::{Rclone, Remote, rc};

/// The link item a Site Manager sends a machine its part of the site's backup with:
/// `{"plan": Plan's JSON (with the sign-in and the machine's folder) | null, "library":
/// bool, "recordings": bool, "settings": bool, "now"?: true}` (`null`: none; the kinds of
/// folder copied, [`Parts`]; `now`: copy now, with the plan it comes with), or `{"status":
/// true}`; answered with the machine's backup status and what it holds that a plan would
/// copy (`{"backup": Runner::status | null, "plan_error": why the plan it keeps can't be
/// used ("" it can, or it keeps none), "has": {"library", "recordings", "settings"}}`): the
/// plan goes only to a machine holding something it copies, `{"status": true}` while that
/// isn't known yet. With `"restore"` ([`Asked::to_json`]: `{"do": "look" | "start" |
/// "stop", "job", "mode"?, "as_of"?}`) the machine restores one of its jobs from the copy
/// ([`restore`]); a look or a start may carry the `"plan"` to sign in with, used for that
/// restore only and not kept; every answer says how that is going (`"restore":
/// {"running", "last"}`).
pub const LINK_CLOUD: &str = "idn.cloud";

/// What a library's copy leaves out (rclone's filter rules, from the library's folder):
/// its trash, uploads arriving (sent to it, or put in its uploads folder by a program on
/// its machine for an import: `idn_library::server::UPLOADS_DIR`), versions, rclone's own
/// files, the archive's work files, the play cache and this machine's key; anywhere, files still being written (a send from another
/// machine, a download, a preview copy being made: the endings the library doesn't list
/// as items).
pub const LIBRARY_EXCLUDE: &[&str] = &[
    "/.library/trash/**",
    "/.library/incoming/**",
    "/.library/uploads/**",
    "/.library/versions/**",
    "/.library/cloud/**",
    // (Made again when missing: the archive's work files and rclone's, and the coded
    // segments a browser plays a recording from.)
    "/.library/archive/**",
    "/.library/play-cache/**",
    "/.library/cloud.key",
    // (What a restore put aside of files the library has no item for.)
    "/.replaced/**",
    "*.part",
    "*.part.version",
    "*.tmp",
    "*.crdownload",
    "*.ytdl",
    // (A desk's hold on an open edit list of a recording: empty, and held while open.)
    "/Recordings/*/edit.*.lock",
    "/Recordings/*/edit.*.held",
    "/Recordings/*/edit.*.ask",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_librarys_copy_leaves_out_what_is_on_its_way() {
        let rule = |dir: &str| format!("/{}/{dir}/**", idn_library::META_DIR);
        for dir in [
            idn_library::server::UPLOADS_DIR,
            idn_library::index::TRASH_DIR,
            "incoming",
        ] {
            assert!(LIBRARY_EXCLUDE.contains(&rule(dir).as_str()), "{dir}");
        }
    }
}
