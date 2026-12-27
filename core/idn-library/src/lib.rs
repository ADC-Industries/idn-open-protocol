//! The site's media library (roadmap R.23, idn-extensions.md §E.12.11): one machine's
//! media folder (its IDN Node's, idn-node.md §N.26) offered to the site's machines over
//! the file channel (`channel/1`), so only they reach it. A program finds the library,
//! reads its catalog, and either fetches items to a folder of its own ahead of time (a
//! presentation program's playlist for today; resumed and checked) or plays one straight
//! off the library through a short-lived link that any player opens and seeks in. It can
//! also ask the library's machine to download a video for it (IDN Data, R.22) and fetch
//! it when done.
//!
//! ```no_run
//! use idn_library::Library;
//! use idn_open_protocol::node::Node;
//! use std::time::Duration;
//! # fn main() -> std::io::Result<()> {
//! let node = Node::connect("My presentation app")?;
//! let lib = Library::find(node.enrollment().clone(), Duration::from_secs(10))?;
//! let today = lib.catalog()?;
//! for item in today.items.iter().filter(|i| i.folder == "Sunday") {
//!     lib.fetch(&item.id, &std::path::Path::new("cache").join(&item.name()), &mut |_, _| {})?;
//! }
//! # Ok(())
//! # }
//! ```

pub mod archive;
pub mod cache;
mod copies;
pub mod filekinds;
pub mod index;
pub mod links;
pub mod listened;
pub mod merge;
pub mod play;
pub mod proxy;
pub mod recording;
pub mod replace;
pub mod server;
pub mod sets;
pub mod stream;
pub mod transcripts;

pub use archive::{
    ARCHIVE_FOLDER, ARCHIVED, ArchiveSettings, ArchivedSource, BUCKET_UNREACHABLE, Bucket, Hold,
    RESTORING, restoring_progress,
};
pub use index::{
    ArchivedFile, ExpectedBack, FontNames, Marks, Protected, Replaced, Rights, Set, SetEntry,
    SetFolder,
};
pub use merge::Rev;
pub use play::PlaySettings;
pub use proxy::{Previews, Proxy, proxy_file};
pub use server::{COMING, Caller, ComingCounts, NO_SUCH_ITEM};
pub use transcripts::{
    TranscribeJob, Transcriber, TranscriberModel, Transcript, TranscriptSegment, TranscriptSettings,
};

use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_open_protocol::channel::{Channel, ChannelConfig, Handler, PathSink, Reply};
use idn_open_protocol::trust::Enrollment;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

mod calls;
mod catalog;
mod files;
mod reach;
mod upload;

pub use calls::{Job, job_from_json};
use catalog::*;
pub use catalog::{
    Attachment, Catalog, Change, Cloud, CloudFailed, Coming, HeldBy, Item, SoundTrack, kind_of,
    read_meta, safe_file_name, safe_name, take_endings, thumb_file,
};
pub(crate) use catalog::{THUMBS_DIR, id_hash};
use reach::*;
pub use reach::{Library, LibraryInfo};
#[cfg(test)]
use upload::*;
pub use upload::{UPLOAD_RETRIES, UPLOAD_RETRY_WAIT, UPLOAD_RETRY_WAIT_MOST};

/// File ids of library items on the channel: `lib:` and the item's id.
pub const FILE_PREFIX: &str = "lib:";
/// File ids of items' preview copies on the channel: `libproxy:` and the item's id.
pub const PROXY_PREFIX: &str = "libproxy:";
/// The folder inside the library that holds its index, trash, uploads and what IDN Data
/// keeps about it (facts, thumbnails, preview copies, download requests); never an item.
pub const META_DIR: &str = ".library";
/// The facts file IDN Data writes in [`META_DIR`], by item id ([`read_meta`]).
pub const META_FILE: &str = "library.json";
/// How long a link to play an item directly lasts.
pub const LINK_LIFE: Duration = Duration::from_secs(12 * 3600);
/// How long a file put into a recording ([`Library::recording_put`], up to 16 MB) may take
/// to reach the library's machine and be written.
const PUT_WAIT: Duration = Duration::from_secs(60);

pub mod kinds;

#[cfg(test)]
mod tests;
