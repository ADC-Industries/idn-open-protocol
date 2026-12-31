//! What has come on the port and is not done yet.
//!
//! The thread that reads the port puts each packet here and reads on, so that nothing waits
//! in the system's own buffer: that one is small, and once full it loses what comes last,
//! the values the controls stand at, without a word to anyone. Here a value that waits makes
//! way for a newer one of the same setting from the same sender, so however fast the
//! controls move, what waits is no more than their settings, and the last value of each is
//! done. What finds no room all the same is told its sender.

use super::*;
use idn_common::sync::CondvarOk as _;
use std::collections::VecDeque;
use std::sync::Condvar;

/// The messages that wait at most, those joined counted once: more than a desk has values a
/// surface moves.
pub(super) const MAX_WAITING: usize = 8192;

/// The packets kept at most, with those all of whose messages were replaced: past it these
/// are let go. (Each of the others has a message that waits.)
const MAX_PACKETS: usize = 2 * MAX_WAITING;

/// One packet of a sender's.
pub(super) struct Packet {
    pub(super) from: SocketAddr,
    /// Its messages, in order ([`MAX_MESSAGES`] at most); `None`: a newer value came for its
    /// setting while it waited.
    pub(super) msgs: Vec<Option<Message>>,
    /// How many it was sent with.
    pub(super) sent: usize,
}

#[derive(Default)]
struct List {
    packets: VecDeque<Packet>,
    /// The number of the first of them; the rest count on from it.
    first: u64,
    /// The messages in them.
    messages: usize,
    /// Where each setting's newest value waits (packet, message). Emptied by a message that
    /// does something with the settings as they are then: no value goes past it.
    newest: HashMap<(SocketAddr, String), (u64, usize)>,
}

/// See the module's text.
#[derive(Default)]
pub(super) struct Waiting {
    list: Mutex<List>,
    came: Condvar,
}

/// What a message is to those that wait with it.
enum Kind {
    /// It gives a setting a value.
    Value,
    /// It changes nothing: a query, a subscription.
    Look,
    /// It does something: a button pressed, a snapshot saved.
    Act,
}

fn kind_of(m: &Message) -> Kind {
    if matches!(m.addr.as_str(), "/subscribe" | "/unsubscribe") {
        return Kind::Look;
    }
    let first = m.addr.split('/').find(|p| !p.is_empty()).unwrap_or("");
    if first != "desk" && !ROOTS.iter().any(|r| r.0 == first) {
        Kind::Act
    } else if m.args.is_empty() {
        Kind::Look
    } else {
        Kind::Value
    }
}

/// Whether `new` stands in for `old`, both for one setting: a value of the same kind, taken
/// or refused as that would be.
fn stands_in(new: &Message, old: &Message) -> bool {
    match (new.args.first(), old.args.first()) {
        (Some(Arg::Float(x)), Some(Arg::Float(_))) => x.is_finite(),
        (Some(Arg::Int(_)), Some(Arg::Int(_))) => true,
        (Some(Arg::Bool(_)), Some(Arg::Bool(_))) => true,
        _ => false,
    }
}

impl List {
    /// The message at `at`, if it still waits.
    fn at(&mut self, (packet, k): (u64, usize)) -> Option<&mut Option<Message>> {
        let i = usize::try_from(packet.checked_sub(self.first)?).ok()?;
        self.packets.get_mut(i)?.msgs.get_mut(k)
    }

    /// Lets go of the packets none of whose messages waits any more.
    fn tidy(&mut self) {
        let mut places = Vec::with_capacity(self.packets.len());
        let (first, mut next) = (self.first, self.first);
        self.packets.retain(|p| {
            let waits = p.msgs.iter().any(Option::is_some);
            places.push(waits.then_some(next));
            next += u64::from(waits);
            waits
        });
        self.newest.retain(|_, at| {
            let i =
                at.0.checked_sub(first)
                    .and_then(|i| usize::try_from(i).ok());
            let place = i.and_then(|i| places.get(i).copied().flatten());
            if let Some(place) = place {
                at.0 = place;
            }
            place.is_some()
        });
    }
}

impl Waiting {
    /// A packet of `from`'s with `msgs`, to be done after those that wait. How many of its
    /// messages found no room.
    pub(super) fn put(&self, from: SocketAddr, msgs: Vec<Message>) -> usize {
        let mut g = self.list.lock_ok();
        let l = &mut *g;
        if l.packets.len() >= MAX_PACKETS {
            l.tidy();
        }
        let no = l.first + l.packets.len() as u64;
        l.packets.push_back(Packet {
            from,
            msgs: Vec::with_capacity(msgs.len().min(MAX_MESSAGES)),
            sent: msgs.len(),
        });
        let mut left = 0;
        for m in msgs.into_iter().take(MAX_MESSAGES) {
            let kind = kind_of(&m);
            let key = matches!(kind, Kind::Value).then(|| (from, m.addr.clone()));
            let before = key.as_ref().and_then(|k| l.newest.get(k).copied());
            let old = match before {
                Some(at) => l.at(at),
                None => None,
            };
            if let Some(old) = old
                && old.as_ref().is_some_and(|old| stands_in(&m, old))
            {
                *old = None;
                l.messages -= 1;
            }
            if l.messages >= MAX_WAITING {
                left += 1;
                continue;
            }
            let Some(p) = l.packets.back_mut() else {
                break;
            };
            p.msgs.push(Some(m));
            l.messages += 1;
            if let Some(key) = key {
                l.newest.insert(key, (no, p.msgs.len() - 1));
            } else if matches!(kind, Kind::Act) {
                l.newest.clear();
            }
        }
        drop(g);
        self.came.notify_all();
        left
    }

    /// How many packets are kept.
    #[cfg(test)]
    pub(super) fn kept(&self) -> usize {
        self.list.lock_ok().packets.len()
    }

    /// The packets that wait, the first come first, as many as have [`MAX_MESSAGES`]
    /// messages together (the last of them whole); none after `wait` without any.
    pub(super) fn take(&self, wait: Duration) -> Vec<Packet> {
        let g = self.list.lock_ok();
        let none = |l: &mut List| l.packets.is_empty();
        let (mut g, _) = self.came.wait_timeout_while_ok(g, wait, none);
        let l = &mut *g;
        let (mut out, mut n) = (Vec::new(), 0);
        while n < MAX_MESSAGES
            && let Some(p) = l.packets.pop_front()
        {
            let has = p.msgs.iter().flatten().count();
            l.first += 1;
            l.messages -= has;
            n += has;
            out.push(p);
        }
        let first = l.first;
        l.newest.retain(|_, at| at.0 >= first);
        out
    }
}
