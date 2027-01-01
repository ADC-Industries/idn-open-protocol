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
use crate::uplink::{Ping, Uplink};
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
        sh.uplink.lock_ok().wrote(n, Instant::now());
        ob.sent();
    }
}

/// Between two tries at the ping of an app that is awake again, while the writer is full.
const ASK_AGAIN: Duration = Duration::from_millis(100);

/// Sends a `ping`, marked in the outbox: its `pong` confirms what was sent before it. Not
/// sent while the writer's queue is full (a slow uplink still sending what came before:
/// the loop isn't held up, and the idle timeout still counts).
fn ping(sh: &Shared, conn: &Conn, live: &mut Liveness) {
    let p = Wire::Json(json!({"t": "ping"}).to_string());
    let sent = conn.tx.try_send(p).is_ok();
    let ping = sh.uplink.lock_ok().ping(Instant::now());
    if sent {
        sh.outbox.lock_ok().ping(ping);
    }
    live.pinged(ping, sent);
}

/// The app said it is awake again, and hasn't had its answer yet.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Woken {
    /// When, and what was handed over until then: a ping that went at that moment.
    since: Ping,
    /// The first ping that did go since; `None`: the writer has been full.
    asked: Option<Ping>,
}

/// What tells a live connection from a dead one, beside the outbox's marks (the pings not
/// yet answered): when anything last came from the server, since when no ping could
/// be sent (the writer full), and the check of an app that is awake again.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Liveness {
    last_rx: Instant,
    /// Counted as a ping that went, so a link that dies under a full writer is still
    /// noticed in seconds, not at the idle timeout.
    blocked: Option<Ping>,
    woken: Option<Woken>,
}

impl Liveness {
    /// A connection made `now`.
    fn new(now: Instant) -> Liveness {
        Liveness {
            last_rx: now,
            blocked: None,
            woken: None,
        }
    }

    /// The app is awake again at `since`: whether a check begins with it. (One at a time:
    /// asked again and again, a dead link would never be given up.)
    fn wakes(&mut self, since: Ping) -> bool {
        if self.woken.is_some() {
            return false;
        }
        self.woken = Some(Woken { since, asked: None });
        true
    }

    /// That check still waits for a ping to go.
    fn unasked(&self) -> bool {
        self.woken.is_some_and(|w| w.asked.is_none())
    }

    /// When that check gives the link up, unless it is answered: `awake` after the waking and
    /// the time for what was ahead of it then, whether or not a ping could go. Pings are
    /// answered in order, `oldest_ping` is the first still open; only the answer to one that
    /// went since counts: other messages may have been waiting on this side since before the
    /// link died.
    fn woken_by(
        &mut self,
        oldest_ping: Option<Ping>,
        uplink: &Uplink,
        awake: Duration,
    ) -> Option<Instant> {
        self.woken = self.woken.filter(|w| {
            w.asked
                .is_none_or(|a| oldest_ping.is_some_and(|p| p.at <= a.at))
        });
        let since = self.woken?.since;
        Some(uplink.out_by(since).max(since.at) + awake)
    }

    /// `ping` sent (the writer no longer counted as blocked), or not (the writer full:
    /// blocked since then, if it wasn't).
    fn pinged(&mut self, ping: Ping, sent: bool) {
        if sent {
            self.blocked = None;
            if let Some(w) = &mut self.woken {
                w.asked.get_or_insert(ping);
            }
        } else {
            self.blocked.get_or_insert(ping);
        }
    }

    /// When the link counts as dead: the oldest unanswered ping's time (or the blocked
    /// writer's), whichever comes first; `None` while nothing waits for an answer.
    fn dead_at(&self, oldest_ping: Option<Ping>, uplink: &Uplink, link: &Link) -> Option<Instant> {
        oldest_ping
            .into_iter()
            .chain(self.blocked)
            .map(|p| dead_at(p, uplink, self.last_rx, link))
            .min()
    }
}

/// When the oldest unanswered `ping` makes the link dead: `unanswered` after it went and
/// what was ahead of it had the time to go out ([`Uplink::out_by`]), or after anything
/// last came.
///
/// What comes from the server meanwhile shows only the way down works: it puts the
/// deadline off, but never past three times `unanswered` (a handset whose uplink died
/// while it heard others talk noticed only when the server gave up on it).
fn dead_at(ping: Ping, uplink: &Uplink, last_rx: Instant, link: &Link) -> Instant {
    let out = uplink.out_by(ping).max(ping.at);
    (out.max(last_rx) + unanswered(link)).min(out + unanswered(link) * 3)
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
    let now = Instant::now();
    *live = Liveness::new(now);
    *sh.uplink.lock_ok() = Uplink::new(now);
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
    *sh.uplink.lock_ok() = Uplink::new(start);
    sh.connected_on(&conn);
    sh.emit(Event::Connected(conn.transport));
    let mut h = sh.on_json(&hello.to_string(), true);
    let mut link = sh.link();
    // Anything from the server shows the link lives; nothing for `idle_timeout_s`: dead.
    let mut live = Liveness::new(start);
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
    let awake = Duration::from_millis(sh.cfg.awake_ms);
    let mut ask_again = every(start, ASK_AGAIN);
    loop {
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
        let uplink = *sh.uplink.lock_ok();
        let dead_at = live.dead_at(oldest_ping, &uplink, &link);
        let woken_by = live.woken_by(oldest_ping, &uplink, awake);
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
            _ = async { tokio::time::sleep_until(woken_by.unwrap_or(start)).await }, if woken_by.is_some() => {
                // (The next connection from a fresh socket: this one's may belong to a
                // network that is gone.)
                sh.endpoints.lock_ok().rebind();
                return End::Dropped(format!(
                    "no answer in {} ms after waking", awake.as_millis()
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
                if sh.net_gen.load(Ordering::SeqCst) > net_at {
                    if conn.transport == Transport::WebSocket {
                        return End::Dropped("the network changed".into());
                    }
                    // Whether QUIC did move is asked now, not at the next `ping_s`.
                    drain(sh, &conn, false);
                    ping(sh, &conn, &mut live);
                }
            }
            _ = sh.wake_drive.notified() => {
                drain(sh, &conn, false);
                let since = sh.uplink.lock_ok().ping(Instant::now());
                if live.wakes(since) {
                    ping(sh, &conn, &mut live);
                }
            }
            _ = ask_again.tick(), if live.unasked() => {
                ping(sh, &conn, &mut live);
            }
            _ = ping_every.tick() => {
                ping(sh, &conn, &mut live);
            }
            _ = sh.ping_soon.notified() => {
                // (What waits goes first, so the ping confirms it.)
                drain(sh, &conn, false);
                ping(sh, &conn, &mut live);
            }
            _ = confirm.tick(), if unconfirmed => {
                ping(sh, &conn, &mut live);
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

    /// When the oldest ping makes the link dead, by the cases the browser library's tests
    /// read too: a ping behind a held talk's burst on a slow uplink is given the time what
    /// is ahead of it takes, framing counted; one with only the way up dead is not waited
    /// for for ever.
    #[test]
    fn a_dead_link_of_the_shared_cases() {
        for c in crate::rules::cases("dead_link") {
            let mut link = Link::from_config(&Config::new("c"));
            link.connect = Duration::from_millis(c["connect_ms"].as_u64().unwrap());
            let start = Instant::now();
            let ms = |v: &Value| start + Duration::from_millis(v.as_u64().unwrap());
            let (mut up, mut live) = (Uplink::new(start), Liveness::new(start));
            let mut pings = std::collections::VecDeque::new();
            for step in c["steps"].as_array().unwrap() {
                let (what, v) = step.as_object().unwrap().iter().next().unwrap();
                match what.as_str() {
                    "talk" => {
                        let n = |i: usize| v[i].as_u64().unwrap();
                        for i in 0..n(2) {
                            let at = start + Duration::from_millis(n(0) + i * n(1));
                            up.wrote(usize::try_from(n(3)).unwrap(), at);
                        }
                    }
                    "ping" => pings.push_back(up.ping(ms(v))),
                    "pong" => {
                        live.last_rx = ms(v);
                        up.pong(pings.pop_front().unwrap(), ms(v));
                    }
                    "heard" => live.last_rx = ms(v),
                    "dead" => assert_eq!(
                        live.dead_at(pings.front().copied(), &up, &link),
                        (!v.is_null()).then(|| ms(v)),
                        "{}",
                        c["name"]
                    ),
                    _ => panic!("an unknown step: {step}"),
                }
            }
        }
    }

    /// Nothing waiting for an answer: never dead by pings. A writer that stayed full
    /// counts from when it filled, as a ping sent then would; a ping that goes clears it.
    #[test]
    fn a_full_writer_counts_as_an_unanswered_ping() {
        let link = Link::from_config(&Config::new("c"));
        let t = Instant::now();
        let s = Duration::from_secs;
        let (mut up, mut live) = (Uplink::new(t), Liveness::new(t));
        assert_eq!(live.dead_at(None, &up, &link), None);
        live.pinged(up.ping(t), false);
        // (A later full writer keeps the first time.)
        live.pinged(up.ping(t + s(1)), false);
        assert_eq!(live.dead_at(None, &up, &link), Some(t + s(3)));
        // The oldest of a ping and the blocked writer.
        let p = up.ping(t + s(2));
        assert_eq!(live.dead_at(Some(p), &up, &link), Some(t + s(3)));
        // An answer shows the way up alive: the blocked writer is counted from then.
        live.last_rx = t + s(2);
        up.pong(up.ping(t), t + s(2));
        assert_eq!(live.dead_at(None, &up, &link), Some(t + s(5)));
        live.pinged(p, true);
        assert_eq!(live.dead_at(None, &up, &link), None);
    }

    /// Awake again with the writer full: the time counts from the waking though no ping went,
    /// and a ping that goes later is given no more. Only the answer to one that went since ends
    /// the check, and waking again meanwhile begins no other.
    #[test]
    fn waking_is_answered_in_time_or_the_link_is_given_up() {
        let t = Instant::now();
        let ms = |n: u64| t + Duration::from_millis(n);
        let awake = Duration::from_millis(1500);
        let (up, mut live) = (Uplink::new(t), Liveness::new(t));
        let before = up.ping(ms(10));
        live.pinged(before, true);
        assert_eq!(live.woken_by(Some(before), &up, awake), None);
        assert!(!live.unasked());

        assert!(live.wakes(up.ping(ms(100))));
        live.pinged(up.ping(ms(100)), false);
        assert!(live.unasked());
        assert_eq!(live.woken_by(Some(before), &up, awake), Some(ms(1600)));
        // (The one from before answered: that says nothing.)
        assert_eq!(live.woken_by(None, &up, awake), Some(ms(1600)));
        assert!(!live.wakes(up.ping(ms(400))));
        let went = up.ping(ms(900));
        live.pinged(went, true);
        live.pinged(up.ping(ms(1000)), true);
        assert!(!live.unasked());
        assert_eq!(live.woken_by(Some(went), &up, awake), Some(ms(1600)));
        // Answered, a later one still open.
        assert_eq!(live.woken_by(Some(up.ping(ms(1000))), &up, awake), None);
        assert!(live.wakes(up.ping(ms(5000))));
        assert_eq!(live.woken_by(None, &up, awake), Some(ms(6500)));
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
