//! A link on the WebSocket moved to QUIC (idn-link.md §L.4.3, §L.4.4): the Site
//! Manager's offer, its addresses tried directly, then hole punching; QUIC tried again
//! now and then while on the WebSocket.

use super::*;
use idn_common::code::{Code, Refusal};

/// While on the WebSocket, QUIC is tried again after the first of these, the wait
/// doubling up to the last (`IDN_LINK_QUIC_RETRY_S`, idn-link.md §L.4.3).
const QUIC_RECHECK_FIRST: Duration = Duration::from_secs(10);
const QUIC_RETRY_DEFAULT: Duration = Duration::from_secs(300);
const QUIC_RETRY_RANGE: (u64, u64) = (10, 3600);

/// The longest wait between QUIC tries while on the WebSocket: `IDN_LINK_QUIC_RETRY_S`
/// (seconds, 10-3600) or [`QUIC_RETRY_DEFAULT`].
pub(super) fn quic_retry_max() -> Duration {
    quic_retry_from(idn_common::switches::value("IDN_LINK_QUIC_RETRY_S").as_deref())
}

fn quic_retry_from(v: Option<&str>) -> Duration {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s.clamp(QUIC_RETRY_RANGE.0, QUIC_RETRY_RANGE.1)))
        .unwrap_or(QUIC_RETRY_DEFAULT)
}

/// The wait before QUIC try `n` (0: the first) while on the WebSocket: 10 s, doubling,
/// at most `max`. A try missed while the network came back is made again within seconds.
pub(super) fn quic_recheck_wait(n: u32, max: Duration) -> Duration {
    QUIC_RECHECK_FIRST
        .saturating_mul(1u32 << n.min(16))
        .min(max)
}

impl LinkClient {
    /// The Site Manager's offer arrived (idn-link.md §L.4.4): its timings taken, its addresses tried.
    pub(super) fn offered(&self, payload: &[u8]) -> (u8, Vec<u8>) {
        let Ok(offer) = serde_json::from_slice::<Offer>(payload) else {
            return wire::refused(wire::ST_ERROR, Code::BadRequest.why("not an offer"));
        };
        let t = offer.timings.clamped();
        self.0
            .upgrade
            .ping_s
            .store(t.ping_s, std::sync::atomic::Ordering::Relaxed);
        self.0
            .upgrade
            .retry
            .lock_ok()
            .offered(&offer, std::time::Instant::now());
        self.0.upgrade.offer.send_replace(Some(offer));
        (wire::ST_OK, Vec::new())
    }

    /// Moves this WebSocket link to QUIC when the offer's addresses answer: tried when an
    /// offer comes, again after a growing wait when they don't. Returns the QUIC link and
    /// how it was reached once one works, after the batch on its way has its answer (so a
    /// batch isn't sent on both); never otherwise.
    pub(super) async fn upgrade(
        &self,
        link: &Link,
        creds: &Arc<DeviceCreds>,
    ) -> (Link, &'static str) {
        let mut offers = self.0.upgrade.offer.subscribe();
        let mut said: Option<String> = None;
        loop {
            let offer = offers.borrow_and_update().clone().filter(Offer::any);
            let due = offer.as_ref().and_then(|_| {
                self.0
                    .upgrade
                    .retry
                    .lock_ok()
                    .due_in(std::time::Instant::now())
            });
            let (Some(offer), Some(due)) = (offer, due) else {
                if offers.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
                continue;
            };
            if !due.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(due) => {}
                    r = offers.changed() => {
                        if r.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                }
                continue;
            }
            let tried = self.try_quic(link, &offer, creds).await;
            // The door had no room: tried again soon, not a failure (`crate::busy`);
            // nothing said or reported while the tries last.
            let soon = matches!(tried, Err((_, true)))
                && self
                    .0
                    .upgrade
                    .retry
                    .lock_ok()
                    .busy(std::time::Instant::now());
            match tried {
                Err((why, _)) if soon => {
                    if said.as_deref() != Some("busy") {
                        idn_open_protocol::log::log(&format!(
                            "link: the Site Manager's door is busy, QUIC again soon: {why}"
                        ));
                        said = Some("busy".to_owned());
                    }
                }
                Ok((q, via)) => {
                    self.0.upgrade.retry.lock_ok().succeeded();
                    self.0.status.lock_ok().quic_error = None;
                    idn_open_protocol::log::log(&format!(
                        "link: the link moved to QUIC ({via}, {})",
                        q.remote
                    ));
                    let sending = self.0.upgrade.sending.lock();
                    let _ = tokio::time::timeout(Duration::from_secs(10), sending).await;
                    return (q, via);
                }
                Err((why, busy)) => {
                    // (Busy past its tries: `Retry::busy` counted it a failure already.)
                    if !busy {
                        self.0
                            .upgrade
                            .retry
                            .lock_ok()
                            .failed(std::time::Instant::now());
                    }
                    self.0.status.lock_ok().quic_error = Some(why.clone());
                    if said.as_ref() != Some(&why) {
                        idn_open_protocol::log::log(&format!(
                            "link: staying on the WebSocket: {why}"
                        ));
                        said = Some(why.clone());
                    }
                    let body = serde_json::json!({ "ok": false, "why": why });
                    let it = Item::new(
                        wire::OP_LINK,
                        punch::RESULT,
                        serde_json::to_vec(&body).unwrap_or_default(),
                    );
                    let _ = ask(link, &it, Duration::from_secs(10)).await;
                }
            }
        }
    }

    /// One attempt at the offer: each address offered in turn, one after another (each
    /// waited for `quic_timeout_s`), then hole punching. Failed: why, and whether a door
    /// that answered had no room ([`crate::busy`]).
    async fn try_quic(
        &self,
        link: &Link,
        offer: &Offer,
        creds: &Arc<DeviceCreds>,
    ) -> Result<(Link, &'static str), (String, bool)> {
        let t = offer.timings.clamped();
        let name =
            crate::tls::site_name_of_anchor(&creds.anchor).map_err(|e| (e.to_string(), false))?;
        let mut busy = false;
        // Addresses that failed alike said once ("QUIC at a, b: no answer …"), so the
        // reason stays short with several offered.
        let mut direct: Vec<(String, Vec<&str>)> = Vec::new();
        for a in &offer.quic {
            let tls = crate::tls::client_config(creds).map_err(|e| (e.to_string(), false))?;
            let why = match tokio::time::timeout(
                t.quic_timeout(),
                transport::connect_quic(a, tls, &name),
            )
            .await
            {
                Ok(Ok(l)) => return Ok((l, "direct")),
                Ok(Err(e)) => {
                    busy |= crate::busy::classify(&e) == crate::busy::Attempt::Busy;
                    e.to_string()
                }
                Err(_) => "no answer (the port isn't forwarded, or UDP is blocked)".to_owned(),
            };
            match direct.iter_mut().find(|(w, _)| *w == why) {
                Some((_, at)) => at.push(a.as_str()),
                None => direct.push((why, vec![a.as_str()])),
            }
        }
        let mut whys: Vec<String> = direct
            .into_iter()
            .map(|(why, at)| format!("QUIC at {}: {why}", at.join(", ")))
            .collect();
        // One address per family the Site Manager could learn, IPv4 first.
        for p in &offer.punch {
            match self.punch(link, p, offer, creds, &name, &mut busy).await {
                Ok(l) => return Ok((l, "punched")),
                Err(e) => whys.push(e),
            }
        }
        Err((whys.join("; "), busy))
    }

    /// Hole punching (idn-link.md §L.4.4): this machine's public address learned by STUN from the
    /// socket QUIC will use, sent to the Site Manager (which punches towards it from its
    /// QUIC socket and answers with its own address as of now), a few packets sent
    /// towards the Site Manager, then QUIC from the same socket (sending `name`, the
    /// site's). `busy` set when that QUIC's door had no room.
    async fn punch(
        &self,
        link: &Link,
        sm: &str,
        offer: &Offer,
        creds: &Arc<DeviceCreds>,
        name: &str,
        busy: &mut bool,
    ) -> Result<Link, String> {
        let sm: SocketAddr = sm
            .parse()
            .map_err(|_| format!("hole punching failed: {sm} isn't an address"))?;
        let stun = idn_nat::StunOptions {
            servers: offer.stun.clone(),
            timeout: Duration::from_secs(3),
            ..Default::default()
        };
        let prepared = idn_nat::punch::prepare(&stun, sm).await?;
        let body = serde_json::json!({ "addr": prepared.public.to_string() });
        let it = Item::new(
            wire::OP_LINK,
            punch::PUNCH,
            serde_json::to_vec(&body).unwrap_or_default(),
        );
        // Longer than the Site Manager may take to check its own address (`PUNCH_WAIT`).
        let (st, answer) = ask(link, &it, punch::PUNCH_WAIT)
            .await
            .map_err(|e| format!("hole punching failed: asking the Site Manager: {e}"))?;
        if st != wire::ST_OK {
            return Err(format!(
                "hole punching failed: the Site Manager said {}",
                Refusal::read(&answer, Code::MachineRefused)
            ));
        }
        // Its address now (the router may have moved it since the offer), if it is one.
        let now = serde_json::from_slice::<serde_json::Value>(&answer)
            .ok()
            .and_then(|a| a.get("addr")?.as_str()?.parse::<SocketAddr>().ok())
            .filter(|a| idn_nat::stun::usable(a) && a.is_ipv6() == sm.is_ipv6())
            .unwrap_or(sm);
        let sock = idn_nat::punch::open_towards(prepared, now, &idn_nat::PunchOptions::default())
            .await
            .map_err(|e| format!("hole punching failed: {e}"))?;
        let tls = crate::tls::client_config(creds).map_err(|e| e.to_string())?;
        transport::connect_quic_from(sock, now, tls, offer.timings.quic_timeout(), name)
            .await
            .map_err(|e| {
                *busy |= crate::busy::classify(&e) == crate::busy::Attempt::Busy;
                format!(
                    "hole punching failed: no QUIC answer from {now} ({e}): a symmetric NAT \
                     or a firewall on the way"
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_is_tried_again_soon_after_falling_back_then_less_often() {
        let max = quic_retry_from(None);
        assert_eq!(max, Duration::from_secs(300));
        let waits: Vec<u64> = (0..7)
            .map(|n| quic_recheck_wait(n, max).as_secs())
            .collect();
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(quic_recheck_wait(u32::MAX, max), max);
        assert_eq!(quic_retry_from(Some("60")), Duration::from_secs(60));
        assert_eq!(quic_retry_from(Some("1")), Duration::from_secs(10));
        assert_eq!(quic_retry_from(Some("99999")), Duration::from_secs(3600));
        assert_eq!(quic_retry_from(Some("soon")), max);
    }
}
