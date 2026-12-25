//! Finding a library in the site and asking its machine.

use super::*;
use idn_open_protocol::channel::FileInfo;

/// Answers nothing: a program's channel only reaches out.
pub(super) struct Quiet;
impl Handler for Quiet {}

/// A library in the site ([`Library::list`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LibraryInfo {
    /// The library's own name: the one its host gave (`LibraryServer::open(dir, "MyLibrary")`),
    /// else its machine's.
    pub name: String,
    /// The machine serving it: its name in the site.
    pub machine: String,
    /// The machine serving it: its fingerprint ([`Library::find_on`]).
    pub fingerprint: String,
    /// How many items it has.
    pub items: u64,
    /// Media library v2 (lasting ids, changes, uploads; §E.12.11.1).
    pub v2: bool,
}

/// How a [`Library`] reaches its machine.
pub(super) enum Way {
    /// The site's channel to the machine (on its network).
    Channel(Arc<Channel>),
    /// Streams of the caller's ([`Library::over`]): the machine link, for a machine off
    /// site.
    Streams(stream::Streams),
}

impl Way {
    pub(super) fn request(
        &self,
        host: &str,
        kind: &str,
        payload: &[u8],
        timeout: Duration,
    ) -> io::Result<Reply> {
        match self {
            Way::Channel(c) => c.request(host, kind, payload, timeout),
            Way::Streams(s) => s.request(kind, payload, timeout),
        }
    }

    /// The file at `path` as upload `id` offers it. An error is this side's own: the file
    /// gone, or not readable.
    pub(super) fn describe(&self, id: &str, path: &Path) -> io::Result<FileInfo> {
        match self {
            Way::Channel(c) => c.file_info(id, path),
            Way::Streams(_) => stream::describe(id, path),
        }
    }

    /// The file at `path` pushed as `offer` ([`describe`](Self::describe)) to the library's
    /// machine `host`: its answer; an error when there was none.
    pub(super) fn push(&self, host: &str, offer: &FileInfo, path: &Path) -> io::Result<Reply> {
        match self {
            Way::Channel(c) => c.push(host, &offer.id, path, Duration::from_secs(10)),
            Way::Streams(s) => s.push(offer, path),
        }
    }
}

/// The site's library, as a program reaches it.
pub struct Library {
    pub(super) way: Way,
    /// The library machine's fingerprint and name.
    pub(super) host: String,
    pub(super) name: String,
    /// The administrator's site token changes to the folders and settings carry
    /// ([`set_admin_token`](Self::set_admin_token)).
    pub(super) admin_token: std::sync::Mutex<Option<String>>,
    /// How many times an upload cut part way is pushed again
    /// ([`set_upload_retries`](Self::set_upload_retries)).
    pub(super) upload_retries: AtomicU32,
}

impl Library {
    /// Finds the site's library (the first machine to answer, within `timeout`), with
    /// this machine's site membership (`Node::enrollment`, or a device's own). A site with
    /// more than one: [`find_named`](Self::find_named), [`find_on`](Self::find_on),
    /// [`list`](Self::list).
    pub fn find(enrollment: Arc<Enrollment>, timeout: Duration) -> io::Result<Library> {
        Self::find_where(enrollment, timeout, None, |_| true)
    }

    /// The library named `name` (its own name: "MyLibrary" for a host's
    /// `LibraryServer::open(dir, "MyLibrary")`, else its machine's), within `timeout`.
    pub fn find_named(
        enrollment: Arc<Enrollment>,
        name: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_where(enrollment, timeout, None, |i| i.name == name)
    }

    /// The library of the machine with fingerprint `fingerprint`, within `timeout`.
    pub fn find_on(
        enrollment: Arc<Enrollment>,
        fingerprint: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_where(enrollment, timeout, Some(fingerprint), |_| true)
    }

    /// [`find_named`](Self::find_named) over the program's own channel (one endpoint
    /// toward the library's machine instead of two; the library's requests need no
    /// handler on it). On a machine whose IDN Node holds the machine's endpoint, the
    /// program's channel is `client_only`.
    pub fn find_named_via(
        channel: Arc<Channel>,
        name: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_with(channel, Instant::now() + timeout, None, |i| i.name == name)
    }

    /// [`find_on`](Self::find_on) over the program's own channel
    /// ([`find_named_via`](Self::find_named_via)).
    pub fn find_on_via(
        channel: Arc<Channel>,
        fingerprint: &str,
        timeout: Duration,
    ) -> io::Result<Library> {
        Self::find_with(channel, Instant::now() + timeout, Some(fingerprint), |_| {
            true
        })
    }

    /// The library at the far end of the caller's own streams (the [`stream`] module): for
    /// a machine that reaches its site by the machine link alone, where the site serves
    /// its library as a link service ([`stream::SERVICE`]). `dial` opens one stream to
    /// that service for each operation. Asked whether it is a library within `timeout`.
    /// Everything works as over the channel but [`link`](Self::link), whose address is on
    /// the library's own network.
    pub fn over(dial: impl stream::Dial, timeout: Duration) -> io::Result<Library> {
        let way = Way::Streams(stream::Streams(Arc::new(dial)));
        match way.request("", kinds::HELLO, b"{}", timeout)? {
            Reply::Ok(b) => {
                let v: Value = serde_json::from_slice(&b).unwrap_or_default();
                Ok(Library {
                    way,
                    host: String::new(),
                    name: v["name"].as_str().unwrap_or("").to_owned(),
                    admin_token: std::sync::Mutex::new(None),
                    upload_retries: AtomicU32::new(UPLOAD_RETRIES),
                })
            }
            Reply::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no media library answers there",
            )),
        }
    }

    /// Every library in the site that answers within `timeout` (each machine asked once
    /// it is listed; at most 4 s for their answers once one has answered).
    pub fn list(enrollment: Arc<Enrollment>, timeout: Duration) -> io::Result<Vec<LibraryInfo>> {
        let end = Instant::now() + timeout;
        let channel = Self::channel(&enrollment, end)?;
        Self::list_via(channel, end.saturating_duration_since(Instant::now()))
    }

    /// [`list`](Self::list) over the program's own channel.
    pub fn list_via(channel: Arc<Channel>, timeout: Duration) -> io::Result<Vec<LibraryInfo>> {
        let end = Instant::now() + timeout;
        loop {
            let rx = Self::hellos(&channel, None);
            let mut out = Vec::new();
            let round = Instant::now() + Duration::from_secs(4);
            while let Ok(i) =
                rx.recv_timeout(round.min(end).saturating_duration_since(Instant::now()))
            {
                out.push(i);
            }
            if !out.is_empty() || Instant::now() >= end {
                out.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
                return Ok(out);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The membership's channel, once it has its site certificate.
    pub(super) fn channel(enrollment: &Arc<Enrollment>, end: Instant) -> io::Result<Arc<Channel>> {
        // The membership's site certificate comes a moment after a program connects to
        // its Node.
        while enrollment.creds().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        Channel::start(
            ChannelConfig {
                client_only: true,
                ..ChannelConfig::new(enrollment.clone())
            },
            Arc::new(Quiet),
        )
    }

    /// The site's machines (or only `only`) asked whether they serve a library: their
    /// answers as they come.
    pub(super) fn hellos(
        channel: &Arc<Channel>,
        only: Option<&str>,
    ) -> std::sync::mpsc::Receiver<LibraryInfo> {
        let (tx, rx) = std::sync::mpsc::channel();
        for d in channel
            .devices()
            .into_iter()
            .filter(|d| only.is_none_or(|f| d.fingerprint == f))
        {
            let (ch, tx) = (channel.clone(), tx.clone());
            std::thread::spawn(move || {
                let r = ch.request(&d.fingerprint, kinds::HELLO, b"{}", Duration::from_secs(3));
                if let Ok(Reply::Ok(b)) = r {
                    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
                    let _ = tx.send(LibraryInfo {
                        name: v["name"]
                            .as_str()
                            .filter(|n| !n.is_empty())
                            .unwrap_or(&d.name)
                            .to_owned(),
                        machine: d.name,
                        fingerprint: d.fingerprint,
                        items: v["items"].as_u64().unwrap_or(0),
                        v2: v["v"].as_u64().unwrap_or(1) >= 2,
                    });
                }
            });
        }
        rx
    }

    pub(super) fn find_where(
        enrollment: Arc<Enrollment>,
        timeout: Duration,
        only: Option<&str>,
        pick: impl Fn(&LibraryInfo) -> bool,
    ) -> io::Result<Library> {
        let end = Instant::now() + timeout;
        let channel = Self::channel(&enrollment, end)?;
        Self::find_with(channel, end, only, pick)
    }

    pub(super) fn find_with(
        channel: Arc<Channel>,
        end: Instant,
        only: Option<&str>,
        pick: impl Fn(&LibraryInfo) -> bool,
    ) -> io::Result<Library> {
        loop {
            let rx = Self::hellos(&channel, only);
            let round = Instant::now() + Duration::from_secs(4);
            while let Ok(i) =
                rx.recv_timeout(round.min(end).saturating_duration_since(Instant::now()))
            {
                if pick(&i) {
                    return Ok(Library {
                        way: Way::Channel(channel),
                        host: i.fingerprint,
                        name: i.machine,
                        admin_token: std::sync::Mutex::new(None),
                        upload_retries: AtomicU32::new(UPLOAD_RETRIES),
                    });
                }
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no such media library in the site",
                ));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The library machine's fingerprint ("" for one reached with [`over`](Self::over):
    /// the caller's streams say where it is).
    pub fn host_fingerprint(&self) -> &str {
        &self.host
    }

    /// The library machine's name (the library's own name for one reached with
    /// [`over`](Self::over)).
    pub fn host_name(&self) -> &str {
        &self.name
    }

    pub(super) fn ask(&self, kind: &str, payload: &[u8]) -> io::Result<Vec<u8>> {
        Self::answered(self.heard(kind, payload)?)
    }

    /// A request's answer, whatever it says; an error only when none came.
    pub(super) fn heard(&self, kind: &str, payload: &[u8]) -> io::Result<Reply> {
        self.way
            .request(&self.host, kind, payload, Duration::from_secs(10))
    }

    /// What an answer gives, or why it says no.
    pub(super) fn answered(reply: Reply) -> io::Result<Vec<u8>> {
        match reply {
            Reply::Ok(b) => Ok(b),
            Reply::Error(e) => Err(io::Error::other(e)),
            Reply::Refused => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the library refused",
            )),
            Reply::Unknown => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "that machine has no library now",
            )),
        }
    }

    /// Any request of the library by its kind (`idn.library.…`), `ask` its JSON: the
    /// answer's JSON. For the requests with no call of their own here, and for tools.
    pub fn request(&self, kind: &str, ask: &Value) -> io::Result<Value> {
        self.ask_json(kind, ask.to_string().as_bytes())
    }

    pub(crate) fn ask_json(&self, kind: &str, payload: &[u8]) -> io::Result<Value> {
        let payload = self.with_token(payload);
        serde_json::from_slice(&self.ask(kind, &payload)?).map_err(io::Error::other)
    }

    /// A JSON request carrying the site token when there is one
    /// ([`set_admin_token`](Self::set_admin_token)): the library then knows who asks (an
    /// administrator sees and changes what only administrators may, and is told of it on
    /// the changes feed). Any other payload as it is.
    pub(super) fn with_token<'a>(&self, payload: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        let Some(t) = self.admin_token.lock_ok().clone() else {
            return payload.into();
        };
        match serde_json::from_slice::<Value>(payload) {
            Ok(Value::Object(mut o)) if !o.contains_key("token") => {
                o.insert("token".into(), json!(t));
                Value::Object(o).to_string().into_bytes().into()
            }
            _ => payload.into(),
        }
    }

    pub(crate) fn ask_long(
        &self,
        kind: &str,
        payload: Value,
        timeout: Duration,
    ) -> io::Result<Value> {
        match self.way.request(
            &self.host,
            kind,
            &self.with_token(payload.to_string().as_bytes()),
            timeout,
        )? {
            Reply::Ok(b) => serde_json::from_slice(&b).map_err(io::Error::other),
            Reply::Error(e) => Err(io::Error::other(e)),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "that machine has no library now",
            )),
        }
    }
}
