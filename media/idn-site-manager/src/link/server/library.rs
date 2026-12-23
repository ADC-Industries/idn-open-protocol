//! The site's media library over the link (§E.12.11.2): a library the hosting program
//! runs, served to the machines as the link service [`idn_library::stream::SERVICE`], for
//! machines that reach the site by the link alone (off site) and so have no channel to
//! the library's machine.

use super::*;
use idn_library::server::LibraryServer;
use idn_library::stream::{SERVICE, WithTimeout};
use idn_link::stream::{Blocking, Class};
use idn_open_protocol::channel::Peer;

impl SiteManager {
    /// Serves `library` to the site's machines over their links: a machine's program
    /// reaches it with its Node's link (`LinkHandle::library` of a hosted Node). Each
    /// operation is one stream, the file transfers sent behind everything else on the
    /// link. Every machine of the site may, unless a service named
    /// [`SERVICE`] in [`LinkLimits::services`] (target `handler`) says which by their tags.
    /// The library isn't kept open by this: it ends with the program's last handle, and
    /// is no longer served then.
    pub fn serve_library(&self, library: &Arc<LibraryServer>) -> io::Result<()> {
        // (Its folder copied with the site's backup to the cloud, §SM.8.2.)
        let library = Arc::downgrade(library);
        *self.0.life.served_library.lock_ok() = library.clone();
        let rt = self.0.rt.clone();
        let log_name = self.0.cfg.log_name.clone();
        self.serve_streams(SERVICE, Class::Normal, move |inc| {
            let Some(library) = library.upgrade() else {
                return;
            };
            let rt2 = rt.clone();
            let log_name = log_name.clone();
            // (A thread that may wait: a file takes as long as it takes.)
            rt.spawn_blocking(move || {
                let from = Peer {
                    fingerprint: inc.machine,
                    name: inc.name,
                    kind: "app".into(),
                };
                let mut s = WithTimeout(Blocking::new(inc.stream, rt2), Blocking::set_read_timeout);
                if let Err(e) = library.serve_stream(&from, &mut s)
                    && e.kind() != io::ErrorKind::UnexpectedEof
                {
                    log_as(
                        log_name.as_deref(),
                        &format!("library: a stream from {} ended: {e}", from.name),
                    );
                }
                s.0.close();
            });
        })
    }

    /// The site's library is on `machine` (its name or fingerprint), not in this
    /// program: the machines' library streams are relayed to that machine's link, where
    /// its program serves the library (`LinkHandle::serve_library` of a hosted Node).
    /// `None`: no longer (a library served here with
    /// [`serve_library`](Self::serve_library) is used again).
    pub fn serve_library_on(&self, machine: Option<&str>) -> io::Result<()> {
        self.relay_streams(SERVICE, machine.map(|m| (m, SERVICE)))
    }
}
