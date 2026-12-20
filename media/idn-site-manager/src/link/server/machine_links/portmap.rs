//! Port mapping on the router for the QUIC port.

use super::*;

// ---- port mapping on the router (idn-link.md §L.4.4)

/// The name the QUIC port's mapping goes by in the router's list.
pub(super) const PORTMAP_DESCRIPTION: &str = "IDN Site Manager QUIC";
/// How long a delete on the router is waited for when port mapping is turned off.
pub(super) const UNMAP_WITHIN: Duration = Duration::from_secs(2);

impl SiteManager {
    /// Turns port mapping on the router on or off, kept on the volume; the port is mapped
    /// (or the mapping deleted) at once.
    pub fn set_portmap(&self, on: bool) -> io::Result<()> {
        self.update_settings(|s| s.portmap = Some(on))?;
        self.portmap_now(on);
        Ok(())
    }

    /// Port mapping turned on or off (already kept): mapped, or the mapping deleted, at
    /// once.
    pub(in crate::link::server) fn portmap_now(&self, on: bool) {
        self.0.reach.lock_ok().portmap = on;
        self.0.portmap_now.notify_one();
    }

    /// Keeps the QUIC port mapped on the router while port mapping is on: at the start, at
    /// half each lease, and at once when it is turned on; the mapping deleted when it is
    /// turned off. A failure is logged once (until it changes or a mapping works) and
    /// tried again after a growing wait; machines meanwhile use the other ways.
    pub(in crate::link::server) async fn keep_port_mapped(self) {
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
            let on = {
                let r = self.0.reach.lock_ok();
                r.quic && r.portmap
            };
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
                            idn_open_protocol::log::log(&format!(
                                "site manager: port mapping: {e} (machines use the other ways)"
                            ));
                            said = Some(e.clone());
                        }
                        self.0.reach.lock_ok().portmap_error = Some(e);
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
                    let _ = tokio::time::timeout(d, self.0.portmap_now.notified()).await;
                }
                None => self.0.portmap_now.notified().await,
            }
        }
    }

    /// Maps (or renews) the QUIC port and offers the address; when to renew. The router
    /// is asked holding `portmap_busy`, so a delete on a stop waits for it (and deletes
    /// what it made); one that comes once the stop began asks nothing.
    pub(super) async fn map_port(&self) -> io::Result<Duration> {
        let _busy = self.0.portmap_busy.lock().await;
        if self.stopping() {
            return Err(err("the Site Manager is stopping"));
        }
        let q = self.0.quic.lock_ok().clone();
        let Some(q) = q else {
            return Err(err("QUIC is off on this Site Manager"));
        };
        let local = q.local_addr()?;
        let want = idn_nat::portmap::Want {
            local_ip: idn_nat::portmap::ipv4_to_map(local)?,
            port: local.port(),
            lease: Duration::from_secs(self.link_timings().portmap_lease_s),
            gateway: self.0.cfg.portmap_gateway,
            description: PORTMAP_DESCRIPTION.to_owned(),
        };
        let held = self.0.mapping.lock_ok().clone();
        let m = idn_nat::portmap::map(&want, held.as_ref()).await?;
        let outside = *m.external.ip();
        if !idn_nat::portmap::public_v4(outside) {
            // A forward behind another NAT (the provider's) reaches no one: not kept.
            let _ = tokio::time::timeout(Duration::from_secs(3), idn_nat::portmap::unmap(&m)).await;
            *self.0.mapping.lock_ok() = None;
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
        *self.0.mapping.lock_ok() = Some(m);
        let changed = {
            let mut r = self.0.reach.lock_ok();
            let changed = r.mapped.as_deref() != Some(external.as_str());
            r.mapped = Some(external.clone());
            r.mapped_via = Some(via);
            r.mapped_until_ms = until;
            r.portmap_error = None;
            changed
        };
        if changed {
            idn_open_protocol::log::log(&format!(
                "site manager: the router forwards {external} to QUIC ({})",
                via.name()
            ));
            // Only a new address goes out again: a renewal that keeps it doesn't cut short
            // the wait of machines whose last attempt failed (`Offer::key`).
            self.0.offers.send_modify(|n| *n += 1);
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
    pub(super) fn mapping_failed(&self, wait: Duration) -> Duration {
        let until = {
            let r = self.0.reach.lock_ok();
            r.mapped.as_ref().map(|_| r.mapped_until_ms)
        };
        match until {
            Some(0) | None => wait,
            Some(t) => {
                let left = t - wire::now_ms();
                if left <= 0 {
                    *self.0.mapping.lock_ok() = None;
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
    pub async fn release_port_mapping(&self, within: Duration) {
        let _ = tokio::time::timeout(within, async {
            let _busy = self.0.portmap_busy.lock().await;
            self.release_held(within).await;
        })
        .await;
        self.withdraw_mapped();
    }

    /// [`release_port_mapping`](Self::release_port_mapping)'s delete, `portmap_busy`
    /// held by the caller; the router waited for `within` at most.
    pub(super) async fn release_held(&self, within: Duration) {
        let held = self.0.mapping.lock_ok().take();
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
            idn_open_protocol::log::log(&format!("site manager: port mapping: {said}"));
        }
        self.withdraw_mapped();
    }

    /// The mapped address no longer offered; the offer sent again if it was.
    pub(super) fn withdraw_mapped(&self) {
        let had = {
            let mut r = self.0.reach.lock_ok();
            let had = r.mapped.take().is_some();
            r.mapped_via = None;
            r.mapped_until_ms = 0;
            if !r.portmap {
                r.portmap_error = None;
            }
            had
        };
        if had {
            self.0.offers.send_modify(|n| *n += 1);
        }
    }
}
