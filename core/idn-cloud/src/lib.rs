//! Backup to cloud storage (idn-extensions.md §E.12.11, "Backup"): copies of folders (a
//! site's backups, the media library, recordings) kept in a cloud store, readable without
//! IDN (files under their real names). Where they go is a storage location
//! ([`idn_storage`]): a folder and an S3 store are reached by IDN's own code (no other program
//! needed), the other kinds through rclone.
//!
//! - [`Runner`]: all of a program's cloud copy in one object, made by each program that
//!   has folders to copy (a machine's Node, the Site Manager): the copy following what the
//!   program wants, and one look, restore or check at a time. The program says its plan
//!   and its folders ([`Program`], [`Folder`]).
//! - [`Backup`]: the nightly copy of some folders to a storage location, in the hours it may
//!   run, at the location's speed, each machine's in folders of its own; files deleted or
//!   replaced here kept in dated `removed` folders there for a number of days.
//! - [`Rules`], [`Parts`]: a plan's settings, with their defaults and ranges.
//! - [`Asked`]: a restore as it is asked for.
//! - [`nested`]: a place and a source one inside the other, refused.
//! - [`sources`]: the copies a place holds, listed for a machine that has nothing yet, and a
//!   site's newest backup brought out of it.
//! - [`verify`]: a restore rehearsal: the copies in a location read back without
//!   restoring them (every file read whole, a library's copy against the index it
//!   carries), nothing written there.

pub mod asked;
pub mod backup;
pub mod folders;
pub mod gate;
pub mod nested;
mod own;
pub mod restore;
pub mod rules;
pub mod runner;
pub mod site_names;
pub mod sources;
pub mod verify;

pub use asked::{Act, Asked};
pub use backup::{Backup, Job, Plan};
pub use folders::{Folder, Part, Parts};
pub use rules::Rules;
pub use runner::{Program, Runner, Source, Timing, Wanted};
// (Shared with the parts of IDN below this crate: [`idn_storage`].)
pub use idn_storage::{Location, Sealed, Storage, sealed};
pub use sources::{Recovery, Where};

// (For this crate's own modules.)
use idn_rclone::Remote;

/// The link item a Site Manager sends a machine its part of the site's backup with:
/// `{"plan": Plan's JSON (its storage location by id, which the machine has by
/// [`idn_storage::LINK_STORAGE`]; the machine's folder) | null, "library": bool, "recordings": bool, "settings": bool, "now"?: true}` (`null`: none; the kinds of
/// folder copied, [`Parts`]; `now`: copy now, with the plan it comes with), or `{"status":
/// true}`; answered with the machine's backup status and what it holds that a plan would
/// copy (`{"backup": Runner::status | null, "plan_error": why the plan it keeps can't be
/// used ("" it can, or it keeps none), "has": {"library", "recordings", "settings"}}`): the
/// plan goes only to a machine holding something it copies, `{"status": true}` while that
/// isn't known yet. With `"restore"` ([`Asked::to_json`]: `{"do": "look" | "start" |
/// "stop", "job", "mode"?, "as_of"?}`) the machine restores one of its jobs from the copy
/// ([`restore`]); a look or a start may carry the `"plan"` to go by, with the location whole
/// ([`Plan::to_json_whole`]), used for that restore only and not kept; every answer says how that is going (`"restore":
/// {"running", "last"}`). `{"restore_first": {"items": [ids]}}`: those items of the library
/// being restored come before the others ([`Runner::restore_first`]).
pub const LINK_CLOUD: &str = "idn.cloud";

/// The link item a machine tells its Site Manager with that a try of its copy began or ended,
/// without being asked: `{"backup": Runner::status, "health": the copy's storage location's
/// there (`idn_storage::Health`)}`, answered with nothing. Only news of what [`LINK_CLOUD`]'s
/// last answer said: it asks for nothing and settles nothing.
pub const LINK_CLOUD_TOLD: &str = "idn.cloud.told";

/// What a library's copy leaves out (rclone's filter rules, from the library's folder):
/// its trash, uploads arriving, versions, rclone's own files, the archive's work files, the
/// play cache and this machine's key; anywhere, files still being written. From the one
/// list of what lies there ([`idn_open_protocol::state_table::LIBRARY`]).
pub fn library_exclude() -> Vec<&'static str> {
    idn_open_protocol::state_table::library_exclude()
}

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
            assert!(library_exclude().contains(&rule(dir).as_str()), "{dir}");
        }
    }
}
