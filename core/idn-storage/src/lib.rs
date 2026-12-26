//! **Named storage locations**: the places IDN keeps files in (a folder, an S3 store, an SMB
//! share, Google Drive, any rclone remote), each set up once under a name and used by every
//! feature that keeps files somewhere: the cloud copy, the site's backups, the media
//! library, voice recordings. A feature names a location's id and a folder in it, and gets a
//! [`Place`] that is the same whatever kind the location is.
//!
//! - [`Location`]: one of them: its id, its name, its settings and sign-in
//!   ([`idn_rclone::Remote`]), whether the whole site uses it or one machine ([`Scope`]),
//!   its speed limit.
//! - [`Locations`]: the list, kept in one file of a program's state folder, each sign-in
//!   sealed with this machine's key ([`Sealed`]). Sign-ins are write-only: they leave the
//!   machine over the link to a machine that needs one, or in a recovery file
//!   ([`recovery`]), and are shown nowhere.
//! - [`Storage`]: a program's one way to all of it: the list, opening a location
//!   ([`Storage::open`]), keeping one open for a feature ([`Kept`]), testing one, what works and what doesn't ([`Health`]), who uses
//!   what, one speed for each ([`Speed`]), and pausing or slowing transfers while the site
//!   is live ([`Live`]).
//!
//! # For a feature that keeps files in a location
//!
//! ```no_run
//! # fn f(state: &std::path::Path, id: &str) -> std::io::Result<()> {
//! use std::sync::{Arc, atomic::AtomicBool};
//! let storage = idn_storage::Storage::at(state);
//! // Said at the start and when the setting changes: the location can't be removed then.
//! storage.set_use("library", Some(id));
//! let stop = Arc::new(AtomicBool::new(false));
//! let place = storage.open(id, "IDN/my-site/library", stop)?;
//! let done = place.send("a/clip.mov", "/tmp/clip.mov".as_ref(), Default::default(), &|| true, &mut |_, _| true);
//! match &done {
//!     Ok(()) => storage.report_ok(id),
//!     Err(e) => storage.report_failed(id, e),
//! };
//! // Opened again once the location was changed.
//! let _again = place.stale();
//! # done }
//! ```

pub mod health;
pub mod kept;
pub mod limit;
pub mod live;
pub mod location;
pub mod locations;
pub mod machine;
pub mod open;
pub mod recovery;
pub mod sealed;
pub mod speed;
pub mod storage;

pub use health::{Event, Health, State};
use idn_common::code::Code;
pub use idn_rclone::Allowed;
pub use idn_rclone::place::{Place, Space};
pub use kept::Kept;
pub use limit::Limiter;
pub use live::{Live, LiveMode, LiveNow, LiveRule, Order};
pub use location::{Location, SITE_MANAGER, Scope, THIS_MACHINE};
pub use locations::{Listed, Locations, Taken};
pub use open::Opened;
pub use sealed::Sealed;
pub use speed::Speed;
pub use storage::Storage;

/// The code of the refusal or failure `e`, for a program to act on: the one it carries;
/// else a place that can't be used failed outside of this program
/// ([`Code::OutsideFailed`]). What a [`Health`] calls its code is another thing: it says
/// what is wrong with the place.
pub fn code_of(e: &std::io::Error) -> Code {
    use idn_rclone::place::{Trouble, trouble};
    let own = idn_common::code::code_of(e);
    let carried = e
        .get_ref()
        .is_some_and(|i| i.is::<idn_common::code::Refusal>());
    match trouble(e) {
        _ if carried => own,
        Trouble::NotMounted | Trouble::NotReached | Trouble::Refused | Trouble::NotThere => {
            Code::OutsideFailed
        }
        Trouble::BadPath | Trouble::Stopped | Trouble::Other => own,
    }
}

/// The link item a Site Manager sends a machine its storage locations with:
/// `{"locations": [Location::to_json, …], "keep": [id, …], "live": {"id", "mode", "limit"?,
/// "lift_after_s"} | null, "test"?: id}`: the locations the machine uses, with their
/// sign-ins (`keep`: those it keeps as it has them, if it does; any other the site gave is
/// gone there), and whether its transfers are paused or slowed now ([`live::Order`]). With `test` that location is tested there before
/// the answer. A part left out changes nothing: `{}` asks only. Answered with the machine's
/// `{"locations": [{"id", "health"}, …], "wants": [id, …], "clashes": [id, …], "live",
/// "worst"}` (`clashes`: those sent that it didn't take, as a location of its own has the id:
/// they aren't in the answer's `locations`; to be sent again once none is said; `wants`: those
/// its features name, [`Storage::wants`], whether it has them or not: how the Site Manager
/// knows which of the site's to send it); an error is one of the link's.
pub const LINK_STORAGE: &str = "idn.storage";

/// The folder of a program's state folder that holds what this crate can make again or do
/// without: health as last known, rclone's work files. A backup leaves it out (and the
/// store's copy of a state folder, by its ending).
pub const WORK_DIR: &str = "storage-work.tmp";
