//! The responses a responder hears, kept for a browser in the same program until it takes
//! them. Anyone on the network can send them, so what waits is bounded by its size, in all
//! and per sender, and the senders are taken from in turn: one that sends thousands neither
//! fills the memory nor holds up the others' announcements.

use crate::discovery::dns::{self, Message};
use idn_common::sync::{CondvarOk as _, LockOk as _};
use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The most that waits, all senders together, in bytes.
const MOST: usize = 4 << 20;
/// The most that waits of one sender, in bytes: every channel's answer of a large device
/// a few times over, while the browser waits for a lookup.
const MOST_PER_SENDER: usize = 1 << 20;
/// The most senders with something waiting (a network's real ones are far fewer).
const MOST_SENDERS: usize = 1024;
/// What a datagram counts beside its own bytes (its place in the queue and its sender's).
const PLACE: usize = 256;

/// One sender's datagrams in the order they came, and what they count.
type Held = (VecDeque<Box<[u8]>>, usize);

/// The datagrams waiting, as they came (a message read is many times its datagram's size).
#[derive(Default)]
struct Waiting {
    /// By sender, each with what it counts; none is empty.
    senders: HashMap<Ipv4Addr, Held>,
    /// The senders in the order they are taken from.
    turns: VecDeque<Ipv4Addr>,
    /// What all of them count.
    bytes: usize,
    /// Datagrams let go of for want of room.
    dropped: u64,
    /// The responder, or the browser, is gone.
    ended: bool,
}

impl Waiting {
    /// Keeps `d` from `from`; over a limit, the oldest go: the sender's own over its share,
    /// else those of the sender with the most waiting. A new sender past [`MOST_SENDERS`]
    /// has no place until one is taken.
    fn put(&mut self, from: Ipv4Addr, d: &[u8]) {
        if self.senders.len() >= MOST_SENDERS && !self.senders.contains_key(&from) {
            self.dropped += 1;
            return;
        }
        let cost = d.len() + PLACE;
        while self
            .senders
            .get(&from)
            .is_some_and(|(_, held)| held + cost > MOST_PER_SENDER)
        {
            self.drop_oldest(from);
        }
        while self.bytes + cost > MOST {
            let Some(most) = self
                .senders
                .iter()
                .max_by_key(|(_, (_, held))| *held)
                .map(|(a, _)| *a)
            else {
                break;
            };
            self.drop_oldest(most);
        }
        let (queue, held) = self.senders.entry(from).or_insert_with(|| {
            self.turns.push_back(from);
            Default::default()
        });
        queue.push_back(d.into());
        *held += cost;
        self.bytes += cost;
    }

    /// The oldest datagram of `from`, taken out.
    fn pop(&mut self, from: Ipv4Addr) -> Option<Box<[u8]>> {
        let (queue, held) = self.senders.get_mut(&from)?;
        let d = queue.pop_front()?;
        *held -= d.len() + PLACE;
        self.bytes -= d.len() + PLACE;
        if queue.is_empty() {
            self.senders.remove(&from);
            self.turns.retain(|a| *a != from);
        }
        Some(d)
    }

    fn drop_oldest(&mut self, from: Ipv4Addr) {
        if self.pop(from).is_some() {
            self.dropped += 1;
        }
    }

    /// The next datagram: the oldest of the sender whose turn it is, which then waits for
    /// the others.
    fn take(&mut self) -> Option<(Box<[u8]>, Ipv4Addr)> {
        let from = *self.turns.front()?;
        let d = self.pop(from)?;
        if self.senders.contains_key(&from) {
            self.turns.rotate_left(1);
        }
        Some((d, from))
    }
}

#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting>,
    came: Condvar,
}

impl Shared {
    /// One side is gone.
    fn end(&self) {
        self.waiting.lock_ok().ended = true;
        self.came.notify_all();
    }
}

/// The responder's side.
pub(super) struct Tap(Arc<Shared>);

/// The responses waiting to be taken ([`Heard::rx`](super::Heard::rx)).
pub struct Responses(Arc<Shared>);

/// A tap's two sides.
pub(super) fn tap() -> (Tap, Responses) {
    let s = Arc::<Shared>::default();
    (Tap(s.clone()), Responses(s))
}

impl Tap {
    /// Hands on `d`, a response as it came from `from`; false once the browser is gone.
    pub(super) fn put(&self, from: Ipv4Addr, d: &[u8]) -> bool {
        let mut w = self.0.waiting.lock_ok();
        if w.ended {
            return false;
        }
        w.put(from, d);
        drop(w);
        self.0.came.notify_one();
        true
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Responses {
    /// The next response and who sent it, waited for at most `timeout`; `Disconnected` once
    /// the responder is gone and nothing waits. A sender's own come in their order.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<(Message, Ipv4Addr), RecvTimeoutError> {
        let w = self.0.waiting.lock_ok();
        let (mut w, _) = self
            .0
            .came
            .wait_timeout_while_ok(w, timeout, |w| w.turns.is_empty() && !w.ended);
        while let Some((d, from)) = w.take() {
            // (Read once already by the responder: it can be.)
            if let Some(m) = dns::parse(&d) {
                return Ok((m, from));
            }
        }
        Err(if w.ended {
            RecvTimeoutError::Disconnected
        } else {
            RecvTimeoutError::Timeout
        })
    }

    /// How many were let go of so far, as more came than has room.
    pub fn dropped(&self) -> u64 {
        self.0.waiting.lock_ok().dropped
    }
}

impl Drop for Responses {
    fn drop(&mut self) {
        self.0.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::dns::{CLASS_IN, RData, Record, TYPE_PTR, name};

    fn ip(n: u16) -> Ipv4Addr {
        let [a, b] = n.to_be_bytes();
        Ipv4Addr::new(10, 0, a, b)
    }

    /// A response that names the instance `n`.
    fn response(n: &str) -> Vec<u8> {
        let kind = name("_test._udp.local");
        let mut instance = vec![n.to_owned()];
        instance.extend(kind.iter().cloned());
        let r = Record {
            name: kind,
            rtype: TYPE_PTR,
            class: CLASS_IN,
            ttl: 120,
            data: RData::Ptr(instance),
        };
        dns::encode_response(0, &[r], &[])
    }

    /// One sender's flood of large responses stays within its share, and another's
    /// announcement is the next but one, not behind it all.
    #[test]
    fn a_flood_keeps_nobody_out() {
        let (tap, heard) = tap();
        let large = vec![0u8; 9000];
        for _ in 0..4096 {
            assert!(tap.put(ip(66), &large));
        }
        let kept = MOST_PER_SENDER / (9000 + PLACE);
        assert_eq!(heard.dropped(), 4096 - kept as u64);
        tap.put(ip(1), &response("Desk"));
        let mut w = heard.0.waiting.lock_ok();
        assert!(w.bytes <= MOST_PER_SENDER + 1000);
        assert_eq!(w.take().unwrap().1, ip(66));
        let (d, from) = w.take().unwrap();
        assert_eq!((&*d, from), (&*response("Desk"), ip(1)));
    }

    /// Many senders together stay within the whole's limit; what goes is of the one with
    /// the most waiting.
    #[test]
    fn many_senders_stay_within_the_limit() {
        let mut w = Waiting::default();
        w.put(ip(1), &response("Desk"));
        for n in 0..1000 {
            for _ in 0..2 {
                w.put(ip(100 + n), &[0u8; 9000]);
            }
            assert!(w.bytes <= MOST);
        }
        assert!(w.dropped > 0);
        assert!(w.senders.contains_key(&ip(1)));
        for n in 0..2 * MOST_SENDERS as u16 {
            w.put(ip(5000 + n), &response("x"));
        }
        assert!(w.bytes <= MOST && w.senders.len() == MOST_SENDERS);
        // Everything taken: nothing is left counted.
        while w.take().is_some() {}
        assert_eq!((w.bytes, w.senders.len(), w.turns.len()), (0, 0, 0));
    }

    /// One sender's come in their order (a goodbye after the announcement before it), and
    /// either side's end is seen by the other.
    #[test]
    fn in_order_and_ended() {
        let (tap, heard) = tap();
        let none = Duration::ZERO;
        assert_eq!(heard.recv_timeout(none), Err(RecvTimeoutError::Timeout));
        for n in ["a", "b"] {
            tap.put(ip(1), &response(n));
        }
        drop(tap);
        for n in ["a", "b"] {
            let (m, from) = heard.recv_timeout(none).unwrap();
            assert_eq!((m, from), (dns::parse(&response(n)).unwrap(), ip(1)));
        }
        assert_eq!(
            heard.recv_timeout(none),
            Err(RecvTimeoutError::Disconnected)
        );
        let (tap, heard) = super::tap();
        drop(heard);
        assert!(!tap.put(ip(1), &response("a")));
    }
}
