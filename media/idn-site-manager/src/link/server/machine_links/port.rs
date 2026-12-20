//! The door's port (idn-link.md §L.4.4): what belongs to the UDP port rather than to a
//! site. Its public addresses, its address as STUN sees it, the router's mapping of it and
//! hole punching from it, kept once for each door: a Site Manager with a door of its own
//! makes a port for it; a door several sites share ([`crate::link::server::SharedDoor`])
//! has one for all of them, and each site reads it.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// The name the QUIC port's mapping goes by in the router's list.
const PORTMAP_DESCRIPTION: &str = "IDN Site Manager QUIC";
/// How long a delete on the router is waited for when port mapping is turned off.
const UNMAP_WITHIN: Duration = Duration::from_secs(2);

/// What a port starts with.
pub(in crate::link::server) struct PortSettings {
    /// The public `host:port` addresses, checked already.
    pub public: Vec<String>,
    /// The STUN servers (none: no hole punching).
    pub stun: Vec<String>,
    /// Port mapping on the router.
    pub portmap: bool,
    /// The router to ask by PCP and NAT-PMP (`None`: the default route's gateway).
    pub gateway: Option<std::net::Ipv4Addr>,
    /// How often STUN is asked, the mapping's lease (the rest isn't the port's).
    pub timings: LinkTimings,
    /// Its log lines' name.
    pub log_name: Option<String>,
    /// Several sites' door.
    pub shared: bool,
}

/// One door's port (see the module's documentation).
pub(in crate::link::server) struct Port {
    door: Arc<idn_nat::door::Door>,
    /// A door several sites share: its settings are the process's, not a site's.
    pub(in crate::link::server) shared: bool,
    /// The port's reach: `public`, `stun`, `learned…`, `portmap`, `mapped…` and the
    /// errors (the rest of [`Reach`] is each site's).
    reach: Mutex<Reach>,
    /// Bumped when what machines are offered changed (each site sends its offer again).
    changes: tokio::sync::watch::Sender<u64>,
    /// Asks STUN again now (the servers changed).
    stun_now: tokio::sync::Notify,
    /// Port mapping: maps or renews now (turned on or off, a stop).
    portmap_now: tokio::sync::Notify,
    /// The mapping held, deleted on a clean stop.
    mapping: Mutex<Option<idn_nat::portmap::Mapping>>,
    /// Held while the router is asked (a mapping made or renewed, or deleted), so a
    /// delete on a stop comes after a mapping in flight and deletes what it made.
    portmap_busy: tokio::sync::Mutex<()>,
    gateway: Option<std::net::Ipv4Addr>,
    timings: LinkTimings,
    log_name: Option<String>,
    /// Its stop has begun: nothing more mapped.
    stopping: AtomicBool,
    /// Its tasks (STUN, the mapping), ended by [`close`](Self::close).
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

impl Port {
    /// The port of `door`; nothing runs until [`start`](Self::start).
    pub(in crate::link::server) fn new(
        door: Arc<idn_nat::door::Door>,
        s: PortSettings,
    ) -> Arc<Port> {
        Arc::new(Port {
            door,
            shared: s.shared,
            reach: Mutex::new(Reach {
                quic: true,
                public: s.public,
                stun: s.stun,
                portmap: s.portmap,
                ..Default::default()
            }),
            changes: tokio::sync::watch::channel(0).0,
            stun_now: tokio::sync::Notify::new(),
            portmap_now: tokio::sync::Notify::new(),
            mapping: Mutex::new(None),
            portmap_busy: tokio::sync::Mutex::new(()),
            gateway: s.gateway,
            timings: s.timings.clamped(),
            log_name: s.log_name,
            stopping: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// Its tasks started (on this runtime): its public address learned by STUN, and the
    /// router asked to forward it when that is on.
    pub(in crate::link::server) fn start(self: &Arc<Self>) {
        let learn = tokio::spawn(self.clone().learn_public());
        let map = tokio::spawn(self.clone().keep_port_mapped());
        let mut t = self.tasks.lock_ok();
        t.push(learn.abort_handle());
        t.push(map.abort_handle());
    }

    /// The stop begun: the mapping's keeper told (it maps nothing more).
    pub(in crate::link::server) fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.portmap_now.notify_one();
    }

    /// Its tasks ended and the door closed: every connection on it, and no more taken.
    pub(in crate::link::server) fn close(&self) {
        self.stop();
        for t in std::mem::take(&mut *self.tasks.lock_ok()) {
            t.abort();
        }
        self.door.close();
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    fn log(&self, msg: &str) {
        log_as(self.log_name.as_deref(), msg);
    }

    /// What machines are offered changed: each site's offer sent again.
    fn changed(&self) {
        self.changes.send_modify(|n| *n += 1);
    }

    /// Told when what machines are offered changes.
    pub(in crate::link::server) fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// The door.
    pub(in crate::link::server) fn door(&self) -> &Arc<idn_nat::door::Door> {
        &self.door
    }

    /// The address the door's socket is bound to.
    pub(in crate::link::server) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.door.local_addr()
    }

    /// Hole-punching packets to `to` from the door's socket for `window`.
    pub(in crate::link::server) fn punch(&self, to: SocketAddr, window: Duration) {
        self.door.punch(to, window);
    }

    /// The port's reach as it is now.
    pub(in crate::link::server) fn reach(&self) -> Reach {
        self.reach.lock_ok().clone()
    }

    /// The port's part of a site's reach put in `r`.
    pub(in crate::link::server) fn fill(&self, r: &mut Reach) {
        let p = self.reach.lock_ok();
        r.public = p.public.clone();
        r.stun = p.stun.clone();
        r.learned = p.learned;
        r.learned_ms = p.learned_ms;
        r.learned_v4 = p.learned_v4;
        r.learned_v4_ms = p.learned_v4_ms;
        r.stun_error = p.stun_error.clone();
        r.portmap = p.portmap;
        r.mapped = p.mapped.clone();
        r.mapped_via = p.mapped_via;
        r.mapped_until_ms = p.mapped_until_ms;
        r.portmap_error = p.portmap_error.clone();
    }

    /// The QUIC addresses machines are told now, in the order they try them
    /// ([`quic_addresses_of`]).
    pub(in crate::link::server) fn addresses(&self) -> Vec<String> {
        quic_addresses_of(&self.reach.lock_ok())
    }

    /// The public addresses taken up (checked already): offered at once.
    pub(in crate::link::server) fn set_public(&self, public: Vec<String>) {
        self.reach.lock_ok().public = public;
        self.changed();
    }

    /// The STUN servers taken up (checked already): asked at once.
    pub(in crate::link::server) fn set_stun(&self, list: Vec<String>) {
        {
            let mut r = self.reach.lock_ok();
            r.stun = list;
            if r.stun.is_empty() {
                r.learned = None;
                r.learned_v4 = None;
                r.stun_error = None;
            }
        }
        self.stun_now.notify_one();
        self.changed();
    }

    /// Port mapping turned on or off: mapped, or the mapping deleted, at once.
    pub(in crate::link::server) fn set_portmap(&self, on: bool) {
        self.reach.lock_ok().portmap = on;
        self.portmap_now.notify_one();
    }

    // ---- its public address by STUN (idn-link.md §L.4.4)

    /// The door's public address of one family as a STUN server sees it (IPv6 or IPv4;
    /// IPv4 from an IPv6 socket goes v4-mapped): the servers in turn until one answers,
    /// each waited for `each`, their names looked up within `lookup`. Only asked, not
    /// kept.
    async fn ask_stun(&self, v6: bool, each: Duration, lookup: Duration) -> io::Result<SocketAddr> {
        let servers = self.reach.lock_ok().stun.clone();
        if servers.is_empty() {
            return Err(err("no STUN server is set"));
        }
        let mut last = err(format!(
            "no {} STUN server could be found",
            if v6 { "IPv6" } else { "IPv4" }
        ));
        for at in idn_nat::stun::resolve_within(&servers, v6, 2, lookup).await {
            match self.door.public_addr(at, each).await {
                Ok(a) => return Ok(a),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Keeps a public address learned (`v4_on_v6`: an IPv6 socket's IPv4 one); says so
    /// when it is new. Machines aren't offered it from here (see `learn_public`).
    fn keep_learned(&self, v4_on_v6: bool, a: SocketAddr) {
        let changed = {
            let mut guard = self.reach.lock_ok();
            let r = &mut *guard;
            let now = wire::now_ms();
            let (at, ms) = if v4_on_v6 {
                (&mut r.learned_v4, &mut r.learned_v4_ms)
            } else {
                (&mut r.learned, &mut r.learned_ms)
            };
            let changed = *at != Some(a);
            *at = Some(a);
            *ms = now;
            changed
        };
        if changed {
            self.log(&format!("site manager: QUIC seen from outside at {a}"));
        }
    }

    /// Asks STUN for the door's public addresses and keeps them: its own family's and, on
    /// an IPv6 socket bound to `[::]`, its IPv4 one too (such a socket takes IPv4 as
    /// v4-mapped unless it is v6-only, so machines with IPv4 only can punch to it; on a
    /// v6-only one, Windows' default, the request can't leave and nothing is learned).
    /// Ok if either was learned; the error (kept for the settings page) if neither.
    async fn refresh_public(&self) -> io::Result<()> {
        /// Each STUN server's answer waited for, and the names' lookup, in the background.
        const EACH: Duration = Duration::from_secs(3);
        const LOOKUP: Duration = Duration::from_secs(10);
        let local = self.door.local_addr()?;
        let dual = local.is_ipv6() && local.ip().is_unspecified();
        let (own, v4) = tokio::join!(self.ask_stun(local.is_ipv6(), EACH, LOOKUP), async {
            if dual {
                Some(self.ask_stun(false, EACH, LOOKUP).await)
            } else {
                None
            }
        });
        if let Ok(a) = &own {
            self.keep_learned(false, *a);
        }
        if let Some(Ok(a)) = &v4 {
            self.keep_learned(true, *a);
        }
        let result = match (own, v4) {
            (Ok(_), _) | (_, Some(Ok(_))) => Ok(()),
            (Err(e), _) => Err(e),
        };
        self.reach.lock_ok().stun_error = result.as_ref().err().map(|e| e.to_string());
        result
    }

    /// What machines are offered from this port now: the QUIC addresses, then the
    /// addresses to punch to (IPv4 first).
    fn offered(&self) -> Vec<String> {
        let r = self.reach.lock_ok();
        quic_addresses_of(&r)
            .into_iter()
            .chain(
                r.learned_v4
                    .into_iter()
                    .chain(r.learned)
                    .map(|a| a.to_string()),
            )
            .collect()
    }

    /// Keeps the door's public addresses current: at the start, every `stun_every_s` and
    /// when asked. An address last learned is kept through a failed query. The offers go
    /// out again when the addresses they carry changed since they last did, here only (a
    /// punch's own asking keeps what it learns without sending every machine a new offer
    /// each time).
    async fn learn_public(self: Arc<Self>) {
        let mut said = None;
        let mut offered: Vec<String> = Vec::new();
        loop {
            let on = !self.reach.lock_ok().stun.is_empty();
            if on && let Err(e) = self.refresh_public().await {
                let e = e.to_string();
                if said.as_ref() != Some(&e) {
                    self.log(&format!("site manager: hole punching: {e}"));
                    said = Some(e);
                }
            } else {
                said = None;
            }
            // The offered addresses too: a `*:port` entry follows the learned address.
            let now = self.offered();
            if now != offered {
                offered = now;
                self.changed();
            }
            let every = Duration::from_secs(self.timings.stun_every_s);
            let _ = tokio::time::timeout(every, self.stun_now.notified()).await;
        }
    }

    /// The door's public address to answer a punch towards `to` with, of `to`'s family:
    /// the one learned in the last `PUNCH_FRESH`, else STUN asked again briefly
    /// (`PUNCH_STUN_EACH` per server, `PUNCH_STUN_WITHIN` in all, so the answer is well
    /// inside the machine's `PUNCH_WAIT`), else the one learned before. A router may have
    /// moved the mapping since the offer, so an old one is checked first.
    pub(in crate::link::server) async fn public_for_punch(
        &self,
        local: SocketAddr,
        to: SocketAddr,
    ) -> io::Result<SocketAddr> {
        use idn_link::punch::{PUNCH_FRESH, PUNCH_STUN_EACH, PUNCH_STUN_WITHIN};
        let v4_on_v6 = local.is_ipv6() && to.ip().to_canonical().is_ipv4();
        let (had, at) = {
            let r = self.reach.lock_ok();
            if v4_on_v6 {
                (r.learned_v4, r.learned_v4_ms)
            } else {
                (r.learned, r.learned_ms)
            }
        };
        let fresh = i64::try_from(PUNCH_FRESH.as_millis()).unwrap_or(i64::MAX);
        if let Some(a) = had
            && wire::now_ms().saturating_sub(at) < fresh
        {
            return Ok(a);
        }
        let v6 = local.is_ipv6() && !v4_on_v6;
        let asked = tokio::time::timeout(
            PUNCH_STUN_WITHIN,
            self.ask_stun(v6, PUNCH_STUN_EACH, PUNCH_STUN_EACH),
        )
        .await;
        match asked {
            Ok(Ok(a)) => {
                self.keep_learned(v4_on_v6, a);
                Ok(a)
            }
            Ok(Err(e)) => had.ok_or(e),
            Err(_) => had.ok_or_else(|| err("STUN: no answer in time")),
        }
    }

    // ---- port mapping on the router (idn-link.md §L.4.4)

    /// Keeps the door's port mapped on the router while port mapping is on: at the start,
    /// at half each lease, and at once when it is turned on; the mapping deleted when it is
    /// turned off. A failure is logged once (until it changes or a mapping works) and
    /// tried again after a growing wait; machines meanwhile use the other ways.
    async fn keep_port_mapped(self: Arc<Self>) {
        let mut said: Option<String> = None;
        let mut again =
            idn_common::backoff::Backoff::new(Duration::from_secs(60), Duration::from_secs(1800))
                .jitter(0.25);
        loop {
            if self.stopping() {
                // A mapping the stop's own delete didn't wait for (one in flight then): not
                // left on the router.
                self.release_port_mapping(UNMAP_WITHIN).await;
                return;
            }
            let on = self.reach.lock_ok().portmap;
            let wait = if on {
                match self.map_port().await {
                    Ok(renew) => {
                        said = None;
                        again.reset();
                        Some(renew)
                    }
                    Err(e) => {
                        let e = e.to_string();
                        if said.as_ref() != Some(&e) {
                            self.log(&format!(
                                "site manager: port mapping: {e} (machines use the other ways)"
                            ));
                            said = Some(e.clone());
                        }
                        self.reach.lock_ok().portmap_error = Some(e);
                        Some(self.mapping_failed(again.next()))
                    }
                }
            } else {
                said = None;
                again.reset();
                self.release_port_mapping(UNMAP_WITHIN).await;
                None
            };
            match wait {
                Some(d) => {
                    let _ = tokio::time::timeout(d, self.portmap_now.notified()).await;
                }
                None => self.portmap_now.notified().await,
            }
        }
    }

    /// Maps (or renews) the door's port and offers the address; when to renew. The router
    /// is asked holding `portmap_busy`, so a delete on a stop waits for it (and deletes
    /// what it made); one that comes once the stop began asks nothing.
    async fn map_port(&self) -> io::Result<Duration> {
        let _busy = self.portmap_busy.lock().await;
        if self.stopping() {
            return Err(err("the Site Manager is stopping"));
        }
        let local = self.door.local_addr()?;
        let want = idn_nat::portmap::Want {
            local_ip: idn_nat::portmap::ipv4_to_map(local)?,
            port: local.port(),
            lease: Duration::from_secs(self.timings.portmap_lease_s),
            gateway: self.gateway,
            description: PORTMAP_DESCRIPTION.to_owned(),
        };
        let held = self.mapping.lock_ok().clone();
        let m = idn_nat::portmap::map(&want, held.as_ref()).await?;
        let outside = *m.external.ip();
        if !idn_nat::portmap::public_v4(outside) {
            // A forward behind another NAT (the provider's) reaches no one: not kept.
            let _ = tokio::time::timeout(Duration::from_secs(3), idn_nat::portmap::unmap(&m)).await;
            *self.mapping.lock_ok() = None;
            self.withdraw_mapped();
            return Err(err(format!(
                "the router's outside address {outside} isn't public (another NAT beyond it, \
                 e.g. the provider's): not offered"
            )));
        }
        let renew = m.renew_in();
        let external = m.external.to_string();
        let via = m.via;
        let until = if m.lease.is_zero() {
            0
        } else {
            wire::now_ms() + i64::try_from(m.lease.as_millis()).unwrap_or(i64::MAX / 2)
        };
        *self.mapping.lock_ok() = Some(m);
        let changed = {
            let mut r = self.reach.lock_ok();
            let changed = r.mapped.as_deref() != Some(external.as_str());
            r.mapped = Some(external.clone());
            r.mapped_via = Some(via);
            r.mapped_until_ms = until;
            r.portmap_error = None;
            changed
        };
        if changed {
            self.log(&format!(
                "site manager: the router forwards {external} to QUIC ({})",
                via.name()
            ));
            // Only a new address goes out again: a renewal that keeps it doesn't cut short
            // the wait of machines whose last attempt failed (`Offer::key`).
            self.changed();
        }
        // A stop that came while the router was asked, its own delete not waiting this long:
        // not left mapped.
        if self.stopping() {
            self.release_held(UNMAP_WITHIN).await;
        }
        Ok(renew)
    }

    /// After a failed mapping or renewal: a mapping whose lease has run out is no longer
    /// offered; one still running is tried again before it does. The wait until the next
    /// try (`wait`, shortened to `renew_at` of the lease left: half, before it runs out).
    fn mapping_failed(&self, wait: Duration) -> Duration {
        let until = {
            let r = self.reach.lock_ok();
            r.mapped.as_ref().map(|_| r.mapped_until_ms)
        };
        match until {
            Some(0) | None => wait,
            Some(t) => {
                let left = t - wire::now_ms();
                if left <= 0 {
                    *self.mapping.lock_ok() = None;
                    self.withdraw_mapped();
                    wait
                } else {
                    let left = Duration::from_millis(u64::try_from(left).unwrap_or(0));
                    wait.min(idn_nat::portmap::renew_at(left))
                }
            }
        }
    }

    /// Deletes the mapping on the router, if one is held, and stops offering it: when
    /// port mapping is turned off, and on a clean stop (the stop gives it a shorter
    /// `within`). A mapping or renewal in flight is waited for first, and what it made
    /// deleted. At most `within` in all: a router that doesn't answer lets the lease run
    /// out instead (and a mapping still in flight then, once the stop began, deletes what
    /// it made itself).
    pub(in crate::link::server) async fn release_port_mapping(&self, within: Duration) {
        let _ = tokio::time::timeout(within, async {
            let _busy = self.portmap_busy.lock().await;
            self.release_held(within).await;
        })
        .await;
        self.withdraw_mapped();
    }

    /// [`release_port_mapping`](Self::release_port_mapping)'s delete, `portmap_busy`
    /// held by the caller; the router waited for `within` at most.
    async fn release_held(&self, within: Duration) {
        let held = self.mapping.lock_ok().take();
        if let Some(m) = held {
            let gone = tokio::time::timeout(within, idn_nat::portmap::unmap(&m)).await;
            let said = match gone {
                Ok(Ok(())) => format!("{} deleted on the router", m.external),
                Ok(Err(e)) => format!("{} not deleted on the router: {e}", m.external),
                Err(_) => format!(
                    "{} not deleted: the router didn't answer in time",
                    m.external
                ),
            };
            self.log(&format!("site manager: port mapping: {said}"));
        }
        self.withdraw_mapped();
    }

    /// The mapped address no longer offered; the offers sent again if it was.
    fn withdraw_mapped(&self) {
        let had = {
            let mut r = self.reach.lock_ok();
            let had = r.mapped.take().is_some();
            r.mapped_via = None;
            r.mapped_until_ms = 0;
            if !r.portmap {
                r.portmap_error = None;
            }
            had
        };
        if had {
            self.changed();
        }
    }
}
