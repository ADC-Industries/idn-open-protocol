//! Names the site's list doesn't have, looked for on the local network (mDNS): the setting,
//! where a source was found, and the look-up itself.

use super::*;

/// Whether a source's name that the site's Discovery Server answers it doesn't have is then
/// looked for on the local network (mDNS): [`InputConfig::mdns_fallback`]. The clones of one
/// share it: [`set`](Self::set) on any of them counts for every input opened with one, from
/// its next look-up.
#[derive(Debug, Clone)]
pub struct MdnsFallback(Arc<AtomicBool>);

impl MdnsFallback {
    /// One that is on or off.
    pub fn new(on: bool) -> Self {
        MdnsFallback(Arc::new(AtomicBool::new(on)))
    }

    /// Whether it is on now.
    pub fn is_on(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// On or off from the next look-up of each input it was given to. A connection that
    /// runs is left alone.
    pub fn set(&self, on: bool) {
        self.0.store(on, Ordering::Relaxed);
    }

    /// Which switch it is: the same for its clones.
    pub(crate) fn id(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }

    /// What holds where a program says nothing: on, unless `IDN_MDNS_FALLBACK` is off.
    pub fn usual() -> bool {
        idn_common::switches::on("IDN_MDNS_FALLBACK")
    }
}

impl Default for MdnsFallback {
    /// [`MdnsFallback::usual`], shared with nothing else yet.
    fn default() -> Self {
        MdnsFallback::new(MdnsFallback::usual())
    }
}

impl From<bool> for MdnsFallback {
    fn from(on: bool) -> Self {
        MdnsFallback::new(on)
    }
}

/// Where a source's name was found ([`InputStats::found_by`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundBy {
    /// The Discovery Server (the site's list) named it.
    Site,
    /// The local network: it announces itself by mDNS.
    LocalNetwork,
}

impl FoundBy {
    /// As the programs' states say it: `site` or `local_network`.
    pub fn name(self) -> &'static str {
        match self {
            FoundBy::Site => "site",
            FoundBy::LocalNetwork => "local_network",
        }
    }
}

/// How long the local network is listened to for a name the site's list doesn't have, at most:
/// the list is looked at again after it.
const NETWORK_LOOK: Duration = Duration::from_secs(2);

/// One look-up of an input's source.
pub(super) struct Look {
    pub(super) source: String,
    pub(super) iface: Option<Ipv4Addr>,
    /// The Discovery Server to ask; `None`: mDNS.
    pub(super) list: Option<String>,
    /// [`InputConfig::mdns_fallback`], as it is now.
    pub(super) fallback: bool,
    /// The source was last found on the local network, the site not having its name.
    pub(super) stranger: bool,
}

impl Look {
    /// Looks the source up, [`last`](known::last) address included.
    pub(super) fn or_last(&self, timeout: Duration) -> io::Result<Found> {
        let list = self.list.as_deref();
        let r = resolve_or_last(&self.source, self.iface, list, timeout);
        self.after_the_list(r, || self.on_the_network(timeout))
    }

    /// Looks the source up where it is said to be now.
    pub(super) fn now(&self, timeout: Duration) -> io::Result<Found> {
        let list = self.list.as_deref();
        let r = resolve_hinted(&self.source, self.iface, list, timeout);
        self.after_the_list(r, || self.on_the_network(timeout))
    }

    fn on_the_network(&self, timeout: Duration) -> io::Result<Found> {
        let within = timeout.min(NETWORK_LOOK);
        resolve_hinted(&self.source, self.iface, None, within).map_err(io::Error::from)
    }

    /// What the list said (`r`), and, only where it answered that it has no such name, what
    /// the local network says (`network`, not asked before: nothing there can be faster than
    /// the site). While the list doesn't answer, whether the site has the name isn't known:
    /// the network is asked only for a source found there before. A name the site had since
    /// this program started stays the site's: a list that was started again is empty for a
    /// moment, and a site's source that is off must not be replaced by whoever takes its name.
    pub(super) fn after_the_list(
        &self,
        r: Result<Found, NotFound>,
        network: impl FnOnce() -> io::Result<Found>,
    ) -> io::Result<Found> {
        let (Some(list), Err(e)) = (self.list.as_deref(), &r) else {
            return r.map_err(io::Error::from);
        };
        let unknown = matches!(e, NotFound::Missing(_)) || self.stranger;
        let never = by_address(&self.source) || known::is_the_sites(list, &self.source);
        if !self.fallback || !unknown || never {
            return r.map_err(io::Error::from);
        }
        match network() {
            Ok(found) => Ok(Found {
                stranger: true,
                ..found
            }),
            // (The list's answer first: it is the one to look into.)
            Err(also) => r.map_err(|e| {
                let e = io::Error::from(e);
                let also = match also.kind() {
                    io::ErrorKind::NotFound => String::new(),
                    _ => format!(" ({also})"),
                };
                io::Error::new(e.kind(), format!("{e}, nor on the local network{also}"))
            }),
        }
    }
}
