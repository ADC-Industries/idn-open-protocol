//! The machine's media folder and files between machines (idn-node.md §N.25, roadmap
//! R.22 stage 3): the Node runs the site's file channel (`channel/1`, idn-extensions.md
//! §E.12) with the machine's site membership; a program asks it to send a file of the
//! media folder to another machine of the site, whose Node keeps it in its own media
//! folder. Only files inside the media folder are sent, and only the site's machines can
//! send one here.
//!
//! With the library on (`data.library`, §N.26, R.23), the media folder is the site's
//! media library: the site's programs read its catalog, fetch its items, play them
//! through short-lived links ([`LINK_PORT`]) and ask for downloads
//! (`idn_library`).

use idn_common::sync::LockOk as _;
use idn_library::proxy::make;
use idn_library::{self as lib, kinds};
use idn_open_protocol::channel::{FileInfo, FileSink, Handler, PathSink, Peer, Reply, Served};
use idn_storage::Storage;
use idn_web::{Request, Response};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// The port of the links that play library items directly (HTTP, ranges).
pub const LINK_PORT: u16 = idn_common::ports::MEDIA_LINK;
/// The most a link's answer carries at once (players ask for the rest as they go).
const LINK_CHUNK: u64 = lib::proxy::CHUNK;

/// Offers whose id starts so are media files (other uses of the channel are left alone).
pub const ID_PREFIX: &str = "media:";
/// A media file that replaces a finished file of its name, once all of it is there and
/// checked (`<media_send replace="true"/>`, 2026-11-26). Its own prefix: a Node
/// from before refuses it rather than keeping a "NAME (2).EXT" beside.
pub const REPLACE_PREFIX: &str = "media-replace:";
/// The largest file taken (a long 4K service recording).
pub const MAX_FILE: u64 = 64 << 30;
/// How many bytes of a file arrive between two looks at the room left on the disk.
const ROOM_EVERY: u64 = 64 << 20;
/// Transfers kept in the list (more only while more than that come in at once).
const KEPT: usize = 50;

/// Downloads asked for that IDN Data hasn't started: at most this many wait.
const MAX_WAITING: usize = 100;

/// A media folder whose index didn't open is tried again this long after.
const OPEN_RETRY: Duration = Duration::from_secs(5);

/// The media folder: on the system's service, a folder every user of the machine reads
/// (Windows: Public Videos\IDN Media; Linux: /var/lib/idn-media, group `idn`); for a
/// Node of one user, `media` in its state folder.
pub fn media_dir(state: &Path, service: bool) -> PathBuf {
    if !service {
        return state.join("media");
    }
    if cfg!(windows) {
        std::env::var_os("PUBLIC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
            .join("Videos")
            .join("IDN Media")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/Users/Shared/IDN Media")
    } else {
        PathBuf::from("/var/lib/idn-media")
    }
}

/// Makes the media folder, readable by the machine's users (Linux: group `idn`, which
/// may add files too, each its own: sticky).
pub fn make_dir(dir: &Path) -> io::Result<()> {
    // Not a link or a junction someone made in its place: the service would write
    // through it (on Windows the public folder is the users').
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: a link, not a folder", dir.display()),
        ));
    }
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Sticky: the group may add files but not remove or replace the service's
        // (a partial file swapped for a link).
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o3775));
        #[cfg(target_os = "linux")]
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } == 0
            && let Some(gid) = idn_common::fsutil::group_id("idn")
        {
            use std::os::unix::ffi::OsStrExt;
            if let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) {
                // SAFETY: a NUL-terminated path; u32::MAX (-1) leaves the owner as it is.
                unsafe {
                    libc::chown(c.as_ptr(), u32::MAX, gid);
                }
            }
        }
    }
    Ok(())
}

/// Where a file named `name` goes in `dir`: its name, or "NAME (2).EXT" … when a
/// finished file has it (a partial one is the same transfer resuming).
pub fn place(dir: &Path, name: &str) -> PathBuf {
    place_with(dir, name, &|_| false)
}

/// As [`place`], passing over the paths `busy` says are taken (by another transfer coming
/// in under that name).
fn place_with(dir: &Path, name: &str, busy: &dyn Fn(&Path) -> bool) -> PathBuf {
    dir.join(idn_common::fsutil::free_name(name, |n| {
        let candidate = dir.join(n);
        candidate.exists() || busy(&candidate)
    }))
}

/// Where a file named `name` (made safe) goes in `dir`, `replace`: over a finished plain
/// file of the name (the new one renamed over it once complete and checked, the old one
/// kept until then); anything else of the name (a folder, a link) is left alone and the
/// file goes beside it as [`place`] does.
pub fn target(dir: &Path, name: &str, replace: bool) -> PathBuf {
    target_with(dir, name, replace, &|_| false)
}

/// As [`target`], passing over the paths `busy` says are taken ([`place_with`]).
fn target_with(dir: &Path, name: &str, replace: bool, busy: &dyn Fn(&Path) -> bool) -> PathBuf {
    let at = dir.join(name);
    if replace
        && !busy(&at)
        && std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_file())
    {
        return at;
    }
    place_with(dir, name, busy)
}

/// Whether `path` is a file inside `dir` (after resolving links and `..`; a relative
/// path is refused). The shared check.
pub fn inside(dir: &Path, path: &Path) -> bool {
    idn_common::fsutil::file_inside(&[dir.to_path_buf()], path, None).is_some()
}

/// A file coming or going.
#[derive(Debug, Clone)]
pub struct Transfer {
    /// "in" (to this machine) or "out".
    pub way: &'static str,
    /// The offer's id (the sender's).
    pub id: String,
    /// The other machine's name.
    pub peer: String,
    /// Its key fingerprint.
    pub peer_fp: String,
    pub file: String,
    pub size: u64,
    pub done: Arc<AtomicU64>,
    /// In: "receiving", "received" or "failed: …"; out: "offered", "sent" (the box
    /// fetched all of it), "refused" or "failed: …".
    pub state: String,
    /// Unix seconds.
    pub at: u64,
}

/// The media folder and its transfers at one moment ([`Media::now`]): what the status's
/// `<media>` and the panel's `media` are both made from.
#[derive(Debug, Clone, Default)]
pub(crate) struct MediaNow {
    /// The folder.
    pub(crate) dir: String,
    /// The folder is the site's library (§N.26).
    pub(crate) library: bool,
    /// The transfers, the newest first.
    pub(crate) transfers: Vec<TransferNow>,
}

/// A [`Transfer`] at one moment.
#[derive(Debug, Clone, Default)]
pub(crate) struct TransferNow {
    /// "in" or "out".
    pub(crate) way: &'static str,
    /// The offer's id.
    pub(crate) offer: String,
    /// The other machine's name.
    pub(crate) peer: String,
    /// The file's name and size.
    pub(crate) file: String,
    pub(crate) size: u64,
    /// Bytes moved so far.
    pub(crate) done: u64,
    /// As [`Transfer::state`].
    pub(crate) state: String,
    /// Unix seconds.
    pub(crate) at: u64,
}

impl MediaNow {
    /// `<media dir library><transfer way offer peer file size done state at/>…</media>`.
    pub(crate) fn element(&self) -> idn_open_protocol::xml::Element {
        let mut e = idn_open_protocol::xml::Element::new("media")
            .with_attr("dir", &self.dir)
            .with_attr("library", if self.library { "true" } else { "false" });
        for t in &self.transfers {
            e = e.with_child(
                idn_open_protocol::xml::Element::new("transfer")
                    .with_attr("way", t.way)
                    .with_attr("offer", &t.offer)
                    .with_attr("peer", &t.peer)
                    .with_attr("file", &t.file)
                    .with_attr("size", &t.size.to_string())
                    .with_attr("done", &t.done.to_string())
                    .with_attr("state", &t.state)
                    .with_attr("at", &t.at.to_string()),
            );
        }
        e
    }
}

/// The channel's application: takes media files pushed by the site's machines.
pub struct Media {
    me: Weak<Media>,
    dir: PathBuf,
    /// The machine's storage locations: where the library's archive is kept, when one is
    /// named.
    storage: Arc<Storage>,
    transfers: Mutex<VecDeque<Transfer>>,
    /// The folder is the site's library (§N.26).
    library: AtomicBool,
    /// The machine's name, and the address links name ("" : the one it goes out by).
    name: Mutex<String>,
    host: Mutex<String>,
    /// Links to play items directly: token → (what it plays, until when, Unix seconds).
    links: Mutex<BTreeMap<String, (LinkTo, u64)>>,
    /// The links' port once their server runs.
    link_port: Mutex<Option<u16>>,
    /// Set by [`Media::stop`]: the links' server ends and its port is free, and the library
    /// is not opened again (a hosted Node stopped).
    link_stop: Arc<AtomicBool>,
    /// The library's index and requests (media library v2) while the library is on.
    server: Mutex<Option<Arc<lib::server::LibraryServer>>>,
    /// The index last opened, `server` or one let go of since that a long request may still
    /// hold (the library turned off meanwhile): stopped with the Node too.
    opened: Mutex<Weak<lib::server::LibraryServer>>,
    /// When the index last didn't open, and why (none: it did, or wasn't asked for).
    open_failed: Mutex<Option<(Instant, String)>>,
    /// Checks an administrator's site token for the library's folder and settings changes
    /// (§N.26), given to each index opened.
    admins: Mutex<Option<Arc<idn_web::TokenCheck>>>,
    /// The folders the site has none of indexed (the Node's own state folder), given to each
    /// index opened.
    kept_out: Mutex<Vec<PathBuf>>,
    /// Answers a request for this machine's offline desk (§N.49); `None` from it: the
    /// Node is ending.
    desk: Mutex<Option<DeskRequests>>,
    /// What makes the library's transcripts on request, given to each index opened.
    transcriber: Mutex<Option<Arc<dyn lib::transcripts::Transcriber>>>,
}

/// What a play link plays: a file, or an archived library item read from the library's
/// bucket through the library (idn_library's archive tier).
#[derive(Debug, Clone)]
enum LinkTo {
    File(PathBuf),
    /// An item's file, with its id: each read of it noted in the library, which doesn't
    /// archive it meanwhile.
    Item(PathBuf, String),
    Archived(lib::ArchivedSource),
}

/// The media folders of this process ([`Media::new`]), for code that holds only a
/// folder: [`index_of`].
static MADE: Mutex<Vec<Weak<Media>>> = Mutex::new(Vec::new());

/// The index of the media folder `dir` ([`Media::index`]), when a media folder of this
/// process is `dir` now; `None` when none is, or its index can't be opened.
pub fn index_of(dir: &Path) -> Option<Arc<lib::server::LibraryServer>> {
    // (Looked at outside the list's lock: an index opened on the way takes a while.)
    let made: Vec<Weak<Media>> = MADE.lock_ok().clone();
    made.iter()
        .filter_map(Weak::upgrade)
        .find(|m| m.dir() == dir)?
        .index()
}

/// What answers a request for the machine's offline desk, given the machine that asks and
/// the request's payload.
pub type DeskRequests = Arc<dyn Fn(&Peer, &[u8]) -> Option<Reply> + Send + Sync>;

/// The address a link names on a machine with no default route (a closed network: no
/// address "towards the internet"): its first network that is up, a network card before
/// a virtual one. The machine's own loopback address reached nobody else.
fn link_host_without_route() -> Option<String> {
    let mut links: Vec<idn_common::net::Link> = idn_common::net::links()
        .into_iter()
        .filter(|l| l.up && !l.addr.is_loopback())
        .collect();
    links.sort_by_key(|l| !l.physical);
    links.first().map(|l| l.addr.to_string())
}

impl Media {
    /// The media folder `dir`; its library's archive goes to one of `storage`'s locations.
    pub fn new(dir: PathBuf, storage: Arc<Storage>) -> Arc<Media> {
        let media = Arc::new_cyclic(|me| Media {
            me: me.clone(),
            dir,
            storage,
            transfers: Mutex::new(VecDeque::new()),
            library: AtomicBool::new(false),
            name: Mutex::new(String::new()),
            host: Mutex::new(String::new()),
            links: Mutex::new(BTreeMap::new()),
            link_port: Mutex::new(None),
            link_stop: Arc::new(AtomicBool::new(false)),
            server: Mutex::new(None),
            opened: Mutex::new(Weak::new()),
            open_failed: Mutex::new(None),
            admins: Mutex::new(None),
            kept_out: Mutex::default(),
            desk: Mutex::new(None),
            transcriber: Mutex::new(None),
        });
        let mut made = MADE.lock_ok();
        made.retain(|m| m.strong_count() > 0);
        made.push(Arc::downgrade(&media));
        drop(made);
        media
    }

    /// The program connected as `program` is gone: what it holds in the library is let go of.
    pub(crate) fn program_gone(&self, program: u64) {
        let index = self.opened.lock_ok().upgrade();
        if let Some(index) = index {
            index.program_gone(program);
        }
    }

    /// The library's server, opened for the media folder when the library is on.
    fn server(&self) -> Option<Arc<lib::server::LibraryServer>> {
        if !self.library() {
            return None;
        }
        self.index()
    }

    /// The media folder's index (its server, not served to the site unless the library is
    /// on), opened when first asked for: what IDN Data changes the folder through (its
    /// `library` request, §N.26), so ids, holders and the trash hold whether or not the
    /// folder is the site's library. One that doesn't open is tried again [`OPEN_RETRY`]
    /// later at the earliest, and said once for each reason. (Every request tried it again
    /// and logged a line.) `None` once the Node stops ([`Media::stop`]).
    pub fn index(&self) -> Option<Arc<lib::server::LibraryServer>> {
        let mut s = self.server.lock_ok();
        if s.is_none() {
            if self.link_stop.load(Ordering::Relaxed) {
                return None;
            }
            let mut failed = self.open_failed.lock_ok();
            if failed
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < OPEN_RETRY)
            {
                return None;
            }
            match lib::server::LibraryServer::open(&self.dir, &self.name.lock_ok()) {
                Ok(x) => {
                    if let Some(c) = self.admins.lock_ok().clone() {
                        x.set_admin_check(c);
                    }
                    x.set_kept_out(self.kept_out.lock_ok().clone());
                    if let Some(t) = self.transcriber.lock_ok().clone() {
                        x.set_transcriber(Some(t));
                    }
                    library_from_env(&x, &self.storage);
                    *failed = None;
                    *self.opened.lock_ok() = Arc::downgrade(&x);
                    *s = Some(x)
                }
                Err(e) => {
                    let why = e.to_string();
                    if failed.as_ref().is_none_or(|(_, said)| *said != why) {
                        idn_open_protocol::log::log(&format!(
                            "library: opening {}: {why}",
                            self.dir.display()
                        ));
                    }
                    // (From now: the try itself may have waited.)
                    *failed = Some((Instant::now(), why));
                }
            }
        }
        s.clone()
    }

    /// What checks an administrator's site token for the library's folder and settings
    /// changes over the site (the Node's own: a `node` token with `control`).
    pub fn set_admin_check(&self, check: Arc<idn_web::TokenCheck>) {
        if let Some(s) = self.server.lock_ok().as_ref() {
            s.set_admin_check(check.clone());
        }
        *self.admins.lock_ok() = Some(check);
    }

    /// Whether `token` is an administrator's site token for this Node (one of its site,
    /// with `control`), as the library's folders ask for.
    pub(crate) fn is_admin(&self, token: &str) -> bool {
        use idn_open_protocol::trust::token::Scope;
        let check = self.admins.lock_ok().clone();
        check
            .and_then(|c| c.check(token).ok())
            .is_some_and(|c| c.scope == Scope::Control)
    }

    /// The folders an administrator of the site can't have indexed, nor any in or around them.
    pub(crate) fn set_kept_out(&self, folders: Vec<PathBuf>) {
        if let Some(s) = self.server.lock_ok().as_ref() {
            s.set_kept_out(folders.clone());
        }
        *self.kept_out.lock_ok() = folders;
    }

    /// What makes the library's transcripts on request (none: none are made; those kept
    /// are still read, searched and removed): given to the index open now and to each
    /// opened after. The Node built with its `transcripts` feature gives whisper's at its
    /// start; a program hosting the Node may give its own
    /// ([`crate::host::Handle::set_library_transcriber`]).
    pub fn set_transcriber(&self, t: Option<Arc<dyn lib::transcripts::Transcriber>>) {
        *self.transcriber.lock_ok() = t.clone();
        let open = self.server.lock_ok().clone();
        if let Some(s) = open {
            s.set_transcriber(t);
        }
    }

    /// What answers the site's requests for this machine's offline desk (§N.49).
    pub fn set_desk_requests(&self, answer: DeskRequests) {
        *self.desk.lock_ok() = Some(answer);
    }

    /// The library on or off, the machine's name and the address links name (§N.26).
    pub fn set_library(&self, on: bool, name: &str, host: &str) {
        if on && !self.library.swap(on, Ordering::Relaxed) {
            // Turned on now: opened at once, whatever happened before.
            *self.open_failed.lock_ok() = None;
        }
        self.library.store(on, Ordering::Relaxed);
        *self.name.lock_ok() = name.to_owned();
        *self.host.lock_ok() = host.to_owned();
        if !on {
            self.links.lock_ok().clear();
            self.server.lock_ok().take();
        } else if let Some(s) = self.server() {
            s.set_name(name);
        }
    }

    /// The Node stops: the links' server ends (its port free), and the library with it, for
    /// good. A long request under way (a file taken in, a folder walked) ends at its next
    /// step with `not_running`; the library is closed, all saved, once the last one that
    /// holds it has ended, which isn't waited for here: the Node's threads that hold it are
    /// waited for after this. Said again, nothing more happens. (The library was only let go
    /// of: such a request went on after the Node had stopped, and held it.)
    pub fn stop(&self) {
        self.link_stop.store(true, Ordering::Relaxed);
        let open = self.server.lock_ok().take();
        let open = open.or_else(|| self.opened.lock_ok().upgrade());
        if let Some(s) = open {
            s.stop();
        }
    }

    /// Whether the folder is the site's library.
    pub fn library(&self) -> bool {
        self.library.load(Ordering::Relaxed)
    }

    /// A link to play `path` directly, its server started the first time.
    fn link(&self, id: &str, path: PathBuf) -> Result<serde_json::Value, String> {
        self.link_to(id, LinkTo::File(path))
    }

    /// A link to play `to`, named after `id` (its last part), its server started the first
    /// time.
    fn link_to(&self, id: &str, to: LinkTo) -> Result<serde_json::Value, String> {
        let base = self.link_base()?;
        let token = idn_open_protocol::random::token_hex(16);
        let expires = idn_common::epoch::secs() + lib::LINK_LIFE.as_secs();
        {
            let mut l = self.links.lock_ok();
            let now = idn_common::epoch::secs();
            l.retain(|_, (_, until)| *until > now);
            l.insert(token.clone(), (to, expires));
        }
        let name = lib::links::url_name(id);
        Ok(json!({"url": format!("{base}/lib/{token}/{name}"), "expires": expires}))
    }

    /// What the links start with (`http://HOST:PORT`, as the site's machines reach this
    /// one), their server started the first time.
    fn link_base(&self) -> Result<String, String> {
        let port = self.link_server()?;
        let host = Some(self.host.lock_ok().clone())
            .filter(|h| !h.is_empty())
            .or_else(|| idn_common::net::outgoing_ip().map(|ip| ip.to_string()))
            .or_else(link_host_without_route)
            .unwrap_or_else(|| "127.0.0.1".into());
        Ok(format!("http://{host}:{port}"))
    }

    /// The links' server (plain HTTP on the network: a link's token is its key, 128 bits,
    /// for [`lib::LINK_LIFE`]).
    fn link_server(&self) -> Result<u16, String> {
        let mut p = self.link_port.lock_ok();
        if let Some(port) = *p {
            return Ok(port);
        }
        if self.link_stop.load(Ordering::Relaxed) {
            return Err("the Node is stopping".into());
        }
        let l = std::net::TcpListener::bind(("0.0.0.0", LINK_PORT))
            .or_else(|_| std::net::TcpListener::bind(("0.0.0.0", 0)))
            .map_err(|e| format!("the links' port: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let me = self.me.clone();
        idn_web::serve(
            l,
            None,
            Arc::new(move |r: Request| match me.upgrade() {
                Some(m) => m.serve_link(&r),
                None => crate::refused::http(
                    "404 Not Found",
                    crate::refused::Code::NotFound.why("gone"),
                ),
            }),
            self.link_stop.clone(),
        )
        .map_err(|e| e.to_string())?;
        *p = Some(port);
        Ok(port)
    }

    /// `GET /lib/TOKEN/NAME` with a byte range: up to [`LINK_CHUNK`] of the file.
    fn serve_link(&self, r: &Request) -> Response {
        let not_found = || {
            crate::refused::http(
                "404 Not Found",
                crate::refused::Code::NotFound.why("no such link"),
            )
        };
        if r.method != "GET" && r.method != "HEAD" {
            return not_found();
        }
        // (Only a link asked for, with its own short-lived token: the links opened with a
        // host program's long-lived site key over plain HTTP are gone.)
        let Some(token) = r
            .path
            .strip_prefix("/lib/")
            .and_then(|p| p.split('/').next())
        else {
            return not_found();
        };
        let found = {
            let l = self.links.lock_ok();
            match l.get(token) {
                Some((p, until)) if *until > idn_common::epoch::secs() && self.library() => {
                    Some(p.clone())
                }
                _ => None,
            }
        };
        let Some(path) = found else {
            // A recording played in a browser: its segments and waveforms, by the token
            // the library's description gave (idn_library's `play`).
            if let Some(server) = self.server()
                && let Some(answer) = server.play_answer(r)
            {
                return answer;
            }
            return not_found();
        };
        let path = match path {
            LinkTo::File(p) => p,
            LinkTo::Item(p, id) => {
                if let Some(server) = self.server() {
                    server.note_item_read(&id);
                }
                p
            }
            // (Read from the library's bucket as it is played: ranges fetched as asked.)
            LinkTo::Archived(src) => return src.answer(&r.method, r.header("range"), LINK_CHUNK),
        };
        let ctype = lib::links::content_type(&path);
        // (The same byte ranges as IDN Data's preview copies.)
        lib::proxy::file_answer(&r.method, r.header("range"), &path, ctype, LINK_CHUNK)
    }

    /// A download a program asked for (§N.26): written for IDN Data to pick up; its id.
    /// Refused while [`MAX_WAITING`] wait to be started (IDN Data not running, or a program
    /// asking over and over).
    fn request_download(&self, from: &Peer, payload: &[u8]) -> Result<serde_json::Value, String> {
        let v: serde_json::Value =
            serde_json::from_slice(payload).map_err(|e| format!("the request: {e}"))?;
        let url = v["url"].as_str().unwrap_or("").trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) || url.len() > 2000 {
            return Err("url: an http:// or https:// address".into());
        }
        // Not this machine's own (or a link-local) address: asked from another machine, a
        // download of `http://127.0.0.1:<an engine's port>/…` reached this machine's
        // engines as if from itself.
        if !public_host(url) {
            return Err("url: not this machine's own or a link-local address".into());
        }
        let dir = self.dir().join(lib::META_DIR).join("requests");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        if waiting_downloads(&dir).map_err(|e| e.to_string())? >= MAX_WAITING {
            return Err(crate::refused::Code::TooMany
                .why(format!(
                    "{MAX_WAITING} downloads wait to be started already: ask again later"
                ))
                .into());
        }
        let job = idn_common::epoch::now().as_micros() as u64;
        let req = json!({
            "url": url, "choice": v["choice"].as_str().unwrap_or("1080p"),
            "title": v["title"].as_str().unwrap_or(""),
            "folder": v["folder"].as_str().unwrap_or(""),
            "from": from.name, "at": idn_common::epoch::secs(),
        });
        // (Private: a link may hold a sign-in. IDN Data runs as this Node does.)
        idn_common::fsutil::write_private(
            &dir.join(format!("{job}.json")),
            req.to_string().as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        Ok(json!({"job": job}))
    }

    /// How download `job` is doing: IDN Data's `.state` file, else queued.
    fn job_state(&self, job: &str) -> Result<serde_json::Value, String> {
        if job.is_empty() || !job.bytes().all(|b| b.is_ascii_digit()) {
            return Err("job: its number".into());
        }
        let dir = self.dir().join(lib::META_DIR).join("requests");
        if let Ok(b) = std::fs::read(dir.join(format!("{job}.state"))) {
            return serde_json::from_slice(&b).map_err(|e| e.to_string());
        }
        if dir.join(format!("{job}.json")).exists() {
            return Ok(json!({"state": "queued"}));
        }
        Err("no such download".into())
    }

    /// The media folder.
    pub fn dir(&self) -> PathBuf {
        self.dir.clone()
    }

    /// `<media dir><transfer way offer peer file size done state at/>…</media>`, the
    /// newest first.
    pub fn element(&self) -> idn_open_protocol::xml::Element {
        self.now().element()
    }

    /// The folder and the transfers as they are now (each transfer's bytes read once),
    /// for the status and the panel's JSON.
    pub(crate) fn now(&self) -> MediaNow {
        MediaNow {
            dir: self.dir().to_string_lossy().into_owned(),
            library: self.library(),
            transfers: self
                .transfers()
                .into_iter()
                .map(|t| TransferNow {
                    way: t.way,
                    done: t.done.load(Ordering::Relaxed),
                    offer: t.id,
                    peer: t.peer,
                    file: t.file,
                    size: t.size,
                    state: t.state,
                    at: t.at,
                })
                .collect(),
        }
    }

    /// The transfers, newest first.
    pub fn transfers(&self) -> Vec<Transfer> {
        self.transfers.lock_ok().iter().rev().cloned().collect()
    }

    /// Notes a transfer.
    pub fn note(&self, t: Transfer) {
        let mut l = self.transfers.lock_ok();
        l.push_back(t);
        drop_ended(&mut l);
    }

    fn set_state(&self, peer: &str, id: &str, state: String) {
        if let Some(t) = self
            .transfers
            .lock_ok()
            .iter_mut()
            .rev()
            .find(|t| t.way == "in" && t.peer == peer && t.id == id)
        {
            t.state = state;
        }
    }

    /// Sets the state of the transfer whose count is `done` (that one, not a newer one of
    /// the same offer: a resumed transfer was marked by the old attempt's end),
    /// only while it still says "receiving".
    fn set_state_if_receiving(&self, done: &Arc<AtomicU64>, state: String) {
        if let Some(t) = self
            .transfers
            .lock_ok()
            .iter_mut()
            .find(|t| t.way == "in" && Arc::ptr_eq(&t.done, done))
            && t.state == "receiving"
        {
            t.state = state;
        }
    }

    /// Sets the state of file `id` this Node offered to the box `fp` (not taken: "refused",
    /// "failed: …").
    pub fn set_out_state(&self, id: &str, fp: &str, state: String) {
        if let Some(t) = self
            .transfers
            .lock_ok()
            .iter_mut()
            .rev()
            .find(|t| t.way == "out" && t.id == id && t.peer_fp == fp)
        {
            t.state = state;
        }
    }

    /// A file this Node offered, as the box fetching it goes: its bytes, then "sent" or
    /// "failed: …" (by the offer's id and the box it was offered to: another that asks
    /// for the id changes nothing).
    fn served(&self, to: &Peer, id: &str, served: Served) {
        let mut l = self.transfers.lock_ok();
        let Some(t) = l
            .iter_mut()
            .rev()
            .find(|t| t.way == "out" && t.id == id && t.peer_fp == to.fingerprint)
        else {
            return;
        };
        match served {
            Served::Progress { sent, .. } => {
                t.done.store(sent, Ordering::Relaxed);
            }
            Served::Done { size } => {
                t.done.store(size, Ordering::Relaxed);
                t.state = "sent".into();
            }
            // (A later fetch that resumes and finishes makes it "sent" after all.)
            Served::Failed(e) => t.state = format!("failed: {e}"),
        }
    }
}

/// The list `l` brought back to [`KEPT`]: its oldest go, but none still coming in (its file's
/// name is taken until it ends: another of the name would write into the same partial file).
fn drop_ended(l: &mut VecDeque<Transfer>) {
    while l.len() > KEPT {
        let Some(i) = l
            .iter()
            .position(|t| !(t.way == "in" && t.state == "receiving"))
        else {
            return;
        };
        l.remove(i);
    }
}

/// The library's archive tier and listened-to log as the environment sets them
/// (`IDN_LIBRARY_ARCHIVE_LOCATION`: the id of one of `storage`'s locations, with `_FOLDER`,
/// `_NAME`, and the rule's and the open's `IDN_LIBRARY_ARCHIVE_…`;
/// `IDN_LIBRARY_LISTENED`, `IDN_LIBRARY_LISTENED_KEEP_DAYS`): nothing set, none
/// ([`lib::ArchiveSettings::from_env`]). A setting refused is said in the log and in the
/// archive's status (`last_error`), and the library runs without an archive; a location not there yet is waited for. The playing of
/// recordings in browsers as `IDN_LIBRARY_PLAY_…` sets it
/// ([`lib::PlaySettings::from_env`]); refused, its defaults.
fn library_from_env(server: &Arc<lib::server::LibraryServer>, storage: &Arc<Storage>) {
    match lib::ArchiveSettings::from_env().and_then(|s| match s {
        Some(s) => server.set_archive(s, storage),
        None => Ok(()),
    }) {
        Ok(()) => {}
        Err(e) => {
            idn_open_protocol::log::log(&format!("library: its archive: {e}"));
            // (Only in the log, the panel showed a library that never had one.)
            server.archive_refused(&e);
        }
    }
    // Recordings played in browsers: the segments' length, coding and keeping.
    if let Err(e) = lib::PlaySettings::from_env().and_then(|s| server.set_play_settings(s)) {
        idn_open_protocol::log::log(&format!(
            "library: playing recordings in a browser (the defaults kept): {e}"
        ));
    }
    if idn_common::switches::on("IDN_LIBRARY_LISTENED") {
        let days = idn_common::switches::value("IDN_LIBRARY_LISTENED_KEEP_DAYS")
            .and_then(|d| d.trim().parse::<u32>().ok())
            .unwrap_or(lib::listened::KEEP_DAYS);
        if let Err(e) = server.set_listened(true, days) {
            idn_open_protocol::log::log(&format!("library: {e}"));
        }
    }
}

/// A [`PathSink`] that counts what arrived.
struct Counting {
    inner: PathSink,
    /// Its transfer's count: also how its transfer is found (below).
    done: Arc<AtomicU64>,
    /// To mark the transfer failed if it ends without a result (below).
    media: Weak<Media>,
    /// The file was finished (checked and in place).
    finished: bool,
    /// The library item whose bytes it becomes, if any.
    over: Option<Over>,
    /// The bytes written since the room on the disk was last looked at, and its folder.
    unlooked: u64,
    dir: PathBuf,
}

/// A library item a pushed file replaces: the library puts the new bytes in, as for a
/// replace asked of it.
struct Over {
    library: Weak<lib::server::LibraryServer>,
    item: String,
    /// Where the file comes in, whole.
    file: PathBuf,
    by: String,
}

impl Drop for Counting {
    /// A transfer whose task ended with neither the file finished nor an error told (it
    /// was stopped, or failed where nothing reported it) shows "failed: interrupted",
    /// not "receiving" for ever. A state already told isn't touched.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(m) = self.media.upgrade() {
            m.set_state_if_receiving(&self.done, "failed: interrupted".into());
        }
    }
}

impl FileSink for Counting {
    fn held(&mut self) -> io::Result<Option<(u64, String)>> {
        let h = self.inner.held()?;
        self.done
            .store(h.as_ref().map_or(0, |(n, _)| *n), Ordering::Relaxed);
        Ok(h)
    }
    fn restart(&mut self) -> io::Result<()> {
        self.done.store(0, Ordering::Relaxed);
        self.inner.restart()
    }
    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        self.inner.begin(info)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        // (Several files may come in that don't fit together: the disk is never filled up.)
        self.unlooked += data.len() as u64;
        if self.unlooked >= ROOM_EVERY {
            self.unlooked = 0;
            let free = idn_open_protocol::diag::free_room(&self.dir);
            if free.is_some_and(|free| free < lib::server::KEEP_FREE / 2) {
                return Err(idn_common::code::Code::NoRoom.io("no room left on the media disk"));
            }
        }
        self.done.fetch_add(data.len() as u64, Ordering::Relaxed);
        self.inner.write(data)
    }
    fn finish(&mut self, info: &FileInfo) -> io::Result<()> {
        if let Err(e) = self.inner.finish(info) {
            // (Its name was taken meanwhile: sent again it goes beside that file, and what
            // came in now is of no more use.)
            if e.kind() == io::ErrorKind::AlreadyExists {
                let _ = self.inner.restart();
            }
            return Err(e);
        }
        // (Asked again there: the item may be protected since the file began to come.)
        if let Some(o) = &self.over {
            let Some(library) = o.library.upgrade() else {
                let _ = std::fs::remove_file(&o.file);
                return Err(
                    idn_common::code::Code::NotRunning.io(idn_common::code::LIBRARY_CLOSING)
                );
            };
            library
                .replace_pushed(&o.item, &o.file, &info.version, &o.by)
                .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e))?;
        }
        self.finished = true;
        Ok(())
    }
}

impl Handler for Media {
    /// The library's requests (§N.26), only with the library on; and the offline desk's.
    fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
        // The machine's offline desk (§N.49): with or without the library here.
        if kind == crate::server::offline_desk::KIND {
            let answer = self.desk.lock_ok().clone();
            return answer
                .and_then(|a| a(from, &payload))
                .unwrap_or(Reply::Unknown);
        }
        if !self.library() || !kind.starts_with("idn.library.") {
            return Reply::Unknown;
        }
        let Some(server) = self.server() else {
            return Reply::Unknown;
        };
        // The index's requests (v2: ids, changes, uploads, deletes, marks, space).
        if let Some(r) = server.request(from, kind, &payload) {
            return r;
        }
        let dir = self.dir();
        let id = || String::from_utf8_lossy(&payload).trim().to_owned();
        // (An archived item: its thumbnail and preview copy stay in the library.)
        let known = || server.rel_path(&id()).is_some();
        let r: Result<Vec<u8>, String> = match kind {
            // (Kept by the item's lasting id: it goes with the item when moved.)
            kinds::THUMB => match known() {
                true => std::fs::read(lib::thumb_file(&dir, &id()))
                    .map_err(|_| make::no_thumbnail(&dir, &id())),
                false => Err("no such item".into()),
            },
            // A link to its preview copy (IDN Data makes it, by the item's lasting id).
            kinds::PROXY => match server.rel_path(&id()) {
                Some(rel) => {
                    let p = lib::proxy_file(&dir, &id());
                    match std::fs::metadata(&p) {
                        Ok(m) if m.is_file() => {
                            // (Named as the item, as an MP4: what a player shows.)
                            let name = rel.rsplit('/').next().unwrap_or(&rel);
                            let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
                            self.link(&format!("{stem}.mp4"), p).map(|mut v| {
                                v["size"] = json!(m.len());
                                v.to_string().into_bytes()
                            })
                        }
                        _ => Err("no preview copy (yet)".into()),
                    }
                }
                None => Err("no such item".into()),
            },
            // A link to an item by its lasting id, through the index (an indexed folder's
            // `@NAME/…` item too): asked with the id, or `{"id", "token"?}`, whose site
            // token names the user in the listened-to log.
            kinds::LINK => {
                let ask: serde_json::Value = serde_json::from_slice(&payload).unwrap_or_default();
                let id = ask["id"].as_str().map_or_else(id, str::to_owned);
                server.note_item_read(&id);
                match (server.rel_path(&id), server.path_of(&id)) {
                    (Some(rel), Some(p)) => {
                        server.note_played(from, &ask, &id, "link");
                        self.link_to(&rel, LinkTo::Item(p, id.clone()))
                            .map(|v| v.to_string().into_bytes())
                    }
                    // An archived item: played from the library's bucket, through here.
                    _ if server.is_archived(&id) => server
                        .archived_source(&id)
                        .and_then(|src| {
                            server.note_played(from, &ask, &id, "link");
                            let size = src.size();
                            let rel = src.path().to_owned();
                            self.link_to(&rel, LinkTo::Archived(src)).map(|mut v| {
                                v["size"] = json!(size);
                                v
                            })
                        })
                        .map(|v| v.to_string().into_bytes()),
                    _ => Err("no such item".into()),
                }
            }
            // One file of a recording (a folder: no link of its own), by its path in it.
            kinds::RECORDING_LINK => {
                let v: serde_json::Value = serde_json::from_slice(&payload).unwrap_or_default();
                let (id, file) = (
                    v["id"].as_str().unwrap_or(""),
                    v["file"].as_str().unwrap_or(""),
                );
                match server.archived_track(id, file) {
                    // An archived recording's track: played from the library's bucket,
                    // through here.
                    Ok(src) => {
                        server.note_used(id);
                        let size = src.size();
                        self.link_to(file, LinkTo::Archived(src)).map(|mut v| {
                            v["size"] = json!(size);
                            v.to_string().into_bytes()
                        })
                    }
                    Err(_) => server.recording_file(id, file).and_then(|p| {
                        server.note_used(id);
                        let size = std::fs::metadata(&p).map_or(0, |m| m.len());
                        self.link_to(file, LinkTo::Item(p, id.to_owned()))
                            .map(|mut v| {
                                v["size"] = json!(size);
                                v.to_string().into_bytes()
                            })
                    }),
                }
            }
            // A recording described for a browser's player: its segments on these links.
            kinds::RECORDING_PLAY => {
                let v: serde_json::Value = serde_json::from_slice(&payload).unwrap_or_default();
                self.link_base()
                    .and_then(|base| server.recording_play(&v, &base))
                    .map(|v| v.to_string().into_bytes())
            }
            kinds::DOWNLOAD => self
                .request_download(from, &payload)
                .map(|v| v.to_string().into_bytes()),
            // A finished download's item as its lasting id (IDN Data names its path).
            kinds::JOB => self.job_state(&id()).map(|mut v| {
                // (The folder looked at only while the item isn't in the index: a program
                // that goes on asking had it walked whole each time.)
                if let Some(i) = v["item"].as_str().and_then(|path| server.id_at(path)) {
                    v["item"] = json!(i);
                }
                v.to_string().into_bytes()
            }),
            _ => return Reply::Unknown,
        };
        match r {
            Ok(b) => Reply::Ok(b),
            Err(e) => Reply::Error(e),
        }
    }

    /// A library item, fetched by a machine of the site (§N.26).
    fn file(&self, from: &Peer, id: &str, token: Option<&str>) -> Result<Option<PathBuf>, String> {
        // By its lasting id (`lib:<id>`): an archived item brought back first (answered
        // why not yet meanwhile: coming back, the bucket not answering).
        match self.server() {
            Some(s) => s.file_for(from, id, token),
            None => Ok(None),
        }
    }

    fn on_push(&self, from: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        // An upload into the library (v2).
        if offer.id.starts_with(lib::server::UPLOAD_PREFIX) {
            return self.server()?.on_push(from, offer);
        }
        let replace = offer.id.starts_with(REPLACE_PREFIX);
        if !(replace || offer.id.starts_with(ID_PREFIX)) || offer.size > MAX_FILE {
            return None;
        }
        let name = lib::safe_file_name(&offer.name)?;
        let dir = self.dir();
        if let Err(e) = make_dir(&dir) {
            idn_open_protocol::log::log(&format!(
                "media from {}: the media folder {}: {e}",
                from.name,
                dir.display()
            ));
            return None;
        }
        // One that would replace an item of the library is the library's to take: refused
        // for one that is protected or in the making, and the bytes it had are kept. (The
        // file was renamed over the item's, whatever the library said of it.)
        let over = match self.replaced_item(replace, &dir.join(&name)) {
            Ok(over) => over,
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "media from {}: {name} not replaced: {e}",
                    from.name
                ));
                return None;
            }
        };
        // (Replacing: the new file comes in as NAME.part and is renamed over the old one
        // only once complete and its SHA-256 checked; a failed transfer leaves it.)
        // (Not replacing: one that takes the name while this one comes in is left as it is,
        // and this one ends with `in_use`.)
        // The name picked and noted under one hold of the transfers: not one another
        // transfer is still coming in under (two machines' files of one name wrote into
        // one .part). The same offer resumed keeps its own.
        let done = Arc::new(AtomicU64::new(0));
        let (inner, over) = {
            let mut l = self.transfers.lock_ok();
            let busy = |p: &Path| {
                let f = p.file_name().map(|f| f.to_string_lossy());
                l.iter().any(|t| {
                    t.way == "in"
                        && t.state == "receiving"
                        && !(t.peer_fp == from.fingerprint && t.id == offer.id)
                        && f.as_deref() == Some(t.file.as_str())
                })
            };
            let path = target_with(&dir, &name, replace, &busy);
            // (Only the file it was asked to replace, which is there now.)
            let replaces = replace && std::fs::symlink_metadata(&path).is_ok();
            let file = path.file_name()?.to_string_lossy().into_owned();
            let over = match over.filter(|_| path == dir.join(&name)) {
                Some((library, item)) => Some(Over {
                    file: library.pushed_place(from, offer).ok()?,
                    library: Arc::downgrade(&library),
                    item,
                    by: from.name.clone(),
                }),
                None => None,
            };
            let replaces = replaces || over.is_some();
            let path = over.as_ref().map_or(path, |o| o.file.clone());
            // (What it holds already, from a push cut before, needs no more room.)
            let mut part = path.clone().into_os_string();
            part.push(".part");
            let held = std::fs::symlink_metadata(&part).map_or(0, |m| m.len());
            let free = idn_open_protocol::diag::free_room(&dir);
            if let Err(e) = lib::server::room_for(free, offer.size.saturating_sub(held)) {
                idn_open_protocol::log::log(&format!("media from {}: {name}: {e}", from.name));
                return None;
            }
            l.push_back(Transfer {
                way: "in",
                id: offer.id.clone(),
                peer: from.name.clone(),
                peer_fp: from.fingerprint.clone(),
                file,
                size: offer.size,
                done: done.clone(),
                state: "receiving".into(),
                at: idn_common::epoch::secs(),
            });
            drop_ended(&mut l);
            let inner = if replaces {
                PathSink::new(path)
            } else {
                PathSink::new_file(path)
            };
            (inner, over)
        };
        Some(Box::new(Counting {
            inner,
            done,
            media: self.me.clone(),
            finished: false,
            over,
            unlooked: 0,
            dir,
        }))
    }

    /// A file this Node offered, fetched by the box it went to (§N.25: "sent").
    fn on_served(&self, to: &Peer, id: &str, served: Served) {
        if id.starts_with(ID_PREFIX) || id.starts_with(REPLACE_PREFIX) {
            self.served(to, id, served);
        } else if let Some(s) = self.server() {
            // (An item being fetched isn't archived meanwhile.)
            s.note_reading(id);
        }
    }

    fn on_received(&self, from: &Peer, offer: &FileInfo, result: io::Result<()>) {
        if offer.id.starts_with(lib::server::UPLOAD_PREFIX) {
            if let Some(s) = self.server() {
                s.on_received(offer, result);
            }
            return;
        }
        self.set_state(
            &from.name,
            &offer.id,
            match result {
                Ok(()) => "received".into(),
                Err(e) => format!("failed: {e}"),
            },
        );
    }
}

impl Media {
    /// The library and its item whose file is `at`, when a push is to replace it (`replace`)
    /// and may: why not otherwise. `None`: no item's file, or no library here.
    fn replaced_item(&self, replace: bool, at: &Path) -> Result<Option<ItemOver>, String> {
        let plain = std::fs::symlink_metadata(at).is_ok_and(|m| m.file_type().is_file());
        if !replace || !plain || !self.library() {
            return Ok(None);
        }
        let library = self.server().ok_or("the library isn't open")?;
        // (By the name the disk has for it: where capitals don't count, the one offered may
        // be written otherwise.)
        let real = std::fs::canonicalize(at).map_err(|e| e.to_string())?;
        let Some(name) = real.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return Ok(None);
        };
        match library.pushed_over(&name) {
            Some(r) => r.map(|item| Some((library, item))),
            None => Ok(None),
        }
    }
}

/// An item a push is to replace: its library and its id.
type ItemOver = (Arc<lib::server::LibraryServer>, String);

/// The downloads in `dir` asked for and not started: `N.json` without `N.state`.
fn waiting_downloads(dir: &Path) -> io::Result<usize> {
    let mut asked = std::collections::HashSet::new();
    let mut started = Vec::new();
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(job) = name.strip_suffix(".json") {
            asked.insert(job.to_owned());
        } else if let Some(job) = name.strip_suffix(".state") {
            started.push(job.to_owned());
        }
    }
    Ok(asked.len() - started.iter().filter(|j| asked.contains(*j)).count())
}

/// Whether `url`'s host is neither this machine (`localhost`, a loopback or unspecified
/// address, an address held here) nor link-local. A host name is looked up and every
/// address it gives must pass: IDN Data's yt-dlp makes its own lookup.
/// A name that doesn't resolve is refused.
fn public_host(url: &str) -> bool {
    public_host_with(
        url,
        idn_common::net::resolve_with_default,
        idn_common::net::elsewhere,
    )
}

fn public_host_with(
    url: &str,
    resolve: impl Fn(&str, u16) -> io::Result<Vec<std::net::SocketAddr>>,
    here_ok: fn(std::net::IpAddr) -> bool,
) -> bool {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit_once('@').map_or(auth, |x| x.1);
    let host = idn_web::split_host(auth).0.trim_end_matches('.');
    if host.is_empty() || idn_web::is_loopback_name(host) {
        return false;
    }
    // A port that isn't one (`host:x`): not read as public (fail closed; an empty port,
    // `127.0.0.1:`, is the default one and already split off).
    if host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err() {
        return false;
    }
    let ok = |ip: std::net::IpAddr| idn_common::net::may_be_elsewhere(ip) && here_ok(ip);
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ok(ip),
        Err(_) => {
            let port = if scheme.eq_ignore_ascii_case("https") {
                443
            } else {
                80
            };
            resolve(auth, port)
                .is_ok_and(|list| !list.is_empty() && list.iter().all(|a| ok(a.ip())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_name_no_local_host() {
        for u in [
            "http://127.0.0.1:29214/api/v1/state",
            "http://localhost/x",
            "https://[::1]/x",
            "http://0.0.0.0/",
            "http://169.254.1.1/",
            "http://user@127.0.0.2:80/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            assert!(!public_host(u), "{u}");
        }
        for u in [
            "https://www.youtube.com/watch?v=x",
            "http://10.0.0.5/a.mp4",
            "http://[2001:db8::1]/a",
        ] {
            assert!(public_host_with(u, fake_dns, |_| true), "{u}");
        }
        // Names: every address they give is checked.
        for u in [
            "http://sneaky.example/x",
            "http://split.example:8080/",
            "http://gone.example/",
        ] {
            assert!(!public_host_with(u, fake_dns, |_| true), "{u}");
        }
        // An address this machine holds.
        assert!(!public_host_with("http://10.0.0.5/a.mp4", fake_dns, |ip| {
            ip != std::net::IpAddr::from([10, 0, 0, 5])
        }));
    }

    fn fake_dns(h: &str, port: u16) -> io::Result<Vec<std::net::SocketAddr>> {
        let (name, given) = idn_common::net::split_host(h);
        let port = given.unwrap_or(port);
        let at = |ip: [u8; 4]| std::net::SocketAddr::from((ip, port));
        match name {
            "www.youtube.com" => Ok(vec![at([192, 0, 2, 10])]),
            "sneaky.example" => Ok(vec![at([127, 0, 0, 1])]),
            "split.example" => Ok(vec![at([192, 0, 2, 11]), at([169, 254, 0, 9])]),
            _ => Err(io::Error::other("no such name")),
        }
    }

    #[test]
    fn names_are_kept_safe_and_never_overwrite() {
        let safe = lib::safe_file_name;
        assert_eq!(safe("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(
            safe(r"C:\x\Song: live?.mp4").as_deref(),
            Some("Song_ live_.mp4")
        );
        assert_eq!(safe(".hidden"), None);
        assert_eq!(safe(".."), None);
        assert_eq!(safe("v.mp4.part"), None);
        assert_eq!(safe("a. . "), Some("a".into()));
        let tmp = idn_common::testing::TempDir::new("idn-media-test");
        let dir = tmp.path();
        assert_eq!(place(dir, "v.mp4"), dir.join("v.mp4"));
        std::fs::write(dir.join("v.mp4"), b"x").unwrap();
        assert_eq!(place(dir, "v.mp4"), dir.join("v (2).mp4"));
        // Replacing: over the finished file of the name; without, beside it.
        assert_eq!(target(dir, "v.mp4", true), dir.join("v.mp4"));
        assert_eq!(target(dir, "v.mp4", false), dir.join("v (2).mp4"));
        assert_eq!(target(dir, "new.mp4", true), dir.join("new.mp4"));
        // Never over a folder (or a link) of the name: beside it.
        std::fs::create_dir_all(dir.join("f.mp4")).unwrap();
        assert_eq!(target(dir, "f.mp4", true), dir.join("f (2).mp4"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("v.mp4"), dir.join("l.mp4")).unwrap();
            assert_eq!(target(dir, "l.mp4", true), dir.join("l (2).mp4"));
        }
        // The new file replaces the old only once complete and checked: a failed one
        // leaves it; a resumed one (its .part kept) finishes over it.
        let new: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
        let src = dir.join("source.bin");
        std::fs::write(&src, &new).unwrap();
        let info = FileInfo {
            id: format!("{REPLACE_PREFIX}1-v.mp4"),
            name: "v.mp4".into(),
            size: new.len() as u64,
            version: lib::index::sha256_of(&src, 0).unwrap(),
        };
        let mut s = PathSink::new(target(dir, "v.mp4", true));
        s.begin(&info).unwrap();
        s.write(&new[..40_000]).unwrap();
        assert_eq!(
            std::fs::read(dir.join("v.mp4")).unwrap(),
            b"x",
            "the old one stays"
        );
        drop(s);
        let mut s = PathSink::new(target(dir, "v.mp4", true));
        assert_eq!(s.held().unwrap(), Some((40_000, info.version.clone())));
        s.write(&new[40_000..]).unwrap();
        let bad = FileInfo {
            version: "0".repeat(64),
            ..info.clone()
        };
        assert!(s.finish(&bad).is_err());
        assert_eq!(
            std::fs::read(dir.join("v.mp4")).unwrap(),
            b"x",
            "a bad one: kept"
        );
        let mut s = PathSink::new(target(dir, "v.mp4", true));
        s.begin(&info).unwrap();
        s.write(&new).unwrap();
        s.finish(&info).unwrap();
        assert_eq!(std::fs::read(dir.join("v.mp4")).unwrap(), new);
        assert!(!dir.join("v (2).mp4").exists());
        assert!(inside(dir, &dir.join("v.mp4")));
        assert!(!inside(dir, &dir.join("../v.mp4")));
        assert!(!inside(dir, dir));
        assert!(!inside(dir, Path::new("/etc/hostname")));
        assert!(!inside(dir, Path::new("v.mp4")), "relative: refused");
    }

    /// Downloads asked for wait up to the limit; one started makes room.
    #[test]
    fn downloads_waiting_are_limited() {
        let tmp = idn_common::testing::TempDir::new("idn-media-waiting");
        let m = Media::new(
            tmp.path().to_path_buf(),
            Storage::at(&tmp.path().join("state")),
        );
        let from = Peer {
            fingerprint: "fp".into(),
            name: "app".into(),
            kind: "app".into(),
        };
        let ask = || m.request_download(&from, br#"{"url": "http://198.51.100.7/a.mp4"}"#);
        ask().unwrap();
        let dir = tmp.path().join(lib::META_DIR).join("requests");
        for i in 1..MAX_WAITING {
            std::fs::write(dir.join(format!("{i}.json")), "{}").unwrap();
        }
        assert_eq!(waiting_downloads(&dir).unwrap(), MAX_WAITING);
        let e = ask().unwrap_err();
        assert!(e.contains("wait to be started"), "{e}");
        std::fs::write(dir.join("1.state"), "{}").unwrap();
        // (A state whose request went counts for nothing.)
        std::fs::write(dir.join("0.state"), "{}").unwrap();
        ask().unwrap();
        assert!(ask().is_err());
    }

    /// An index that doesn't open isn't tried again at once, until the library is turned on.
    #[test]
    fn an_index_that_doesnt_open_is_tried_again_later() {
        let tmp = idn_common::testing::TempDir::new("idn-media-unopened");
        std::fs::create_dir_all(tmp.path()).unwrap();
        // (A file where the folder should be.)
        let dir = tmp.path().join("media");
        std::fs::write(&dir, b"x").unwrap();
        let m = Media::new(dir.clone(), Storage::at(&tmp.path().join("state")));
        assert!(m.index().is_none());
        std::fs::remove_file(&dir).unwrap();
        assert!(m.index().is_none(), "not tried again yet");
        assert!(!dir.exists());
        m.set_library(true, "Booth", "127.0.0.1");
        assert!(m.index().is_some());
    }

    /// Stopped, the library ends a long request under way, also one that holds an index let
    /// go of since (the library turned off); it isn't opened again, and its folder is free.
    #[test]
    fn a_stop_ends_the_librarys_long_requests() {
        for turned_off in [false, true] {
            let tmp = idn_common::testing::TempDir::new("idn-media-stop");
            let dir = tmp.path().join("media");
            let m = Media::new(dir.clone(), Storage::at(&tmp.path().join("state")));
            m.set_library(true, "Booth", "127.0.0.1");
            // (Its bytes take minutes to read, and no room on the disk.)
            let big = tmp.path().join("Big.mp4");
            std::fs::File::create(&big)
                .unwrap()
                .set_len(1 << 38)
                .unwrap();
            let import = std::thread::spawn({
                let (s, big) = (m.index().unwrap(), big.clone());
                move || s.import(&big, "", true).map(|e| e.path)
            });
            std::thread::sleep(Duration::from_millis(300));
            assert!(!import.is_finished());
            if turned_off {
                m.set_library(false, "Booth", "127.0.0.1");
            }
            let from = Instant::now();
            m.stop();
            m.stop();
            let e = import.join().unwrap().unwrap_err();
            assert!(from.elapsed() < Duration::from_secs(10));
            assert!(
                e.to_string().contains(idn_common::code::LIBRARY_CLOSING),
                "{e}"
            );
            assert!(m.index().is_none(), "not opened again");
            let again = lib::server::LibraryServer::open(&dir, "Booth").unwrap();
            again.close().unwrap();
        }
    }

    /// The list drops what has ended, never a file still coming in: a later one of its name
    /// goes beside it, however many transfers came between.
    #[test]
    fn a_file_still_coming_in_stays_in_the_list() {
        let tmp = idn_common::testing::TempDir::new("idn-media-kept");
        let m = Media::new(
            tmp.path().to_path_buf(),
            Storage::at(&tmp.path().join("state")),
        );
        let peer = |n: &str| Peer {
            fingerprint: format!("fp-{n}"),
            name: n.into(),
            kind: "app".into(),
        };
        let offer = |id: &str, name: &str| FileInfo {
            id: format!("{ID_PREFIX}{id}"),
            name: name.into(),
            size: 10,
            version: "ab".repeat(32),
        };
        let first = m.on_push(&peer("a"), &offer("1", "intro.mp4")).unwrap();
        for i in 0..KEPT {
            // (Ended at once: marked interrupted.)
            drop(m.on_push(&peer("b"), &offer(&format!("b{i}"), &format!("{i}.mp4"))));
            m.note(Transfer {
                way: "out",
                id: format!("{ID_PREFIX}o{i}"),
                peer: "c".into(),
                peer_fp: "fp-c".into(),
                file: format!("o{i}.mp4"),
                size: 1,
                done: Arc::default(),
                state: "offered".into(),
                at: 0,
            });
        }
        let t = m.transfers();
        assert_eq!(t.len(), KEPT);
        assert_eq!(
            (t[KEPT - 1].file.as_str(), t[KEPT - 1].state.as_str()),
            ("intro.mp4", "receiving")
        );
        let second = m.on_push(&peer("d"), &offer("2", "intro.mp4")).unwrap();
        assert_eq!(m.transfers()[0].file, "intro (2).mp4");
        drop((first, second));
    }

    /// A file pushed over an item of the library goes through the library: refused for a
    /// protected item (also one protected while the file came), else the bytes it had are kept
    /// as a version. One bigger than the room on the disk is refused.
    #[test]
    fn a_push_over_an_item_asks_the_library() {
        let tmp = idn_common::testing::TempDir::new("idn-media-over");
        let dir = tmp.path().join("media");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("v.mp4"), b"the old bytes").unwrap();
        let m = Media::new(dir.clone(), Storage::at(&tmp.path().join("state")));
        m.set_library(true, "Booth", "127.0.0.1");
        let s = m.index().unwrap();
        let id = s.id_at("v.mp4").unwrap();
        let from = Peer {
            fingerprint: "fp-a".into(),
            name: "a".into(),
            kind: "app".into(),
        };
        let new = b"the new bytes, more of them";
        let offer = |id: &str| FileInfo {
            id: format!("{REPLACE_PREFIX}{id}"),
            name: "v.mp4".into(),
            size: new.len() as u64,
            version: idn_open_protocol::hash::sha256_hex(new),
        };
        let push = |id: &str, between: &dyn Fn()| -> io::Result<()> {
            let info = offer(id);
            let mut sink = m
                .on_push(&from, &info)
                .ok_or_else(|| io::Error::other("refused"))?;
            sink.begin(&info)?;
            sink.write(new)?;
            between();
            sink.finish(&info)
        };
        let has = || std::fs::read(dir.join("v.mp4")).unwrap();
        s.protect(&id, true, "ann").unwrap();
        assert!(push("1", &|| ()).is_err());
        assert_eq!(has(), b"the old bytes");
        s.protect(&id, false, "ann").unwrap();
        let protect = || drop(s.protect(&id, true, "ann").unwrap());
        assert!(push("2", &protect).is_err());
        assert_eq!(has(), b"the old bytes");
        s.protect(&id, false, "ann").unwrap();
        push("3", &|| ()).unwrap();
        assert_eq!(has(), new);
        assert_eq!(s.id_at("v.mp4").as_deref(), Some(id.as_str()));
        let kept = s.local(&json!({"op": "replaced", "of": id})).unwrap();
        assert!(kept.to_string().contains("\"file\":true"), "{kept}");
        let (free, _) = idn_open_protocol::diag::free_space(&dir).unwrap();
        for prefix in [REPLACE_PREFIX, ID_PREFIX] {
            let big = FileInfo {
                id: format!("{prefix}4"),
                size: free.min(MAX_FILE),
                ..offer("4")
            };
            // (On a disk with more room than the biggest file, that one is taken.)
            if free < MAX_FILE {
                assert!(m.on_push(&from, &big).is_none());
            }
        }
    }

    /// A file that takes the name while a pushed one comes in stays as it is: the transfer ends
    /// with `in_use`, and sent again it goes beside it.
    #[test]
    fn a_push_never_replaces_a_file_that_came_meanwhile() {
        let tmp = idn_common::testing::TempDir::new("idn-media-meanwhile");
        let dir = tmp.path().join("media");
        let m = Media::new(dir.clone(), Storage::at(&tmp.path().join("state")));
        let from = Peer {
            fingerprint: "fp-a".into(),
            name: "a".into(),
            kind: "app".into(),
        };
        let sent = b"the bytes sent";
        let info = |prefix: &str| FileInfo {
            id: format!("{prefix}1"),
            name: "clip.mp4".into(),
            size: sent.len() as u64,
            version: idn_open_protocol::hash::sha256_hex(sent),
        };
        let push = |prefix: &str, between: &dyn Fn()| -> io::Result<()> {
            let info = info(prefix);
            let mut sink = m
                .on_push(&from, &info)
                .ok_or_else(|| io::Error::other("refused"))?;
            sink.begin(&info)?;
            sink.write(sent)?;
            between();
            sink.finish(&info)
        };
        let clip = dir.join("clip.mp4");
        for prefix in [ID_PREFIX, REPLACE_PREFIX] {
            let e = push(prefix, &|| std::fs::write(&clip, b"another").unwrap()).unwrap_err();
            assert_eq!(
                idn_common::code::code_of(&e),
                idn_common::code::Code::InUse,
                "{e}"
            );
            assert_eq!(std::fs::read(&clip).unwrap(), b"another");
            assert!(!dir.join("clip.mp4.part").exists());
            std::fs::remove_file(&clip).unwrap();
        }
        std::fs::write(&clip, b"another").unwrap();
        push(ID_PREFIX, &|| ()).unwrap();
        assert_eq!(std::fs::read(&clip).unwrap(), b"another");
        assert_eq!(std::fs::read(dir.join("clip (2).mp4")).unwrap(), sent);
        // Asked to replace the one that is there: it does.
        push(REPLACE_PREFIX, &|| ()).unwrap();
        assert_eq!(std::fs::read(&clip).unwrap(), sent);
    }

    /// Two machines' files of one name coming in at once go to two files; an offer
    /// resumed keeps its own, and the old attempt's end marks only itself.
    #[test]
    fn transfers_in_flight_keep_their_own_names_and_states() {
        let tmp = idn_common::testing::TempDir::new("idn-media-inflight");
        let m = Media::new(
            tmp.path().to_path_buf(),
            Storage::at(&tmp.path().join("state")),
        );
        let peer = |n: &str| Peer {
            fingerprint: format!("fp-{n}"),
            name: n.into(),
            kind: "app".into(),
        };
        let offer = |id: &str| FileInfo {
            id: format!("{ID_PREFIX}{id}"),
            name: "intro.mp4".into(),
            size: 10,
            version: "ab".repeat(32),
        };
        let a = m.on_push(&peer("a"), &offer("1-intro.mp4")).unwrap();
        let b = m.on_push(&peer("b"), &offer("2-intro.mp4")).unwrap();
        let files: Vec<String> = m.transfers().iter().map(|t| t.file.clone()).collect();
        assert_eq!(files, ["intro (2).mp4", "intro.mp4"]);
        // A's offer again (its link dropped and came back): its own name.
        let a2 = m.on_push(&peer("a"), &offer("1-intro.mp4")).unwrap();
        drop(a);
        let t = m.transfers();
        assert_eq!(
            (t[0].file.as_str(), t[0].state.as_str()),
            ("intro.mp4", "receiving")
        );
        assert_eq!(t[2].state, "failed: interrupted");
        drop((a2, b));
    }
}
