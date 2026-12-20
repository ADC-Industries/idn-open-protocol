//! Moving WebSocket links to QUIC: public addresses, STUN, and the offer.

use super::*;

// ---- moving WebSocket links to QUIC (idn-link.md §L.4.4)

impl SiteManager {
    /// How machines on the WebSocket can reach QUIC now.
    pub fn reach(&self) -> Reach {
        let mut r = self.0.reach.lock_ok().clone();
        r.services = self.services_reach(&r);
        let g = self.0.gateway.lock_ok().clone();
        r.site_media = SiteMediaReach {
            on: self.site_media().on,
            running: g.running(),
            error: g.error,
        };
        r
    }

    /// The link's timings sent to machines.
    pub fn link_timings(&self) -> LinkTimings {
        self.0.cfg.link.clamped()
    }

    /// Sets the forwarded QUIC `host:port` (`None`: none), kept on the volume; machines on
    /// the WebSocket are offered it at once.
    pub fn set_quic_public(&self, public: Option<&str>) -> io::Result<()> {
        let public = quic_public_checked(public)?;
        self.update_settings(|s| s.quic_public = Some(public.clone().unwrap_or_default()))?;
        self.quic_public_now(public);
        Ok(())
    }

    /// The forwarded QUIC address taken up (already kept): machines on the WebSocket are
    /// offered it at once.
    pub(in crate::link::server) fn quic_public_now(&self, public: Option<String>) {
        self.0.reach.lock_ok().public = public;
        self.0.offers.send_modify(|n| *n += 1);
    }

    /// Sets the STUN servers (none: no hole punching), kept on the volume; asked at once.
    pub fn set_stun_servers(&self, servers: &[String]) -> io::Result<()> {
        let list = stun_checked(servers)?;
        self.update_settings(|s| s.stun = Some(list.clone()))?;
        self.stun_servers_now(list);
        Ok(())
    }

    /// The STUN servers taken up (already kept): asked at once.
    pub(in crate::link::server) fn stun_servers_now(&self, list: Vec<String>) {
        {
            let mut r = self.0.reach.lock_ok();
            r.stun = list;
            if r.stun.is_empty() {
                r.learned = None;
                r.learned_v4 = None;
                r.stun_error = None;
            }
        }
        self.0.stun_now.notify_one();
        self.0.offers.send_modify(|n| *n += 1);
    }

    /// One change to the link's settings, kept in the site's store: its copy taken,
    /// changed by `change` and written whole in one transaction, one change at a time; the
    /// copy the Site Manager reads ([`Self::saved_settings`]) replaced only once the store
    /// has it. Returns them as written. Each setter read, changed and wrote by itself: two
    /// changes at once (two administrators, or one and a background save) lost one of them.
    /// A commit: never on the runtime's worker threads.
    pub(in crate::link::server) fn update_settings(
        &self,
        change: impl FnOnce(&mut SavedSettings),
    ) -> io::Result<SavedSettings> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock_ok();
        let mut s = self.saved_settings();
        change(&mut s);
        crate::site_state::save(&self.0.store, SETTINGS_ROW, &s)?;
        *self.0.link_settings.lock_ok() = s.clone();
        Ok(s)
    }

    /// The link's settings as kept now (the Site Manager's copy of the store's row).
    pub(in crate::link::server) fn saved_settings(&self) -> SavedSettings {
        self.0.link_settings.lock_ok().clone()
    }

    /// What a machine on the WebSocket is offered now.
    pub fn quic_offer(&self) -> idn_link::punch::Offer {
        let r = self.0.reach.lock_ok().clone();
        if !r.quic {
            return idn_link::punch::Offer {
                timings: self.link_timings(),
                ..Default::default()
            };
        }
        // The administrator's address first, then the one the router mapped (idn-link.md §L.4.4).
        let mut quic: Vec<String> = r.public.into_iter().collect();
        if let Some(m) = r.mapped
            && !quic.contains(&m)
        {
            quic.push(m);
        }
        idn_link::punch::Offer {
            quic,
            // IPv4 first: most machines have it, and one without IPv6 would spend its
            // STUN timeouts on the IPv6 address before getting to the one that works.
            punch: r
                .learned_v4
                .into_iter()
                .chain(r.learned)
                .map(|a| a.to_string())
                .collect(),
            stun: r.stun,
            timings: self.link_timings(),
        }
    }

    /// The QUIC socket's public address of one family as a STUN server sees it (IPv6 or
    /// IPv4; IPv4 from an IPv6 socket goes v4-mapped): the servers in turn until one
    /// answers, each waited for `each`, their names looked up within `lookup`. Only asked,
    /// not kept.
    pub(super) async fn ask_stun(
        &self,
        q: &idn_link::transport::QuicServer,
        v6: bool,
        each: Duration,
        lookup: Duration,
    ) -> io::Result<SocketAddr> {
        let servers = self.0.reach.lock_ok().stun.clone();
        if servers.is_empty() {
            return Err(err("no STUN server is set"));
        }
        let mut last = err(format!(
            "no {} STUN server could be found",
            if v6 { "IPv6" } else { "IPv4" }
        ));
        for at in idn_nat::stun::resolve_within(&servers, v6, 2, lookup).await {
            match q.public_addr(at, each).await {
                Ok(a) => return Ok(a),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Keeps a public address learned (`v4_on_v6`: an IPv6 socket's IPv4 one); says so
    /// when it is new. Machines aren't offered it from here (see `learn_public`).
    pub(super) fn keep_learned(&self, v4_on_v6: bool, a: SocketAddr) {
        let changed = {
            let mut guard = self.0.reach.lock_ok();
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
            idn_open_protocol::log::log(&format!("site manager: QUIC seen from outside at {a}"));
        }
    }

    /// Asks STUN for the QUIC socket's public addresses and keeps them: its own family's
    /// and, on an IPv6 socket bound to `[::]`, its IPv4 one too (such a socket takes IPv4
    /// as v4-mapped unless it is v6-only, so machines with IPv4 only can punch to it; on a
    /// v6-only one, Windows' default, the request can't leave and nothing is learned).
    /// Ok if either was learned; the error (kept for the settings page) if neither.
    pub(in crate::link::server) async fn refresh_public(&self) -> io::Result<()> {
        /// Each STUN server's answer waited for, and the names' lookup, in the background.
        const EACH: Duration = Duration::from_secs(3);
        const LOOKUP: Duration = Duration::from_secs(10);
        let q = self.0.quic.lock_ok().clone();
        let Some(q) = q else {
            return Err(err("QUIC is off on this Site Manager"));
        };
        let local = q.local_addr()?;
        let dual = local.is_ipv6() && local.ip().is_unspecified();
        let (own, v4) = tokio::join!(self.ask_stun(&q, local.is_ipv6(), EACH, LOOKUP), async {
            if dual {
                Some(self.ask_stun(&q, false, EACH, LOOKUP).await)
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
        self.0.reach.lock_ok().stun_error = result.as_ref().err().map(|e| e.to_string());
        result
    }

    /// Keeps the QUIC socket's public addresses current: at the start, every
    /// `stun_every_s` and when asked. An address last learned is kept through a failed
    /// query. The offer goes out again when the addresses it carries changed since it last
    /// did, here only (a punch's own asking keeps what it learns without sending every
    /// machine a new offer each time).
    pub(in crate::link::server) async fn learn_public(self) {
        let mut said = None;
        let mut offered: Vec<String> = Vec::new();
        loop {
            let on = !self.0.reach.lock_ok().stun.is_empty();
            if on && let Err(e) = self.refresh_public().await {
                let e = e.to_string();
                if said.as_ref() != Some(&e) {
                    idn_open_protocol::log::log(&format!("site manager: hole punching: {e}"));
                    said = Some(e);
                }
            } else {
                said = None;
            }
            let now = self.quic_offer().punch;
            if now != offered {
                offered = now;
                self.0.offers.send_modify(|n| *n += 1);
            }
            let every = Duration::from_secs(self.link_timings().stun_every_s);
            let _ = tokio::time::timeout(every, self.0.stun_now.notified()).await;
        }
    }

    /// Sends a WebSocket link the offer, and again whenever it changes, while it lasts.
    /// One that didn't get through (a stalled stream, a slow machine) is said and sent
    /// again at the next change, or after `retry_s` if nothing changes first.
    pub(in crate::link::server) async fn offer_quic(self, link: Link) {
        let mut changes = self.0.offers.subscribe();
        let mut said: Option<String> = None;
        loop {
            let _ = changes.borrow_and_update();
            let offer = self.quic_offer();
            let again = Duration::from_secs(offer.timings.clamped().retry_s);
            let it = Item::new(
                wire::OP_LINK,
                idn_link::punch::OFFER,
                serde_json::to_vec(&offer).unwrap_or_default(),
            );
            let sent = tokio::time::timeout(Duration::from_secs(10), async {
                let (mut s, mut r) = link.open().await?;
                wire::write_item(&mut s, &it).await?;
                tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
                wire::read_answer(&mut r).await
            })
            .await;
            let failed = match sent {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("no answer in 10 s".to_owned()),
            };
            if let Some(why) = &failed
                && said.as_ref() != Some(why)
            {
                idn_open_protocol::log::log(&format!(
                    "site manager: the QUIC offer to {} didn't get through: {why}",
                    link.remote
                ));
            }
            said = failed.clone();
            tokio::select! {
                r = changes.changed() => {
                    if r.is_err() {
                        return;
                    }
                }
                _ = link.closed() => return,
                _ = tokio::time::sleep(again), if failed.is_some() => {}
            }
        }
    }

    /// The QUIC socket's public address to answer a punch towards `to` with, of `to`'s
    /// family: the one learned in the last `PUNCH_FRESH`, else STUN asked again briefly
    /// (`PUNCH_STUN_EACH` per server, `PUNCH_STUN_WITHIN` in all, so the answer is well
    /// inside the machine's `PUNCH_WAIT`), else the one learned before. A router may have
    /// moved the mapping since the offer, so an old one is checked first.
    pub(super) async fn public_for_punch(
        &self,
        q: &idn_link::transport::QuicServer,
        local: SocketAddr,
        to: SocketAddr,
    ) -> io::Result<SocketAddr> {
        use idn_link::punch::{PUNCH_FRESH, PUNCH_STUN_EACH, PUNCH_STUN_WITHIN};
        let v4_on_v6 = local.is_ipv6() && to.ip().to_canonical().is_ipv4();
        let (had, at) = {
            let r = self.0.reach.lock_ok();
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
            self.ask_stun(q, v6, PUNCH_STUN_EACH, PUNCH_STUN_EACH),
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
}

/// A forwarded QUIC `host:port` as given (trimmed; empty: none), checked.
pub(in crate::link::server) fn quic_public_checked(
    public: Option<&str>,
) -> io::Result<Option<String>> {
    let public = public.map(str::trim).filter(|p| !p.is_empty());
    if let Some(p) = public
        && !idn_nat::punch::valid_public(p)
    {
        return Err(idn_common::err::invalid_input(
            "the QUIC address is a host:port, as forwarded on the router",
        ));
    }
    Ok(public.map(str::to_owned))
}

/// STUN servers as given, checked: each a `host[:port]`.
pub(in crate::link::server) fn stun_checked(servers: &[String]) -> io::Result<Vec<String>> {
    let list = stun_list(&servers.join(","));
    if list
        .iter()
        .any(|s| s.len() > 255 || s.contains(['/', ' ', '@']))
    {
        return Err(idn_common::err::invalid_input(
            "a STUN server is a host[:port]",
        ));
    }
    Ok(list)
}
