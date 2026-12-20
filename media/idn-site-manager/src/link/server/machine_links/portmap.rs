//! Port mapping on the router for the QUIC port: the site's setting (the mapping itself
//! is the door's port's, [`super::port`]).

use super::*;

impl SiteManager {
    /// Turns port mapping on the router on or off, kept on the volume; the port is mapped
    /// (or the mapping deleted) at once. Refused on a door several sites share (it is the
    /// door's).
    pub fn set_portmap(&self, on: bool) -> io::Result<()> {
        self.not_on_shared_door()?;
        self.update_settings(|s| s.portmap = Some(on))?;
        self.portmap_now(on);
        Ok(())
    }

    /// Port mapping turned on or off (already kept): mapped, or the mapping deleted, at
    /// once.
    pub(in crate::link::server) fn portmap_now(&self, on: bool) {
        self.0.reach.lock_ok().portmap = on;
        if let Some(p) = self.own_port() {
            p.set_portmap(on);
        }
    }

    /// Deletes the mapping of its own door on the router, if one is held, and stops
    /// offering it: on a clean stop (within `within`; a router that doesn't answer lets
    /// the lease run out). A door several sites share keeps its mapping: it is the door's.
    pub async fn release_port_mapping(&self, within: Duration) {
        if let Some(p) = self.own_port() {
            p.stop();
            p.release_port_mapping(within).await;
        }
    }
}
