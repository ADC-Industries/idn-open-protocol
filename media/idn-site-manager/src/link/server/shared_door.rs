//! A door several sites share (idn-link.md §L.4.4; idn-site-manager-tenants.md §T.2): one
//! UDP port on which several Site Managers in one process take their machines' QUIC
//! links, each machine's connection given to the site whose name it sends
//! ([`idn_link::tls::site_name`]). What belongs to the port is the door's, set for the
//! process: its public addresses, STUN, the router's mapping and hole punching. Each Site
//! Manager on it offers its machines what the door has, and sends its offers again when
//! that changes.

use super::*;

/// Connections being set up at once on a shared door for one site, by default
/// ([`DoorOptions::handshakes_per_site`]).
pub const DOOR_HANDSHAKES_PER_SITE: usize = 16;
/// Connections being set up at once on a shared door in all, by default
/// ([`DoorOptions::handshakes`]).
pub const DOOR_HANDSHAKES: usize = 64;
/// The most [`DoorOptions::handshakes`] may be.
pub const DOOR_HANDSHAKES_MOST: usize = 4096;
/// How long a clean stop waits for the router to delete the door's mapping.
const STOP_UNMAP_WITHIN: Duration = Duration::from_secs(1);

/// How long a clean stop waits for the door's connections to have ended.
const STOP_CLOSE_WITHIN: Duration = Duration::from_secs(2);

/// What a shared door is opened with besides its address and its off-site settings.
#[derive(Debug, Clone)]
pub struct DoorOptions {
    /// Connections set up (not yet signed in) at once for one site; one more is closed as
    /// busy and its machine tries again soon (`IDN_DOOR_HANDSHAKES_PER_SITE`, default
    /// [`DOOR_HANDSHAKES_PER_SITE`], 1 to [`handshakes`](Self::handshakes)).
    pub handshakes_per_site: usize,
    /// Connections being set up at once in all; one more is refused
    /// (`IDN_DOOR_HANDSHAKES`, default [`DOOR_HANDSHAKES`], 1 to
    /// [`DOOR_HANDSHAKES_MOST`]).
    pub handshakes: usize,
    /// How often STUN is asked and the router's lease (the rest isn't the door's).
    pub timings: LinkTimings,
    /// The name its log lines start with; `None`: none.
    pub log_name: Option<String>,
}

impl Default for DoorOptions {
    fn default() -> DoorOptions {
        DoorOptions {
            handshakes_per_site: DOOR_HANDSHAKES_PER_SITE,
            handshakes: DOOR_HANDSHAKES,
            timings: LinkTimings::default(),
            log_name: None,
        }
    }
}

impl DoorOptions {
    /// These options from the environment: `IDN_DOOR_HANDSHAKES` and
    /// `IDN_DOOR_HANDSHAKES_PER_SITE`. One that isn't a number is refused, named.
    pub fn from_env(&mut self) -> io::Result<()> {
        let number = |name: &str| -> io::Result<Option<usize>> {
            let Some(v) = idn_common::switches::value(name) else {
                return Ok(None);
            };
            v.trim().parse::<usize>().map(Some).map_err(|_| {
                idn_common::err::invalid_input(format!("{name}: {v}: a number of connections"))
            })
        };
        if let Some(n) = number("IDN_DOOR_HANDSHAKES")? {
            self.handshakes = n;
        }
        if let Some(n) = number("IDN_DOOR_HANDSHAKES_PER_SITE")? {
            self.handshakes_per_site = n;
        }
        Ok(())
    }

    /// The ranges checked: the one out of range refused, named.
    pub fn check(&self) -> io::Result<()> {
        if !(1..=DOOR_HANDSHAKES_MOST).contains(&self.handshakes) {
            return Err(idn_common::err::invalid_input(format!(
                "door.handshakes: {}: connections, 1 to {DOOR_HANDSHAKES_MOST}",
                self.handshakes
            )));
        }
        if !(1..=self.handshakes).contains(&self.handshakes_per_site) {
            return Err(idn_common::err::invalid_input(format!(
                "door.handshakes_per_site: {}: connections, 1 to {} (the door's)",
                self.handshakes_per_site, self.handshakes
            )));
        }
        Ok(())
    }
}

/// A door several Site Managers share (see the module's documentation). Given to each in
/// [`Config::door`] as [`Door::Shared`]. It closes when the last holder lets go of it, or
/// at [`close`](Self::close); a Site Manager that stops leaves it open for the others.
pub struct SharedDoor {
    port: Arc<machine_links::Port>,
}

impl SharedDoor {
    /// Opens the door on UDP `addr`. Of `off_site`, the public addresses (at most 8), the
    /// STUN servers, port mapping and the router's address are the door's; the rest isn't
    /// used. Its tasks (STUN, the mapping) run on the runtime it is called from.
    pub fn open(
        addr: SocketAddr,
        off_site: OffSite,
        opts: DoorOptions,
    ) -> io::Result<Arc<SharedDoor>> {
        opts.check()?;
        let public = machine_links::quic_public_checked(&off_site.quic_public)?;
        let stun = machine_links::stun_checked(&off_site.stun)?;
        let limits = idn_nat::door::DoorLimits {
            handshakes: opts.handshakes,
            handshakes_per_site: opts.handshakes_per_site,
            ..transport::door_limits()
        };
        let door = Arc::new(idn_nat::door::Door::bind_soon(addr, limits)?);
        let at = door.local_addr()?;
        let port = machine_links::Port::new(
            door,
            machine_links::PortSettings {
                public,
                stun,
                portmap: off_site.portmap,
                gateway: off_site.portmap_gateway,
                timings: opts.timings,
                log_name: opts.log_name.clone(),
                shared: true,
            },
        );
        // (Held first: dropped, its tasks end with it.)
        let shared = Arc::new(SharedDoor { port });
        shared.port.start();
        log_as(
            opts.log_name.as_deref(),
            &format!("site manager: the shared door (QUIC) on UDP {at}"),
        );
        Ok(shared)
    }

    /// The address the door's socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.port.local_addr()
    }

    /// The door's reach: its public addresses, STUN, what it learned and mapped (the rest
    /// of [`Reach`] is each site's).
    pub fn reach(&self) -> Reach {
        self.port.reach()
    }

    /// The QUIC addresses machines are offered now, in the order they try them.
    pub fn addresses(&self) -> Vec<String> {
        self.port.addresses()
    }

    /// What the door turned away for `site` (a [`idn_link::tls::site_name`]).
    pub fn turned_away(&self, site: &str) -> idn_nat::door::TurnedAway {
        self.port.door().turned_away(site)
    }

    /// The door itself, for another service on it.
    pub fn door(&self) -> Arc<idn_nat::door::Door> {
        self.port.door().clone()
    }

    /// Closes the door now: every connection on it, every site's, and no more taken.
    pub fn close(&self) {
        self.port.close();
    }

    /// Stops cleanly: the router's mapping deleted (1 s at most), then closed, its
    /// connections ended (2 s at most): the port can be opened again once the door and the
    /// services on it are dropped.
    pub async fn shutdown(&self) {
        self.port.stop();
        self.port.release_port_mapping(STOP_UNMAP_WITHIN).await;
        self.port.door().closed(STOP_CLOSE_WITHIN).await;
        self.close();
    }

    /// Its port, for a Site Manager on it.
    pub(in crate::link::server) fn port(&self) -> &Arc<machine_links::Port> {
        &self.port
    }
}

impl std::fmt::Debug for SharedDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedDoor")
            .field("addr", &self.port.local_addr().ok())
            .finish()
    }
}

impl Drop for SharedDoor {
    fn drop(&mut self) {
        self.port.close();
    }
}

/// The refusal of a setting that is the shared door's, not a site's.
pub(in crate::link::server) fn shared_door_refusal() -> io::Error {
    idn_common::err::invalid_input("the door is shared: set on the process")
}

impl SiteManager {
    /// The door's port (its own, or the shared door's); `None` while QUIC is off.
    pub(in crate::link::server) fn port(&self) -> Option<Arc<machine_links::Port>> {
        self.0.port.lock_ok().clone()
    }

    /// The port of a door of its own; `None` on a shared door or with QUIC off.
    pub(in crate::link::server) fn own_port(&self) -> Option<Arc<machine_links::Port>> {
        self.port().filter(|p| !p.shared)
    }

    /// It takes links on a door several sites share.
    pub(in crate::link::server) fn door_is_shared(&self) -> bool {
        matches!(self.0.cfg.door, Door::Shared(_))
    }

    /// On a door several sites share, the name its machines send to reach it
    /// ([`idn_link::tls::site_name`]): another service of this site on that door is
    /// added with it. `None` on a door of its own or with QUIC off.
    pub fn door_site_name(&self) -> Option<String> {
        if !self.door_is_shared() {
            return None;
        }
        idn_link::tls::site_name_of(&self.0.authority.ca_der()).ok()
    }

    /// The site's reach with the port's part filled in from the door.
    pub(in crate::link::server) fn reach_core(&self) -> Reach {
        let mut r = self.0.reach.lock_ok().clone();
        if let Some(p) = self.port() {
            p.fill(&mut r);
        }
        r
    }

    /// Refused on a door several sites share: the setting is the door's.
    pub(in crate::link::server) fn not_on_shared_door(&self) -> io::Result<()> {
        if self.door_is_shared() {
            return Err(shared_door_refusal());
        }
        Ok(())
    }

    /// The door's part of the health; `None` while QUIC is off.
    pub(in crate::link::server) fn door_health(&self) -> Option<sidecar::DoorHealth> {
        let port = self.port()?;
        let r = self.reach_core();
        let away = match self.door_site_name() {
            Some(site) => port.door().turned_away(&site),
            None => Default::default(),
        };
        Some(sidecar::DoorHealth {
            shared: port.shared,
            addr: port.local_addr().map(|a| a.to_string()).unwrap_or_default(),
            public: self.quic_addresses(),
            learned: r.learned_v4.or(r.learned).map(|a| a.to_string()),
            turned_away: sidecar::DoorTurnedAway {
                busy: away.busy,
                unknown_site: away.unknown_site,
                refused: away.refused,
            },
        })
    }
}
