//! The link in-process, for a program hosting the Node without the local API
//! (idn-link.md §L.9.1, idn-node.md §N.44.1): what the local API offers the machine's
//! programs (§N.46), as calls. [`crate::host::Handle::link`] gives it.
//!
//! The link starts on a thread of its own after the Node (`crate::link::service::start`):
//! until it has, the calls answer `NotConnected` ("the link isn't started yet", and why
//! once a try failed: it is tried again until it starts), and once the Node has stopped the
//! code `not_running` (try no more). The calls that wait (`enrol`, `request`, `send_*`) block: from async code, run them with
//! `spawn_blocking`.

use crate::link::client::{Command, LinkClient, Status};
use crate::link::service::Slot;
use crate::refused::Code;
use idn_common::sync::LockOk as _;
pub use idn_link::Value;
use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// The commands the Site Manager sends the machine's program, shared by the handle's
/// clones: answered "unknown" at once until the host first asks for one
/// ([`LinkHandle::next_command`]; `taking`), queued for it after that.
pub(crate) struct HostQueue {
    pub(crate) rx: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Command>>,
    pub(crate) taking: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) type HostCommands = Arc<HostQueue>;

/// The running link of a hosted Node ([`crate::host::Handle::link`]). Cheap to clone;
/// it doesn't keep the link running (the Node's stop ends it).
#[derive(Clone)]
pub struct LinkHandle(pub(crate) Weak<Mutex<Slot>>);

impl std::fmt::Debug for LinkHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkHandle").finish_non_exhaustive()
    }
}

fn not_running() -> io::Error {
    Code::NotRunning.io("the link isn't running (the Node stopped)")
}

/// The site's media library over `client`'s link ([`LinkHandle::library`], for a program
/// that runs the link client itself). The library keeps the client.
pub fn library_on(client: &LinkClient, timeout: Duration) -> io::Result<idn_library::Library> {
    let client = client.clone();
    library_with(move || Ok(client.clone()), timeout)
}

/// [`LinkHandle::serve_library`] on `client` (for a program that runs the link client
/// itself).
pub fn serve_library_on(
    client: &LinkClient,
    library: &Arc<idn_library::server::LibraryServer>,
) -> io::Result<()> {
    use idn_library::stream::{SERVICE, WithTimeout};
    use idn_link::stream::{Blocking, Class};
    let library = Arc::downgrade(library);
    client.streams().serve(SERVICE, Class::Normal, move |inc| {
        let Some(library) = library.upgrade() else {
            return;
        };
        // Who opened it: the machine the Site Manager relayed it from, as its link
        // there says; else who is signed in at the Site Manager, as that says. (Neither:
        // nobody known, and nothing kept or held here is theirs.)
        let from = match (inc.from_machine(), inc.from_user()) {
            (Some((fingerprint, name)), _) => idn_open_protocol::channel::Peer {
                fingerprint,
                name,
                kind: "app".into(),
            },
            (None, Some((user, role))) => idn_library::server::site_user(&user, &role),
            (None, None) => idn_open_protocol::channel::Peer {
                fingerprint: String::new(),
                name: "Site Manager".into(),
                kind: "app".into(),
            },
        };
        let rt = crate::link::client::runtime().handle().clone();
        let rt2 = rt.clone();
        rt.spawn_blocking(move || {
            let mut s = WithTimeout(Blocking::new(inc.stream, rt2), Blocking::set_read_timeout);
            if let Err(e) = library.serve_stream(&from, &mut s)
                && e.kind() != io::ErrorKind::UnexpectedEof
            {
                idn_open_protocol::log::log(&format!(
                    "library: a stream from {} ended: {e}",
                    from.name
                ));
            }
            s.0.close();
        });
    })
}

fn library_with(
    client: impl Fn() -> io::Result<LinkClient> + Send + Sync + 'static,
    timeout: Duration,
) -> io::Result<idn_library::Library> {
    use idn_library::stream::{LibraryStream, SERVICE, WithTimeout};
    use idn_link::stream::{Blocking, Class};
    let dial = move |bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
        let client = client()?;
        let class = if bulk { Class::Bulk } else { Class::Normal };
        let rt = crate::link::client::runtime().handle().clone();
        let stream = rt.block_on(async move { client.open_stream(SERVICE, class).await })?;
        Ok(Box::new(WithTimeout(
            Blocking::new(stream, rt),
            Blocking::set_read_timeout,
        )))
    };
    idn_library::Library::over(dial, timeout)
}

/// The link of `slot` isn't started yet; why, when a try failed. The Node stopped: that.
fn not_started(slot: &Slot) -> io::Error {
    if slot.stopped {
        return not_running();
    }
    match &slot.why_not {
        None => Code::NoLink.io("the link isn't started yet"),
        Some(why) => Code::NoLink.io(format!(
            "the link isn't started yet: {why}; it is tried again"
        )),
    }
}

impl LinkHandle {
    /// The link client, once started.
    pub(crate) fn client(&self) -> io::Result<LinkClient> {
        let slot = self.0.upgrade().ok_or_else(not_running)?;
        let g = slot.lock_ok();
        g.started
            .as_ref()
            .map(|s| s.client().clone())
            .ok_or_else(|| not_started(&g))
    }

    /// The link client without keeping it alive, once started: gone (its `upgrade`
    /// `None`) some moments after the Node stopped. For tests of stopping.
    #[doc(hidden)]
    pub fn weak_client(&self) -> io::Result<crate::link::client::WeakLinkClient> {
        self.client().map(|c| c.downgrade())
    }

    /// Why the link hasn't started, while it is tried again; `None` once it has, before the
    /// first try ended, and after the Node stopped.
    pub(crate) fn why_not_started(&self) -> Option<String> {
        self.0.upgrade()?.lock_ok().why_not.clone()
    }

    /// Why the local API doesn't answer; `None` while it does (or there is to be none).
    pub(crate) fn local_api_down(&self) -> Option<String> {
        let slot = self.0.upgrade()?;
        let down = slot.lock_ok().started.as_ref()?.api_down();
        down.lock_ok().clone()
    }

    /// The modules read their settings files again: now, or as soon as the link has
    /// started. (Not under the slot's lock: a reload reads files and stops modules.)
    pub(crate) fn reload_modules(&self) {
        let Some(slot) = self.0.upgrade() else {
            return;
        };
        let modules = {
            let mut g = slot.lock_ok();
            let modules = g.started.as_ref().map(|s| s.modules());
            g.settings_read |= modules.is_none();
            modules
        };
        if let Some(m) = modules {
            m.reload();
        }
    }

    /// The commands for the host, once started.
    fn commands(&self) -> io::Result<HostCommands> {
        let slot = self.0.upgrade().ok_or_else(not_running)?;
        let g = slot.lock_ok();
        let s = g.started.as_ref().ok_or_else(|| not_started(&g))?;
        s.host_commands()
            .ok_or_else(|| Code::Conflict.io("the Site Manager's commands go to the local API"))
    }

    /// What the link is doing: joined, connected, its transport, the outbox (as the local
    /// API's `GET /status`).
    pub fn status(&self) -> io::Result<Status> {
        Ok(self.client()?.status())
    }

    /// Joins a site with an enrolment token (`IDNJ1-…`, idn-site-manager.md §SM.4.4),
    /// as `POST /join`: refused (`PermissionDenied`) while the site lock holds this
    /// machine. Blocks until the Site Manager answered.
    pub fn enrol(&self, token: &str) -> io::Result<Status> {
        self.client()?.enrol(token)
    }

    /// Leaves the link's site.
    pub fn leave(&self) -> io::Result<()> {
        self.client()?.leave()
    }

    /// Queues a message for the Site Manager (store and forward, idn-link.md §L.6.3):
    /// its id once it is on disk.
    pub fn send_message(&self, kind: &str, payload: Vec<u8>) -> io::Result<String> {
        self.client()?.send(kind, payload)
    }

    /// Queues values (name, value, time, quality; idn-link.md §L.6.2).
    pub fn send_values(&self, values: &[Value]) -> io::Result<String> {
        self.client()?.send_values(values)
    }

    /// Offers the Site Manager a file of `bytes` named `name` (idn-link.md §L.9.2): up to
    /// 64 KiB inside its item, larger kept in the state folder and fetched by the Site
    /// Manager in the background. Its id once on disk.
    pub fn send_file(&self, name: &str, bytes: Vec<u8>) -> io::Result<String> {
        let c = self.client()?;
        c.files().offer_bytes(&c, name, bytes)
    }

    /// Offers the file at `path` (copied into the state folder first, so it may change
    /// or go afterwards), named `name`. Blocks while it is copied and hashed.
    pub fn send_file_path(&self, path: &std::path::Path, name: &str) -> io::Result<String> {
        let c = self.client()?;
        c.files().offer_path(&c, path, name)
    }

    /// The files the Site Manager sent this machine, whole and checked, oldest first.
    pub fn files(&self) -> io::Result<Vec<idn_link::files::FileInfo>> {
        Ok(self.client()?.files().list())
    }

    /// Where a file the Site Manager sent is (`None`: no such file).
    pub fn file_path(&self, id: &str) -> io::Result<Option<std::path::PathBuf>> {
        Ok(self.client()?.files().get(id).map(|(p, _)| p))
    }

    /// Deletes a file the Site Manager sent; whether it was there.
    pub fn delete_file(&self, id: &str) -> io::Result<bool> {
        self.client()?.files().delete(id)
    }

    /// Each file the Site Manager sends from now on, once whole and checked.
    pub fn file_events(
        &self,
    ) -> io::Result<tokio::sync::broadcast::Receiver<idn_link::files::FileInfo>> {
        Ok(self.client()?.files().events())
    }

    /// Asks the Site Manager's application and waits for its answer, up to `timeout`:
    /// `(ok, payload)`. Not queued: the link must be up.
    pub fn request(
        &self,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(bool, Vec<u8>)> {
        self.client()?.request(kind, payload, timeout)
    }

    /// The next command from the Site Manager for this program, waiting up to `wait`
    /// (`None`: none came). Answer it with [`Command::answer`] in time
    /// (`crate::link::client::ANSWER_TIMEOUT`); one given up on meanwhile is skipped.
    /// Until the first call the Site Manager's commands for the program are answered
    /// "unknown" (a host that never takes them leaves none waiting); from it on they
    /// queue here.
    pub async fn next_command(&self, wait: Duration) -> io::Result<Option<Command>> {
        let commands = self.commands()?;
        commands
            .taking
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // The wait counted from here, the turn behind another caller's included (it waited
        // that caller's whole wait first).
        let deadline = tokio::time::Instant::now() + wait;
        let Ok(mut rx) = tokio::time::timeout_at(deadline, commands.rx.lock()).await else {
            return Ok(None);
        };
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(c)) if c.given_up() => continue,
                Ok(Some(c)) => return Ok(Some(c)),
                Ok(None) => return Err(not_running()),
                Err(_) => return Ok(None),
            }
        }
    }

    /// Opens a site service over the link (idn-link.md §L.9.3): raw bytes both ways until
    /// either side ends. `NotConnected` while the link is down; `NotFound`, no such
    /// service; `PermissionDenied`, refused (the machine's tags, too many streams);
    /// `ConnectionRefused`, the service's target unreachable. Both sides send in `class`
    /// (realtime before normal before bulk on the link).
    pub async fn open_stream(
        &self,
        service: &str,
        class: idn_link::stream::Class,
    ) -> io::Result<idn_link::stream::LinkStream> {
        let client = self.client()?;
        let service = service.to_owned();
        // (On the link's runtime: the stream's idle timer is that runtime's.)
        crate::link::client::runtime()
            .spawn(async move { client.open_stream(&service, class).await })
            .await
            .map_err(io::Error::other)?
    }

    /// The site's media library over the link (§E.12.11.2): for a machine that reaches its
    /// site by the link alone, where the Site Manager's program serves its library there.
    /// The same [`idn_library::Library`] as on the site's network (the catalog, changes,
    /// fetches, uploads; a `Cache` on it), but [`idn_library::Library::link`]. Asked
    /// whether it answers within `timeout`; `NotConnected` while the link is down. Its
    /// calls block: from async code, run them with `spawn_blocking`.
    pub fn library(&self, timeout: Duration) -> io::Result<idn_library::Library> {
        let me = self.clone();
        library_with(move || me.client(), timeout)
    }

    /// Serves `library` to the site over this machine's link (§E.12.11.2), for a site
    /// whose library is on this machine and not with its Site Manager: the Site Manager's
    /// program points the site's library here (`SiteManager::serve_library_on`), and the
    /// machines off site reach it through the Site Manager. The library isn't kept open by
    /// this. The link must have started (`NotConnected` until then).
    pub fn serve_library(
        &self,
        library: &Arc<idn_library::server::LibraryServer>,
    ) -> io::Result<()> {
        serve_library_on(&self.client()?, library)
    }

    /// Serves `name` in-process (idn-link.md §L.9.3): each stream the site opens to it goes
    /// to `handler`, with the bytes and, for one relayed from another machine, who opened
    /// it ([`crate::link::streams::Incoming::from_machine`]). Kept while the link runs; the link
    /// must have started (`NotConnected` until then). Its side of each stream is sent in
    /// `class`, unless the opener asked for another.
    pub fn serve_streams(
        &self,
        name: &str,
        class: idn_link::stream::Class,
        handler: impl Fn(crate::link::streams::Incoming) + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.client()?.streams().serve(name, class, handler)
    }
}
