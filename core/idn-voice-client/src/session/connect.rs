//! Connecting: QUIC first, then each WebSocket; overlapping tries while reconnecting; the
//! back-off between failures; and the session's retry loop around each connection's
//! life (`drive`).

use super::LIVED;
use super::drive::{drive, every, requeue};
use super::state::Shared;
use crate::LockOk as _;
use crate::config::TransportChoice;
use crate::conn::{self, Conn, Refused};
use crate::event::Event;
use idn_common::backoff::Backoff;
use idn_voice_audio::reason::bye;
use serde_json::Value;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

/// A task aborted when dropped.
pub(super) struct Task<T>(pub(super) JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> Future for Task<T> {
    type Output = Option<T>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        Pin::new(&mut self.0).poll(cx).map(Result::ok)
    }
}

/// A candidate's result, or never while there is none.
pub(super) async fn finished<T>(c: &mut Option<Task<T>>) -> Option<T> {
    match c {
        Some(t) => t.await,
        None => std::future::pending().await,
    }
}

pub(super) type Connected = Result<(Conn, Value), Refused>;

/// One connection made: QUIC first (within `link_connect_ms`), then each WebSocket. QUIC's
/// port with no room now (busy): QUIC again soon, the WebSocket not tried meanwhile, a few
/// times in a row (`link_busy`); past them, as QUIC failing.
async fn connect(sh: &Shared) -> Connected {
    let (resume, link) = {
        let st = sh.state.lock_ok();
        (st.resume(), st.link)
    };
    let cfg = &sh.cfg;
    let mut last = None;
    if let Some(to) = sh.quic_target() {
        match timeout(
            to.budget(link.connect),
            conn::quic(cfg, &to, &sh.endpoints, link.times(), resume.as_ref()),
        )
        .await
        {
            Ok(Ok(c)) => {
                sh.busy.lock_ok().reset();
                return Ok(c);
            }
            Ok(Err(Refused::Busy { why, .. })) => {
                let soon = sh.busy.lock_ok().busy();
                match soon {
                    Some(wait) => {
                        return Err(Refused::Busy {
                            why,
                            again_in: Some(wait),
                        });
                    }
                    None => last = Some(Refused::Other(why)),
                }
            }
            Ok(Err(e)) => {
                sh.busy.lock_ok().reset();
                last = Some(e);
            }
            Err(_) => {
                sh.busy.lock_ok().reset();
                last = Some(Refused::Other(format!(
                    "QUIC: no answer in {} ms",
                    link.connect.as_millis()
                )))
            }
        }
    }
    if cfg.transport != TransportChoice::Quic {
        let within = Duration::from_millis(cfg.ws_connect_ms);
        for url in &cfg.urls {
            match timeout(within, conn::websocket(cfg, url, resume.as_ref())).await {
                Ok(Ok(c)) => return Ok(c),
                Ok(Err(Refused::Credential(e))) => return Err(Refused::Credential(e)),
                Ok(Err(e)) => last = Some(e),
                Err(_) => {
                    last = Some(Refused::Other(format!(
                        "{url}: no answer in {} ms",
                        cfg.ws_connect_ms
                    )))
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| Refused::Other("nowhere to connect".into())))
}

/// At most this many connection tries at once while reconnecting.
const TRIES: usize = 3;

/// [`connect`], a fresh try started every `retry_overlap_ms` while the earlier ones
/// still wait (at most [`TRIES`] at once), the first connection taken. A try begun in a
/// dead zone (its packets lost) no longer holds the session for its whole timeout after
/// the network is back (a lab check: 10 s more of the talk lost). Tries that fail at once
/// (refused) aren't overlapped: once none is left waiting, the back-off.
/// Each try's result with the network changes counted when it began (a change after
/// that gives up the WebSocket it makes; one before it is no reason).
async fn connect_overlapped(sh: &Shared) -> Result<(Conn, Value, u64), Refused> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let one = move || async move {
        let net_at = sh.net_gen.load(Ordering::SeqCst);
        connect(sh).await.map(|(c, hello)| (c, hello, net_at))
    };
    let mut tries = FuturesUnordered::new();
    tries.push(one());
    let gap = Duration::from_millis(sh.cfg.retry_overlap_ms);
    if gap.is_zero() {
        return tries.next().await.expect("one try");
    }
    let mut more = every(Instant::now() + gap, gap);
    // The network changes counted when the newest try began: a wakeup for a change
    // from before it (a permit left from while connected) starts nothing.
    let mut newest = sh.net_gen.load(Ordering::SeqCst);
    loop {
        tokio::select! {
            Some(r) = tries.next() => match r {
                Ok(c) => return Ok(c),
                Err(Refused::Credential(e)) => return Err(Refused::Credential(e)),
                Err(e) if tries.is_empty() => return Err(e),
                Err(_) => {}
            },
            _ = more.tick(), if tries.len() < TRIES => {
                newest = sh.net_gen.load(Ordering::SeqCst);
                tries.push(one());
            }
            // A new network since the newest try began: a try on it now, not after the
            // ones begun on the old one give up (one more than the usual most).
            _ = sh.net.notified(), if tries.len() <= TRIES => {
                let now = sh.net_gen.load(Ordering::SeqCst);
                if now > newest {
                    newest = now;
                    tries.push(one());
                }
            }
        }
    }
}

/// How a connection ended.
pub(super) enum End {
    /// The app closed the client.
    Closed,
    /// The server ended the session for good (`bye`).
    Bye(String),
    /// The link went: connect again and resume.
    Dropped(String),
}

/// The first wait after a failure, and the longest (VOICE-CLIENT.md §6).
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(10);
/// Each wait up to this much shorter, at random: a site's handsets that lost the server
/// together (a restart) don't all try again in the same instants.
const RETRY_JITTER: f64 = 0.3;

/// The waits between failed tries: 1, 2, 4, 8, then 10 s (VOICE-CLIENT.md §6), each up
/// to [`RETRY_JITTER`] shorter, by the shared back-off.
fn backoff() -> Backoff {
    Backoff::new(RETRY_FIRST, RETRY_MOST).jitter(RETRY_JITTER)
}

/// Whether the `in_a_row`th session in a row taken by another connection of this handset
/// just after connecting (within [`LIVED`]) is one of this client's own overlapping tries:
/// at most [`TRIES`] - 1 land after the one kept, so resumed at once. More is another copy
/// of the app connecting at the same moments: the two would take the session from each
/// other in a tight loop for ever, so each next try waits the growing back-off, until one
/// copy lives long enough to be told and ends.
fn taken_by_own_try(in_a_row: u32) -> bool {
    in_a_row < TRIES as u32
}

/// The session until closed or ended for good.
pub(crate) async fn run(sh: Arc<Shared>, mut close: watch::Receiver<bool>) {
    let mut attempt = 0u32;
    let mut wait = backoff();
    // Sessions taken by another connection of this handset, in a row.
    let mut taken = 0u32;
    // Of them just after connecting, in a row.
    let mut taken_young = 0u32;
    loop {
        let r = tokio::select! {
            r = connect_overlapped(&sh) => r,
            _ = async { let _ = close.wait_for(|c| *c).await; } => break,
        };
        let why = match r {
            Ok((c, hello, net_at)) => {
                let began = Instant::now();
                match drive(&sh, c, hello, net_at, &mut close).await {
                    End::Closed => break,
                    End::Bye(why) => {
                        sh.emit(Event::Closed { why });
                        break;
                    }
                    End::Dropped(why) => {
                        // Held from now until the next connection; what wasn't
                        // confirmed goes again then.
                        sh.disconnected();
                        requeue(&sh);
                        // Taken by another connection of this handset just after
                        // connecting: one of this client's own overlapping tries, which
                        // land within moments of each other: resumed at once, not
                        // counted (more in a row: the back-off, `taken_by_own_try`).
                        // Resumed elsewhere later, three times in a row with no other end
                        // between: another copy of the app holds this session's token,
                        // and the two would take it from each other for good: this one
                        // ends.
                        let young = (why == bye::RESUMED_ELSEWHERE || why == bye::TAKEN_OVER)
                            && began.elapsed() < LIVED;
                        taken_young = if young { taken_young + 1 } else { 0 };
                        let own_try = young && taken_by_own_try(taken_young);
                        if why == bye::RESUMED_ELSEWHERE && !young {
                            taken = if began.elapsed() > Duration::from_secs(60) {
                                1
                            } else {
                                taken + 1
                            };
                            if taken >= 3 {
                                sh.emit(Event::Closed {
                                    why: "another connection of this handset keeps taking its session".into(),
                                });
                                break;
                            }
                        } else if !young {
                            taken = 0;
                        }
                        if began.elapsed() >= LIVED || why == bye::QUIC_OFF || own_try {
                            attempt = 0;
                            wait.reset();
                            sh.emit(Event::Reconnecting { attempt, why });
                            continue;
                        }
                        why
                    }
                }
            }
            Err(Refused::Credential(why)) => {
                sh.emit(Event::Error {
                    what: None,
                    error: why.clone(),
                    code: None,
                    channel: None,
                });
                sh.emit(Event::Closed { why });
                break;
            }
            // QUIC's port had no room now: again after its own short wait, the back-off
            // not grown.
            Err(Refused::Busy { why, again_in }) => {
                attempt += 1;
                sh.emit(Event::Reconnecting { attempt, why });
                let soon = again_in.unwrap_or(RETRY_FIRST);
                tokio::select! {
                    _ = tokio::time::sleep(soon) => {}
                    _ = async { let _ = close.wait_for(|c| *c).await; } => break,
                }
                continue;
            }
            Err(Refused::Other(why)) => why,
        };
        attempt += 1;
        sh.emit(Event::Reconnecting { attempt, why });
        tokio::select! {
            _ = tokio::time::sleep(wait.next()) => {}
            _ = sh.net.notified() => {}
            _ = async { let _ = close.wait_for(|c| *c).await; } => break,
        }
    }
    sh.disconnected();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1, 2, 4, 8, then 10 s, each up to 30 % shorter at random (a site's handsets that
    /// lost the server together spread out); after a reset, 1 s again.
    #[test]
    fn the_back_off_grows_to_ten_seconds_with_jitter() {
        let mut b = backoff();
        for plain in [1.0, 2.0, 4.0, 8.0, 10.0, 10.0, 10.0] {
            let w = b.next().as_secs_f64();
            assert!(
                w <= plain && w >= plain * (1.0 - RETRY_JITTER) - 1e-9,
                "{w} for {plain}"
            );
        }
        b.reset();
        assert!(b.next() <= RETRY_FIRST);
    }

    /// The waits of the cases the browser library's tests read too.
    #[test]
    fn the_back_off_of_the_shared_cases() {
        let rules = crate::rules::part("backoff");
        assert_eq!(rules["lived_ms"], LIVED.as_millis() as u64);
        assert_eq!(rules["random_part"], RETRY_JITTER);
        let mut b = backoff();
        for (i, w) in rules["waits"].as_array().unwrap().iter().enumerate() {
            assert_eq!(w["failures"], i + 1, "one wait a failure, in order");
            let ms = b.next().as_secs_f64() * 1_000.0;
            let (most, least) = (
                w["most_ms"].as_f64().unwrap(),
                w["least_ms"].as_f64().unwrap(),
            );
            assert!(ms <= most + 1e-3 && ms >= least - 1e-3, "{ms} for {w}");
        }
    }

    /// Taken just after connecting: the first two in a row are this client's own
    /// overlapping tries (resumed at once); a third is another copy of the app, and the
    /// next try waits the back-off.
    #[test]
    fn takes_just_after_connecting_beyond_the_own_tries_wait() {
        assert!(taken_by_own_try(1));
        assert!(taken_by_own_try(2));
        assert!(!taken_by_own_try(3));
        assert!(!taken_by_own_try(20));
    }
}
