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

    /// Sets the public QUIC `host:port` addresses, in the order machines try them (empty:
    /// none), kept on the volume; machines on the WebSocket are offered them at once.
    pub fn set_quic_public(&self, public: &[String]) -> io::Result<()> {
        let public = quic_public_checked(public)?;
        self.update_settings(|s| s.quic_public = Some(public.clone()))?;
        self.quic_public_now(public);
        Ok(())
    }

    /// The public QUIC addresses taken up (already kept): machines on the WebSocket are
    /// offered them at once.
    pub(in crate::link::server) fn quic_public_now(&self, public: Vec<String>) {
        self.0.reach.lock_ok().public = public;
        self.0.offers.send_modify(|n| *n += 1);
    }

    /// The QUIC addresses machines on the WebSocket are told now, in the order they try
    /// them: the public ones as set, then the one the router mapped, each once (none while
    /// QUIC is off here).
    pub fn quic_addresses(&self) -> Vec<String> {
        quic_addresses_of(&self.0.reach.lock_ok())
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
        idn_link::punch::Offer {
            quic: quic_addresses_of(&r),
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
            self.log(&format!("site manager: QUIC seen from outside at {a}"));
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
                    self.log(&format!("site manager: hole punching: {e}"));
                    said = Some(e);
                }
            } else {
                said = None;
            }
            // The offered addresses too: a `*:port` entry follows the learned address.
            let o = self.quic_offer();
            let now: Vec<String> = o.quic.into_iter().chain(o.punch).collect();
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
                self.log(&format!(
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

/// The addresses offered for `r` (idn-link.md §L.4.4): the public ones in order, then the
/// one the router mapped, each once; none while QUIC is off. A public entry `*:port`
/// stands for the address STUN learned (IPv4 first) with that port: a forwarded port on
/// an address that changes. It is left out until an address is learned.
fn quic_addresses_of(r: &Reach) -> Vec<String> {
    if !r.quic {
        return Vec::new();
    }
    let learned = r.learned_v4.or(r.learned).map(|a| a.ip().to_canonical());
    let mut quic: Vec<String> = Vec::new();
    for a in r.public.iter().chain(&r.mapped) {
        let a = match a.strip_prefix(LEARNED_HOST) {
            Some(port) => match learned {
                Some(ip) => std::net::SocketAddr::new(ip, port.parse().unwrap_or(0)).to_string(),
                None => continue,
            },
            None => a.clone(),
        };
        if !quic.contains(&a) {
            quic.push(a);
        }
    }
    quic
}

/// What a public entry starts with when its host is the address STUN learns.
const LEARNED_HOST: &str = "*:";

/// Public QUIC `host:port` addresses as given, checked ([`idn_nat::punch::public_list`]:
/// in order, blanks and repeats left out, at most 8); the error names the entry refused.
pub(in crate::link::server) fn quic_public_checked(public: &[String]) -> io::Result<Vec<String>> {
    idn_nat::punch::public_list(public)
        .map_err(|e| idn_common::err::invalid_input(format!("quic_public: {e}")))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The offer's addresses: the public ones in the order set, then the router's mapping,
    /// each once; none while QUIC is off.
    #[test]
    fn the_offer_lists_the_public_addresses_in_order_then_the_mapped_one() {
        let mut r = Reach {
            quic: true,
            public: vec!["10.8.0.1:29206".into(), "203.0.113.5:29206".into()],
            mapped: Some("198.51.100.7:29206".into()),
            ..Default::default()
        };
        assert_eq!(
            quic_addresses_of(&r),
            ["10.8.0.1:29206", "203.0.113.5:29206", "198.51.100.7:29206"]
        );
        // The router maps what is already given: once.
        r.mapped = Some("203.0.113.5:29206".into());
        assert_eq!(
            quic_addresses_of(&r),
            ["10.8.0.1:29206", "203.0.113.5:29206"]
        );
        // `*:port`: the learned address with that port; left out until one is learned.
        r.public = vec!["*:29300".into(), "10.8.0.1:29206".into()];
        r.mapped = None;
        assert_eq!(quic_addresses_of(&r), ["10.8.0.1:29206"]);
        r.learned_v4 = Some("203.0.113.9:41000".parse().unwrap());
        assert_eq!(
            quic_addresses_of(&r),
            ["203.0.113.9:29300", "10.8.0.1:29206"]
        );
        assert!(idn_nat::punch::valid_public("*:29300"));
        r.quic = false;
        assert!(quic_addresses_of(&r).is_empty());
    }

    /// A bad entry refuses the whole setting and is named; repeats are dropped.
    #[test]
    fn the_public_addresses_are_checked_as_a_whole() {
        let given = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            quic_public_checked(&given(&["10.8.0.1:29206", "10.8.0.1:29206 "])).unwrap(),
            ["10.8.0.1:29206"]
        );
        let e =
            quic_public_checked(&given(&["10.8.0.1:29206", "wss://hub.example.com"])).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("wss://hub.example.com"), "{e}");
    }

    /// The offer goes out again when the list changes: its key covers every address.
    #[test]
    fn the_offer_key_covers_the_whole_list() {
        let offer = |quic: &[&str]| idn_link::punch::Offer {
            quic: quic.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let one = offer(&["10.8.0.1:29206"]);
        let two = offer(&["10.8.0.1:29206", "203.0.113.5:29206"]);
        let swapped = offer(&["203.0.113.5:29206", "10.8.0.1:29206"]);
        assert_ne!(one.key(), two.key());
        assert_ne!(two.key(), swapped.key());
    }
}
