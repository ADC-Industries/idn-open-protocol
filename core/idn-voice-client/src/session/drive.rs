//! One connection's life: reading and answering, sending what the outbox holds (a backlog
//! at its pace), pinging and noticing a dead link, and on the WebSocket trying QUIC again
//! and moving the session over when it connects.

use super::LIVED;
use super::connect::{Connected, End, Task, finished};
use super::handle::Handled;
use super::state::{Link, Shared};
use crate::LockOk as _;
use crate::conn::{self, Conn, Refused, Wire};
use crate::event::{Event, Transport};
use crate::outbox::{Cmd, Item, Outbox};
use idn_nat::upgrade::{self, Upgrade, UpgradeTimings};
use idn_voice_audio::reason::bye;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, timeout};

/// Whether a `bye` that comes while a QUIC candidate is being tried means the server moved
/// the session to the candidate: resumed there, or, its resume refused (the token no
/// longer kept), a fresh session there that took this one over. Either way the candidate
/// is the session now (a handset that stopped for good on the second went silent).
fn moved_to_candidate(why: &str) -> bool {
    why == bye::RESUMED_ELSEWHERE || why == bye::TAKEN_OVER
}

/// How a `bye` ends the connection (`young`: it came within [`LIVED`] of connecting):
/// resumed for the reasons that are resumed, and for a take-over so soon (by one of this
/// client's own overlapping tries that connected afresh after it, the resume window over,
/// not by another copy of the app: that one is told when it's been on for a while, and
/// ends); else for good.
fn bye_end(why: String, young: bool) -> End {
    if bye::resumable(&why) || (why == bye::TAKEN_OVER && young) {
        End::Dropped(why)
    } else {
        End::Bye(why)
    }
}

/// How long a `ping` may go unanswered, with nothing else from the server either, before
/// the link counts as dead: the time a connection is given (`link_connect_ms`), at least
/// 2 s. QUIC's own idle timeout (30 s) alone let a path that died without a word (UDP
/// blocked mid-talk) hold the session on it that long.
fn unanswered(link: &Link) -> Duration {
    link.connect.max(Duration::from_secs(2))
}

/// When to try QUIC after a `link` message offers it: 1 s, plus up to 4 s more that
/// differs between clients.
fn offered_soon() -> Duration {
    upgrade::spread(Duration::from_secs(1), Duration::from_secs(4))
}

/// The QUIC retry policy on the WebSocket: `link_retry_s` after each try, not growing. A
/// QUIC link that ends ends the connection (the next one starts its own), so `stable`
/// isn't used.
fn retry_timings(link: &Link) -> UpgradeTimings {
    UpgradeTimings::fixed(link.retry)
}

/// A timer from `start` every `period`; ticks missed (a stalled loop, a branch turned
/// off for a while) are not made up in a burst.
pub(super) fn every(start: Instant, period: Duration) -> tokio::time::Interval {
    let mut i = tokio::time::interval_at(start, period);
    i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    i
}

/// Sends what the outbox holds into `conn`, in order: commands as they come up, live
/// packets at once, a backlog one packet a call (`paced`: the pace's tick; not paced, a
/// backlog waits for it). A full writer leaves the rest for later. Commands that waited
/// past their limit go first, not sent late; the app is told of each (the outbox's lock
/// let go).
fn drain(sh: &Shared, conn: &Conn, paced: bool) {
    let expired = {
        let mut ob = sh.outbox.lock_ok();
        let expired = ob.expire_cmds(Instant::now());
        send_waiting(sh, &mut ob, conn, paced);
        expired
    };
    if expired {
        sh.report_dropped_cmds();
    }
}

/// [`drain`]'s sending, under the outbox's lock.
fn send_waiting(sh: &Shared, ob: &mut Outbox, conn: &Conn, paced: bool) {
    let backlog = ob.backlog();
    if backlog && !paced {
        return;
    }
    let mut sounds = 0;
    while let Some(item) = ob.front() {
        let w = match item {
            // (Each start with the number it gets as it goes.)
            Item::Talk { json, on: true, .. } => Wire::Json(ob.start_json(json)),
            Item::Talk { json, .. } | Item::Cmd(Cmd { json, .. }) => Wire::Json(json.clone()),
            Item::Sound { .. } if backlog && sounds == 1 => break,
            Item::Sound { bytes, .. } => {
                sounds += 1;
                Wire::Sound(bytes.clone())
            }
        };
        let n = match &w {
            Wire::Json(t) => t.len(),
            Wire::Sound(b) | Wire::Datagram(b) => b.len(),
        };
        if conn.tx.try_send(w).is_err() {
            break;
        }
        sh.written.fetch_add(n as u64 + 8, Ordering::Relaxed);
        ob.sent();
    }
}

/// A `ping`, marked in the outbox with when it went and the bytes written up to it: its
/// `pong` confirms what was sent before it. Not sent while the writer's queue is full (a
/// slow uplink still sending what came before: the loop isn't held up, and the idle
/// timeout still counts): None. Sent: its mark.
fn ping(sh: &Shared, conn: &Conn) -> Option<(Instant, u64)> {
    let p = Wire::Json(json!({"t": "ping"}).to_string());
    conn.tx.try_send(p).ok()?;
    let mark = (Instant::now(), sh.written.load(Ordering::Relaxed));
    sh.outbox.lock_ok().ping(mark.0, mark.1);
    Some(mark)
}

/// The least uplink a `ping` is given time for, bytes a second (32 kbit/s): one behind
/// a held talk's burst (sent at 4× real time) waits for it to go out first, and a slow
/// uplink is not taken for a dead one (it was, again and again, with the
/// backlog sent once more each time).
const UPLINK_FLOOR: f64 = 4_000.0;

/// Bytes ahead of a `ping` given no extra time: a live talk's few seconds (pings go
/// every second while anything is unconfirmed), so a dead link under a live talk is
/// still noticed at `link_connect_ms` (a lab check on Beta23 10:13: 6.8 s, not 3).
const LIVE_AHEAD: u64 = 32_000;

/// What tells a live connection from a dead one: when anything last came from the
/// server, the bytes up to the last `ping` answered, and since when no ping could be sent
/// (the writer full) with the bytes written then. The pings not yet answered are the
/// outbox's marks.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Liveness {
    last_rx: Instant,
    confirmed: u64,
    /// Counted as a ping that went, so a link that dies under a full writer is still
    /// noticed in seconds, not at the idle timeout.
    blocked: Option<(Instant, u64)>,
}

impl Liveness {
    /// A connection made `now`, `written` bytes handed to writers so far.
    fn new(now: Instant, written: u64) -> Liveness {
        Liveness {
            last_rx: now,
            confirmed: written,
            blocked: None,
        }
    }

    /// A ping sent (the writer no longer counted as blocked), or not (the writer full:
    /// blocked from `now`, if it wasn't, `written` bytes written then).
    fn pinged(&mut self, sent: Option<(Instant, u64)>, now: Instant, written: u64) {
        match sent {
            Some(_) => self.blocked = None,
            None => {
                self.blocked.get_or_insert((now, written));
            }
        }
    }

    /// When the link counts as dead: the oldest unanswered ping's time (or the blocked
    /// writer's), whichever comes first; `None` while nothing waits for an answer.
    fn dead_at(&self, oldest_ping: Option<(Instant, u64)>, link: &Link) -> Option<Instant> {
        oldest_ping
            .into_iter()
            .chain(self.blocked)
            .map(|p| dead_at(p, self.confirmed, self.last_rx, link))
            .min()
    }
}

/// When the oldest unanswered `ping` makes the link dead: `unanswered` after it went (or
/// after anything last came), plus the time the bytes sent ahead of it and not yet
/// confirmed, past [`LIVE_AHEAD`], take at [`UPLINK_FLOOR`].
///
/// What comes from the server meanwhile shows only the way down works: it puts the
/// deadline off, but never past three times `unanswered` after the ping (a handset
/// whose uplink died while it heard others talk noticed only when the server gave up
/// on it, a lab check on Beta23 11:48).
fn dead_at(ping: (Instant, u64), confirmed: u64, last_rx: Instant, link: &Link) -> Instant {
    let ahead = ping.1.saturating_sub(confirmed).saturating_sub(LIVE_AHEAD) as f64;
    let extra = Duration::from_secs_f64(ahead / UPLINK_FLOOR);
    let quiet = ping.0.max(last_rx) + unanswered(link) + extra;
    quiet.min(ping.0 + unanswered(link) * 3 + extra)
}

/// The connection changed under a talk: what wasn't confirmed goes again, after the
/// talk is started again.
pub(super) fn requeue(sh: &Shared) {
    let held = sh.held_talk();
    sh.outbox.lock_ok().requeue(held);
    sh.out_ready.notify_one();
}

/// The session moved to `next` (QUIC, from the WebSocket): the old connection let go
/// without a word (the server moved the session already, and ended its talk: what wasn't
/// confirmed there goes again here). Its `hello` handled; `net_at` and `live` afresh.
fn take_over(
    sh: &Arc<Shared>,
    conn: &mut Conn,
    (next, hello): (Conn, Value),
    net_at: &mut u64,
    live: &mut Liveness,
) -> Handled {
    *conn = next;
    sh.busy.lock_ok().reset();
    *net_at = sh.net_gen.load(Ordering::SeqCst);
    *live = Liveness::new(Instant::now(), sh.written.load(Ordering::Relaxed));
    requeue(sh);
    sh.connected_on(conn);
    sh.emit(Event::Connected(conn.transport));
    sh.on_json(&hello.to_string(), true)
}

/// One connection's life, with moves to QUIC. `net_at`: the network changes counted when
/// it was made.
pub(super) async fn drive(
    sh: &Arc<Shared>,
    mut conn: Conn,
    hello: Value,
    mut net_at: u64,
    close: &mut watch::Receiver<bool>,
) -> End {
    let start = Instant::now();
    sh.connected_on(&conn);
    sh.emit(Event::Connected(conn.transport));
    let mut h = sh.on_json(&hello.to_string(), true);
    let mut link = sh.link();
    // Anything from the server shows the link lives; nothing for `idle_timeout_s`: dead.
    let mut live = Liveness::new(start, sh.written.load(Ordering::Relaxed));
    let mut ping_every = every(start + link.ping, link.ping);
    // QUIC was tried first when connecting: on the WebSocket, again a `link_retry_s` on.
    let mut retry = Upgrade::new(retry_timings(&link));
    retry.try_at((start + link.retry).into_std());
    // While anything sent is unconfirmed: a ping a second (at most that much is sent
    // twice after a silent drop).
    let mut confirm = every(start + Duration::from_secs(1), Duration::from_secs(1));
    let mut pace_period = sh.outbox.lock_ok().pace();
    let mut pace = every(start, pace_period);
    let mut candidate: Option<Task<Connected>> = None;
    loop {
        if let Some(b) = h.pong.take() {
            live.confirmed = b;
        }
        if h.hello {
            let now = sh.link();
            if now.ping != link.ping {
                ping_every = every(Instant::now() + now.ping, now.ping);
            }
            if now.retry != link.retry {
                retry.set_timings(retry_timings(&now));
                retry.try_at((Instant::now() + now.retry).into_std());
            }
            link = now;
            h.hello = false;
        }
        // QUIC offered again (§V.14 `link`): tried within seconds, not at the next
        // `link_retry_s` (up to a minute on the WebSocket); spread over a few seconds so
        // a site's handsets don't all sign in at once.
        if std::mem::take(&mut h.quic_offered) {
            retry.try_at((Instant::now() + offered_soon()).into_std());
        }
        if let Some(why) = h.bye.take() {
            // The server moved the session to the QUIC candidate: take it.
            if candidate.is_some() && moved_to_candidate(&why) {
                match timeout(link.connect, finished(&mut candidate)).await {
                    Ok(Some(Ok(next))) => {
                        candidate = None;
                        h = take_over(sh, &mut conn, next, &mut net_at, &mut live);
                        continue;
                    }
                    _ if why == bye::RESUMED_ELSEWHERE => return End::Dropped(why),
                    // (Taken over by another connection than the candidate: as any.)
                    _ => {}
                }
            }
            if why == bye::QUIC_OFF {
                sh.state.lock_ok().link.quic = false;
            }
            return bye_end(why, start.elapsed() < LIVED);
        }
        let quic_retry =
            conn.transport == Transport::WebSocket && candidate.is_none() && sh.has_quic_target();
        let retry_at = retry.due().map(Instant::from_std);
        // A channel's joining again, refused for now, is tried again at this time.
        let rejoin_at = sh.rejoin_at();
        let (waiting, unconfirmed, p, oldest_ping) = {
            let ob = sh.outbox.lock_ok();
            (
                ob.waiting() > 0,
                ob.unconfirmed(),
                ob.pace(),
                ob.oldest_ping(),
            )
        };
        // The frame length changed (set at a talk's start): a backlog at its pace.
        if p != pace_period {
            pace_period = p;
            pace = every(Instant::now(), p);
        }
        // The oldest ping unanswered, and nothing heard since it went: dead at this time.
        let dead_at = live.dead_at(oldest_ping, &link);
        tokio::select! {
            biased;
            _ = async { let _ = close.wait_for(|c| *c).await; } => {
                // What the app said last goes first (a talk let go: its last packets and
                // its end), within a second; then the session ends now, not waiting for
                // a resume.
                let until = Instant::now() + Duration::from_secs(1);
                loop {
                    let waiting = sh.outbox.lock_ok().waiting();
                    if waiting == 0 || Instant::now() >= until {
                        break;
                    }
                    drain(sh, &conn, true);
                    tokio::time::sleep(pace_period).await;
                }
                let _ = timeout(
                    Duration::from_secs(1),
                    conn.tx.send(Wire::Json(json!({"t": "bye"}).to_string())),
                ).await;
                conn.flush(Duration::from_millis(500)).await;
                return End::Closed;
            }
            _ = tokio::time::sleep_until(live.last_rx + link.idle) => {
                return End::Dropped(format!(
                    "nothing from the server in {} s", link.idle.as_secs()
                ));
            }
            _ = async { tokio::time::sleep_until(dead_at.unwrap_or(live.last_rx)).await }, if dead_at.is_some() => {
                return End::Dropped(format!(
                    "no answer to a ping in {} ms", unanswered(&link).as_millis()
                ));
            }
            m = conn.rx.recv() => match m {
                None => {
                    // The server may be moving the session to the candidate: on it if it
                    // connects. Else the link just went: no `bye` said another connection
                    // took the session, so it isn't counted as one.
                    if candidate.is_some()
                        && let Ok(Some(Ok(next))) =
                            timeout(link.connect, finished(&mut candidate)).await
                    {
                        candidate = None;
                        h = take_over(sh, &mut conn, next, &mut net_at, &mut live);
                        continue;
                    }
                    return End::Dropped("the connection ended".into());
                }
                Some(Wire::Json(t)) => {
                    live.last_rx = Instant::now();
                    h = sh.on_json(&t, false);
                }
                Some(Wire::Sound(b)) => {
                    live.last_rx = Instant::now();
                    sh.on_sound(&b);
                }
                Some(Wire::Datagram(b)) => {
                    live.last_rx = Instant::now();
                    sh.datagrams_in.fetch_add(1, Ordering::Relaxed);
                    sh.on_sound(&b);
                }
            },
            _ = sh.out_ready.notified() => drain(sh, &conn, false),
            _ = pace.tick(), if waiting => drain(sh, &conn, true),
            _ = async { tokio::time::sleep_until(rejoin_at.unwrap_or(start)).await }, if rejoin_at.is_some() => {
                sh.rejoin_due(Instant::now());
            }
            _ = sh.net_drive.notified() => {
                // QUIC moves to the new network by itself; a TCP connection made on the
                // old one is dead: resume on a new one now, not at the idle timeout. (A
                // change from before this connection was made is no reason.)
                if conn.transport == Transport::WebSocket
                    && sh.net_gen.load(Ordering::SeqCst) > net_at
                {
                    return End::Dropped("the network changed".into());
                }
            }
            _ = ping_every.tick() => {
                live.pinged(ping(sh, &conn), Instant::now(), sh.written.load(Ordering::Relaxed))
            }
            _ = sh.ping_soon.notified() => {
                // (What waits goes first, so the ping confirms it.)
                drain(sh, &conn, false);
                live.pinged(ping(sh, &conn), Instant::now(), sh.written.load(Ordering::Relaxed))
            }
            _ = confirm.tick(), if unconfirmed => {
                live.pinged(ping(sh, &conn), Instant::now(), sh.written.load(Ordering::Relaxed))
            }
            _ = async { tokio::time::sleep_until(retry_at.unwrap_or(start)).await }, if quic_retry && retry_at.is_some() => {
                let (resume, link) = {
                    let st = sh.state.lock_ok();
                    (st.resume(), st.link)
                };
                // The next try a wait after this one begins, whatever its end (once on
                // QUIC there's nothing more to try on this connection).
                retry.failed(Instant::now().into_std());
                let Some(to) = sh.quic_target() else { continue };
                let sh2 = sh.clone();
                candidate = Some(Task(tokio::spawn(async move {
                    match timeout(
                        to.budget(link.connect),
                        conn::quic(&sh2.cfg, &to, &sh2.endpoints, link.times(), resume.as_ref()),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => Err(Refused::Other("QUIC: no answer".into())),
                    }
                })));
            }
            r = finished(&mut candidate) => {
                candidate = None;
                match r {
                    // On QUIC now; the WebSocket is let go without a word.
                    Some(Ok(next)) => {
                        h = take_over(sh, &mut conn, next, &mut net_at, &mut live);
                    }
                    // QUIC's port had no room now: tried again soon, not at the next
                    // `link_retry_s`, a few times in a row.
                    Some(Err(Refused::Busy { .. })) => {
                        let soon = sh.busy.lock_ok().busy();
                        if let Some(wait) = soon {
                            retry.try_at((Instant::now() + wait).into_std());
                        }
                    }
                    _ => {
                        sh.busy.lock_ok().reset();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    /// A ping behind a held talk's burst on a slow uplink is given the time the bytes
    /// ahead of it take at 32 kbit/s; with nothing ahead, `link_connect_ms` (3 s).
    #[test]
    fn a_ping_behind_a_burst_is_given_time_for_it() {
        let link = Link::from_config(&Config::new("c"));
        let t = Instant::now();
        assert_eq!(
            dead_at((t, 1_000), 1_000, t, &link),
            t + Duration::from_secs(3)
        );
        // A live talk's few seconds ahead of it: no more.
        assert_eq!(
            dead_at((t, 29_000), 1_000, t, &link),
            t + Duration::from_secs(3)
        );
        // 72 kB not yet confirmed ahead of it (a held burst): 40 kB past the live
        // allowance, 10 s more.
        assert_eq!(
            dead_at((t, 73_000), 1_000, t, &link),
            t + Duration::from_secs(13)
        );
        // Something came since it went: counted from then.
        let later = t + Duration::from_secs(2);
        assert_eq!(
            dead_at((t, 1_000), 1_000, later, &link),
            later + Duration::from_secs(3)
        );
        // Others heard all along (only the uplink dead): 9 s after the ping at most.
        let all_along = t + Duration::from_secs(20);
        assert_eq!(
            dead_at((t, 1_000), 1_000, all_along, &link),
            t + Duration::from_secs(9)
        );
    }

    /// Nothing waiting for an answer: never dead by pings. A writer that stayed full
    /// counts from when it filled, as a ping sent then would; a ping that goes clears it.
    #[test]
    fn a_full_writer_counts_as_an_unanswered_ping() {
        let link = Link::from_config(&Config::new("c"));
        let t = Instant::now();
        let mut live = Liveness::new(t, 1_000);
        assert_eq!(live.dead_at(None, &link), None);
        live.pinged(None, t, 1_000);
        // (A later full writer keeps the first time.)
        live.pinged(None, t + Duration::from_secs(1), 2_000);
        assert_eq!(live.dead_at(None, &link), Some(t + Duration::from_secs(3)));
        // The oldest of a ping and the blocked writer.
        let p = (t + Duration::from_secs(2), 1_000);
        assert_eq!(
            live.dead_at(Some(p), &link),
            Some(t + Duration::from_secs(3))
        );
        live.pinged(Some(p), p.0, 1_000);
        assert_eq!(
            live.dead_at(Some(p), &link),
            Some(p.0 + Duration::from_secs(3))
        );
    }

    /// A `bye` while QUIC is tried: a resume there, or a fresh session there that took
    /// this one over (its resume refused), is the candidate's; the handset went silent
    /// for good on the second.
    #[test]
    fn a_take_over_while_moving_to_quic_is_the_candidate() {
        assert!(moved_to_candidate(bye::RESUMED_ELSEWHERE));
        assert!(moved_to_candidate(bye::TAKEN_OVER));
        assert!(!moved_to_candidate(bye::QUIC_OFF));
        assert!(!moved_to_candidate("this handset was revoked"));
        // Without a candidate: a take-over just after connecting is resumed, a later one
        // ends the session; the resumable reasons are resumed.
        assert!(matches!(
            bye_end(bye::TAKEN_OVER.into(), true),
            End::Dropped(_)
        ));
        assert!(matches!(
            bye_end(bye::TAKEN_OVER.into(), false),
            End::Bye(_)
        ));
        assert!(matches!(
            bye_end(bye::BEHIND.into(), false),
            End::Dropped(_)
        ));
        assert!(matches!(
            bye_end("this handset was revoked".into(), true),
            End::Bye(_)
        ));
    }
}
