//! The alerts for the Site Manager (idn-site-manager.md §SM.7.1): queued here, sent over the
//! trust connection, or the machine's link while there is none, and sent again when the
//! connection may have been lost with them.

use super::*;
use idn_common::backoff::Backoff;
use idn_link::wire;

/// Alerts kept at most: waiting for a connection, and sent ones that may go again.
const KEPT: usize = 200;
/// An alert sent this long or less before its connection was lost goes again on the next
/// one: a site that vanished (its power, the network) is noticed in well under this, and
/// until then everything sent seems to go.
const MAY_BE_LOST: Duration = Duration::from_secs(60);

/// An alert for the Site Manager, with the typed event it carries (§N.41).
#[derive(Debug, Clone, Default)]
pub struct Alert {
    /// When (Unix seconds).
    pub at: u64,
    pub app: String,
    pub level: String,
    pub text: String,
    /// The event's name ("" for a plain alert) and its fields as JSON ("" for none).
    pub event: String,
    pub detail: String,
}

/// An alert with the id it is known by, however often it is sent.
#[derive(Debug, Clone)]
pub(super) struct Queued {
    id: String,
    alert: Alert,
}

impl Queued {
    fn message(&self) -> Element {
        let a = &self.alert;
        let mut m = Element::new("idn_node_alert")
            .with_attr("id", &self.id)
            .with_attr("at", &a.at.to_string())
            .with_attr("app", &a.app)
            .with_attr("level", &a.level);
        // A typed event's name and fields (§N.41).
        if !a.event.is_empty() {
            m = m
                .with_attr("event", &a.event)
                .with_attr("detail", &a.detail);
        }
        m.with_text(&a.text)
    }
}

/// Those that wait for a connection to the Site Manager, oldest first.
pub(super) type Queue = Mutex<VecDeque<Queued>>;

/// Keeps an alert for the Site Manager (the newest [`KEPT`]).
pub(super) fn queue_alert(q: &Queue, alert: Alert) {
    let id = idn_open_protocol::random::token_hex(8);
    let mut q = q.lock_ok();
    if q.len() >= KEPT {
        q.pop_front();
    }
    q.push_back(Queued { id, alert });
}

/// One that went out: when, and to which site.
struct Sent {
    at: Instant,
    site: String,
    alert: Queued,
}

/// How the alerts reach the active site's Site Manager now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Way {
    /// Not at all: they wait.
    #[default]
    None,
    /// The trust connection on the site's network: whenever there is one.
    Trust,
    /// The machine's link, with no trust connection.
    Link,
}

impl Way {
    /// `trust`: the trust connection is up; `link`: whether the link to the active site is.
    pub(super) fn now(trust: bool, link: impl FnOnce() -> bool) -> Way {
        if trust {
            Way::Trust
        } else if link() {
            Way::Link
        } else {
            Way::None
        }
    }
}

/// The tries over the link of the alerts, or of the crash reports: a Site Manager that
/// doesn't take one is left alone for a while, the one waiting in its place.
pub(super) struct OverLink {
    /// What they are, for the log.
    what: &'static str,
    waits: Backoff,
    /// Not before then.
    next: Option<Instant>,
    /// Why the last one wasn't taken, said once.
    said: String,
}

/// After an alert the Site Manager didn't take over the link: the first wait, and the
/// longest.
const LINK_AGAIN: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(60));
/// The wait after a Site Manager said that it knows no alerts over the link (an older one):
/// asked again as soon as the link is a new one, as after its update.
const LINK_UNKNOWN: Duration = Duration::from_secs(300);

impl OverLink {
    /// None tried yet; `what` they are, for the log.
    pub(super) fn of(what: &'static str) -> Self {
        OverLink {
            what,
            waits: Backoff::new(LINK_AGAIN.0, LINK_AGAIN.1),
            next: None,
            said: String::new(),
        }
    }

    /// Whether one may be tried over the link at `now`.
    pub(super) fn may_try(&self, now: Instant) -> bool {
        self.next.is_none_or(|t| now >= t)
    }

    /// Takes the Site Manager's `answer` to one at `now`: whether that one is done with. `log` is told why one isn't, once for each reason.
    pub(super) fn answered(
        &mut self,
        answer: io::Result<(u8, Vec<u8>)>,
        now: Instant,
        log: impl Fn(&str),
    ) -> bool {
        let what = self.what;
        let (wait, why) = match answer {
            Ok((wire::ST_OK, _)) => {
                *self = OverLink::of(self.what);
                return true;
            }
            // For good: kept, it would hold up all those behind it.
            Ok((wire::ST_REFUSED, p)) => {
                log(&format!(
                    "{what}: one refused by the Site Manager over the link, dropped: {}",
                    Refusal::read(&p, Code::BadRequest)
                ));
                return true;
            }
            Ok((wire::ST_UNKNOWN, _)) => (
                LINK_UNKNOWN,
                "it takes none over the link (an older version)".to_owned(),
            ),
            Ok((_, p)) => (
                self.waits.next(),
                Refusal::read(&p, Code::Internal).to_string(),
            ),
            Err(e) => (self.waits.next(), e.to_string()),
        };
        self.next = Some(now + wait);
        if self.said != why {
            log(&format!(
                "{what}: not taken by the Site Manager over the link, kept and tried again: {why}"
            ));
            self.said = why;
        }
        false
    }
}

/// The sending side. An alert leaves the queue for good only once it went out, and goes out
/// again on the next connection when the one it went on was lost within [`MAY_BE_LOST`]
/// (the Site Manager takes an id once). Those sent as a connection died were lost.
#[derive(Default)]
pub(super) struct Outgoing {
    /// The last ones sent, oldest first.
    sent: VecDeque<Sent>,
    /// How many of these, from the front, are still to go again.
    again: usize,
    /// How many may go now, and when that was last counted up ([`PER_SEC`], [`AT_ONCE`]).
    room: Option<(f64, Instant)>,
    /// How they went at the last look.
    way: Way,
}

/// Alerts sent a second, and at once after a quiet while: under what the Site Manager takes
/// from one machine (5 notices a second, 20 at once, crash reports and update checks among
/// them). The many that waited through an outage went all at once, and it dropped those over
/// its limit for good.
const PER_SEC: f64 = 3.0;
const AT_ONCE: f64 = 8.0;

impl Outgoing {
    /// The alerts go by `way` at `now` (`anew`: over a new connection of the same kind). With
    /// no way, or another one, what went last may be [`lost`](Self::lost). Whether the way
    /// is new.
    pub(super) fn goes(&mut self, way: Way, anew: bool, now: Instant) -> bool {
        let new = anew || way != self.way;
        if new || way == Way::None {
            self.lost(now);
        }
        self.way = way;
        new
    }

    /// There is no connection, or a new one, at `now`: what went on the last one may not
    /// have arrived. May be called at every look while there is none.
    fn lost(&mut self, now: Instant) {
        // (Those already waiting to go again wait however long the site is away.)
        if self.again == 0 {
            self.sent
                .retain(|s| now.duration_since(s.at) <= MAY_BE_LOST);
        }
        self.again = self.sent.len();
    }

    /// Whether one more may go at `now` ([`PER_SEC`]): the rest waits for the next look.
    fn may_send(&mut self, now: Instant) -> bool {
        let (room, at) = self.room.get_or_insert((AT_ONCE, now));
        *room = (*room + now.duration_since(*at).as_secs_f64() * PER_SEC).min(AT_ONCE);
        *at = now;
        *room >= 1.0
    }

    /// Sends to the site `site` (its CA's fingerprint) what is to go again, then what `q`
    /// holds, one at a time while the connection is `there`; `send` says whether a message
    /// went out. What doesn't go stays, in its order.
    pub(super) fn send(
        &mut self,
        q: &Queue,
        site: &str,
        there: impl Fn() -> bool,
        mut send: impl FnMut(&Element) -> bool,
    ) {
        // Another site's alerts aren't this one's. (They are all still to go again: a
        // change of site is a new connection.)
        self.sent.retain(|s| s.site == site);
        self.again = self.again.min(self.sent.len());
        while there() && self.may_send(Instant::now()) {
            let next = if self.again > 0 {
                self.sent.pop_front().map(|s| s.alert)
            } else {
                q.lock_ok().pop_front()
            };
            let Some(alert) = next else { break };
            let now = Instant::now();
            if !send(&alert.message()) {
                if self.again > 0 {
                    let site = site.to_owned();
                    self.sent.push_front(Sent {
                        at: now,
                        site,
                        alert,
                    });
                } else {
                    let mut q = q.lock_ok();
                    // (Full meanwhile: this one is the oldest.)
                    if q.len() < KEPT {
                        q.push_front(alert);
                    }
                }
                self.lost(now);
                break;
            }
            // (One that didn't go out took no room.)
            if let Some((room, _)) = &mut self.room {
                *room -= 1.0;
            }
            self.again = self.again.saturating_sub(1);
            if self.sent.len() >= KEPT {
                self.sent.pop_front();
            }
            self.sent.push_back(Sent {
                at: now,
                site: site.to_owned(),
                alert,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn queue(texts: &[&str]) -> Queue {
        let q = Queue::default();
        for t in texts {
            add(&q, t);
        }
        q
    }

    fn add(q: &Queue, text: &str) {
        queue_alert(
            q,
            Alert {
                text: text.into(),
                ..Default::default()
            },
        );
    }

    /// What `out` sends to `site` while `room` messages go out.
    fn sends(out: &mut Outgoing, q: &Queue, site: &str, room: usize) -> Vec<(String, String)> {
        let (left, got) = (Cell::new(room), RefCell::new(Vec::new()));
        out.send(
            q,
            site,
            || true,
            |m| {
                if left.get() == 0 {
                    return false;
                }
                left.set(left.get() - 1);
                let id = m.attr("id").unwrap().to_owned();
                got.borrow_mut().push((m.text.clone(), id));
                true
            },
        );
        got.into_inner()
    }

    /// All that `out` sends to `site` over time, the pacing aside.
    fn sends_in_time(out: &mut Outgoing, q: &Queue, site: &str) -> Vec<(String, String)> {
        let mut all = Vec::new();
        loop {
            out.room = None;
            let some = sends(out, q, site, usize::MAX);
            if some.is_empty() {
                return all;
            }
            all.extend(some);
        }
    }

    fn texts(sent: &[(String, String)]) -> Vec<&str> {
        sent.iter().map(|s| s.0.as_str()).collect()
    }

    /// The one that couldn't be sent, and those behind it, go on the next connection; those
    /// just before go again, under the same ids; nothing goes twice on one connection.
    #[test]
    fn alerts_sent_as_the_connection_breaks_go_again() {
        let q = queue(&["a", "b", "c"]);
        let mut out = Outgoing::default();
        let first = sends(&mut out, &q, "site", 1);
        assert_eq!(texts(&first), ["a"]);
        out.lost(Instant::now());
        let second = sends(&mut out, &q, "site", 9);
        assert_eq!(texts(&second), ["a", "b", "c"]);
        assert_eq!(second[0].1, first[0].1, "known again by its id");
        assert_ne!(second[1].1, second[0].1);
        assert!(sends(&mut out, &q, "site", 9).is_empty());
        // The connection breaks again half-way through those that go again.
        out.lost(Instant::now());
        assert_eq!(texts(&sends(&mut out, &q, "site", 1)), ["a"]);
        let third = sends(&mut out, &q, "site", 9);
        assert_eq!(third.len(), 3, "{third:?}");
    }

    /// The trust connection whenever there is one, the link only without; what went just
    /// before a way was lost goes again on the other, under the same id, and nothing goes
    /// again while the way stays.
    #[test]
    fn alerts_go_over_the_link_only_without_a_trust_connection() {
        assert_eq!(Way::now(true, || panic!("not asked")), Way::Trust);
        assert_eq!(Way::now(false, || true), Way::Link);
        assert_eq!(Way::now(false, || false), Way::None);
        let q = queue(&["a"]);
        let mut out = Outgoing::default();
        assert!(out.goes(Way::Link, false, Instant::now()));
        let first = sends(&mut out, &q, "site", 9);
        assert_eq!(texts(&first), ["a"]);
        assert!(!out.goes(Way::Link, false, Instant::now()));
        assert!(sends(&mut out, &q, "site", 9).is_empty());
        assert!(out.goes(Way::Trust, true, Instant::now()));
        assert_eq!(sends(&mut out, &q, "site", 9), first);
        assert!(out.goes(Way::None, false, Instant::now()));
        assert!(!out.goes(Way::None, false, Instant::now()));
        assert!(out.goes(Way::Link, false, Instant::now()));
        assert_eq!(sends(&mut out, &q, "site", 9), first);
    }

    /// An alert the Site Manager doesn't take over the link stays, with those behind it, in
    /// their order; it is left alone for a while, longer when it knows no alerts there, and
    /// why is said once. One refused for good doesn't hold up the others.
    #[test]
    fn an_alert_not_taken_over_the_link_stays_queued() {
        type Answer = io::Result<(u8, Vec<u8>)>;
        let q = queue(&["a", "b"]);
        let mut out = Outgoing::default();
        let mut link = OverLink::of("alerts");
        let said = RefCell::new(0);
        let now = Instant::now();
        let mut offer = |link: &mut OverLink, answer: &dyn Fn() -> Answer| {
            let mut asked = Vec::new();
            out.send(
                &q,
                "site",
                || true,
                |m| {
                    asked.push(m.text.clone());
                    link.answered(answer(), now, |_| *said.borrow_mut() += 1)
                },
            );
            (asked, q.lock_ok().len())
        };
        let unknown = || -> Answer { Ok((wire::ST_UNKNOWN, Vec::new())) };
        assert_eq!(offer(&mut link, &unknown), (vec!["a".to_owned()], 2));
        assert_eq!(offer(&mut link, &unknown), (vec!["a".to_owned()], 2));
        assert_eq!(*said.borrow(), 1);
        assert!(!link.may_try(now + LINK_AGAIN.1));
        assert!(link.may_try(now + LINK_UNKNOWN));
        let later = || -> Answer { Ok(wire::refused(wire::ST_LATER, Code::TooMany.why("later"))) };
        assert_eq!(offer(&mut link, &later).1, 2);
        assert!(!link.may_try(now) && link.may_try(now + LINK_AGAIN.0));
        let down = || -> Answer { Err(io::Error::from(io::ErrorKind::NotConnected)) };
        assert_eq!(offer(&mut link, &down).1, 2);
        let ok = || -> Answer { Ok((wire::ST_OK, Vec::new())) };
        let both = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(offer(&mut link, &ok), (both, 0));
        assert!(link.may_try(now));
        let bad = wire::refused(wire::ST_REFUSED, Code::BadRequest.why("no"));
        assert!(link.answered(Ok(bad), now, |_| ()));
        assert!(link.may_try(now));
    }

    /// One sent long before the connection was lost arrived, and isn't sent again; one sent
    /// just before is, however long the site stays away.
    #[test]
    fn only_the_last_alerts_go_again() {
        let q = queue(&["a"]);
        let mut out = Outgoing::default();
        assert_eq!(sends(&mut out, &q, "site", 9).len(), 1);
        let now = Instant::now();
        out.lost(now);
        out.lost(now + MAY_BE_LOST * 10);
        assert_eq!(texts(&sends(&mut out, &q, "site", 9)), ["a"]);
        out.lost(Instant::now() + MAY_BE_LOST * 2);
        assert!(sends(&mut out, &q, "site", 9).is_empty());
    }

    /// What went to one site isn't told to another.
    #[test]
    fn another_site_gets_none_of_the_last_ones() {
        let q = queue(&["a"]);
        let mut out = Outgoing::default();
        sends(&mut out, &q, "site", 9);
        out.lost(Instant::now());
        add(&q, "b");
        assert_eq!(texts(&sends(&mut out, &q, "other", 9)), ["b"]);
    }

    /// Many that waited go a few at a time, none lost: the Site Manager drops what comes
    /// faster than its limit.
    #[test]
    fn many_that_waited_go_a_few_at_a_time() {
        let q = Queue::default();
        for i in 0..60 {
            add(&q, &format!("a{i}"));
        }
        let mut out = Outgoing::default();
        let first = sends(&mut out, &q, "site", usize::MAX);
        assert_eq!(first.len(), AT_ONCE as usize, "{first:?}");
        assert_eq!(q.lock_ok().len(), 60 - first.len());
        // At once again: nothing more. Two seconds on: two seconds' worth.
        assert!(sends(&mut out, &q, "site", usize::MAX).is_empty());
        if let Some((_, at)) = &mut out.room {
            *at -= Duration::from_secs(2);
        }
        let next = sends(&mut out, &q, "site", usize::MAX);
        assert_eq!(next.len(), (2.0 * PER_SEC) as usize, "{next:?}");
        assert_eq!(texts(&next)[0], "a8");
    }

    /// The newest are kept, also when one that couldn't be sent comes back.
    #[test]
    fn the_queue_keeps_the_newest() {
        let q = Queue::default();
        for k in 0..KEPT + 1 {
            add(&q, &k.to_string());
        }
        let mut out = Outgoing::default();
        assert!(sends(&mut out, &q, "site", 0).is_empty());
        let all = sends_in_time(&mut out, &q, "site");
        assert_eq!((all.len(), all[0].0.as_str()), (KEPT, "1"));
        out.lost(Instant::now());
        assert_eq!(sends_in_time(&mut out, &q, "site").len(), KEPT);
    }
}
