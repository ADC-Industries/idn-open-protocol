//! Sound waiting for one session's WebSocket (§V.8), apart from its JSON: each frame kept
//! for its window (a live link's `ws_queue_s`; a handset's the longer of that and its
//! channel's store-and-forward window, §V.13.6), the oldest going first past it, counted.
//! A handset's frames are kept after they are sent too, for their window: a link that
//! died without a word (cellular: no FIN, noticed only at the idle timeout) swallowed
//! what was written into it, and a resume sends again whatever the client says it didn't
//! get (`have`). Frame bodies are shared by every listener (`Arc<[u8]>`), and every
//! queue on the site counts against one byte budget (`frame_budget_mb`): each may hold a
//! share of it, and past it there is still room for those that hold little, so listeners
//! who stopped reading take nobody else's sound.

use super::Sid;
use idn_common::sync::LockOk as _;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Frames one session's queue holds at most, whatever its windows.
pub const FRAME_QUEUE_MAX: usize = 20_000;
/// What a queued frame costs the budget beyond its body (its header, its place).
const OVERHEAD: u64 = 64;
/// The part of the site's budget one session's queue may hold: past it its own oldest go.
const SHARE: u64 = 8;
/// The same for a guest's.
pub(super) const SHARE_GUEST: u64 = 64;
/// No share is less than this, bytes.
const SHARE_LEAST: u64 = 64_000;
/// The part of the budget there is beyond it for the queues that hold little.
const RESERVE: u64 = 4;
/// Little: up to this part of the budget (62 kB of 64 MB, some seconds of speech).
const LITTLE: u64 = 1024;

/// The site's byte budget for queued sound (all sessions together).
#[derive(Debug, Default)]
pub struct Budget {
    used: AtomicU64,
    limit: AtomicU64,
    /// Frames dropped site-wide because the budget was spent.
    pub dropped: AtomicU64,
}

impl Budget {
    pub fn new(limit_bytes: u64) -> Budget {
        let b = Budget::default();
        b.limit.store(limit_bytes, Ordering::Relaxed);
        b
    }

    pub fn set_limit(&self, bytes: u64) {
        self.limit.store(bytes, Ordering::Relaxed);
    }

    /// Bytes queued now.
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Whether a queue that holds `held` bytes may take `more`: within the budget, or
    /// within the reserve beyond it for one that holds little.
    fn has_room(&self, held: u64, more: u64) -> bool {
        let (used, limit) = (self.used(), self.limit.load(Ordering::Relaxed));
        used + more <= limit
            || (held + more <= limit / LITTLE && used + more <= limit + limit / RESERVE)
    }

    /// The most one queue may hold, one part in `part` of the budget.
    fn share(&self, part: u64) -> u64 {
        (self.limit.load(Ordering::Relaxed) / part).max(SHARE_LEAST)
    }
}

/// One frame for one listener.
pub struct Queued {
    pub kind: u8,
    pub talker: Sid,
    pub channel: u32,
    pub seq: u32,
    /// The Opus packet, shared by every listener of it.
    pub body: Arc<[u8]>,
    pub at: Instant,
    pub keep: Duration,
    /// Kept after it is sent, for a resume to send again (a handset's).
    pub retain: bool,
    pub sent: bool,
    /// Of one conversation in a dispatch line: dropped when the session becomes someone
    /// who may not hear it ([`FrameQueue::forget_private`]).
    pub private: bool,
}

impl Queued {
    fn cost(&self) -> u64 {
        self.body.len() as u64 + OVERHEAD
    }

    fn expired(&self) -> bool {
        self.at.elapsed() > self.keep
    }

    /// As the client gets it: kind, talker, channel, seq (little-endian), the packet
    /// (`idn_voice_audio::AudioFrame`, the clients' own reading of it).
    fn bytes(&self) -> Vec<u8> {
        idn_voice_audio::AudioFrame {
            kind: self.kind,
            talker: self.talker,
            channel: self.channel,
            seq: self.seq,
            packet: &self.body,
        }
        .to_bytes()
    }
}

#[derive(Default)]
struct Ring {
    q: VecDeque<Queued>,
    /// Every frame before it is sent; from it on, some may be (a resume's `have`).
    cursor: usize,
    bytes: u64,
}

/// One session's queue (one per connection: a resumed handset's moves to a new one).
pub struct FrameQueue {
    r: Mutex<Ring>,
    budget: Arc<Budget>,
    /// Its share of the budget: one part in this many.
    part: u64,
    pub ready: tokio::sync::Notify,
    /// Frames this session lost: past their window unsent, or the budget spent.
    pub dropped: AtomicU64,
}

impl FrameQueue {
    pub fn new(budget: Arc<Budget>) -> FrameQueue {
        FrameQueue::with_part(budget, SHARE)
    }

    /// A queue that may hold one part in `part` of the budget.
    pub(super) fn with_part(budget: Arc<Budget>, part: u64) -> FrameQueue {
        FrameQueue {
            r: Mutex::default(),
            budget,
            part,
            ready: tokio::sync::Notify::new(),
            dropped: AtomicU64::new(0),
        }
    }

    /// Takes the front frame off; whether it went unsent (lost).
    fn pop(&self, r: &mut Ring) -> Option<bool> {
        let e = r.q.pop_front()?;
        r.cursor = r.cursor.saturating_sub(1);
        r.bytes -= e.cost();
        self.budget.used.fetch_sub(e.cost(), Ordering::Relaxed);
        Some(!e.sent)
    }

    /// Off the front: what is past its window, and what was sent and isn't kept. Frames
    /// lost (unsent).
    fn prune(&self, r: &mut Ring) -> u64 {
        let mut lost = 0;
        while r
            .q
            .front()
            .is_some_and(|e| e.expired() || (e.sent && !e.retain))
        {
            if self.pop(r) == Some(true) {
                lost += 1;
            }
        }
        lost
    }

    fn count(&self, lost: u64) -> u64 {
        if lost > 0 {
            self.dropped.fetch_add(lost, Ordering::Relaxed);
        }
        lost
    }

    /// Queues a frame: frames lost for it (past their windows, the queue's bounds, the
    /// site's budget; this one too if the budget has no room even then). It never waits.
    /// With the budget spent, a queue that holds much gives up its oldest until it holds
    /// little. (A few listeners who read nothing held all of it, and each new frame of
    /// everyone who had nothing waiting was dropped.)
    pub fn push(&self, e: Queued) -> u64 {
        let mut r = self.r.lock_ok();
        let mut lost = self.prune(&mut r);
        let c = e.cost();
        let share = self.budget.share(self.part);
        while !r.q.is_empty() {
            let room = self.budget.has_room(r.bytes, c);
            if room && r.q.len() < FRAME_QUEUE_MAX && r.bytes + c <= share {
                break;
            }
            if !room {
                self.budget.dropped.fetch_add(1, Ordering::Relaxed);
            }
            if self.pop(&mut r) == Some(true) {
                lost += 1;
            }
        }
        if !self.budget.has_room(r.bytes, c) {
            // (Others' queues hold the budget: this frame goes.)
            self.budget.dropped.fetch_add(1, Ordering::Relaxed);
            drop(r);
            return self.count(lost + 1);
        }
        r.bytes += c;
        self.budget.used.fetch_add(c, Ordering::Relaxed);
        r.q.push_back(e);
        drop(r);
        self.ready.notify_one();
        self.count(lost)
    }

    /// The next frame to send, marked sent (frames past their window skipped, counted).
    pub fn take(&self) -> Option<Vec<u8>> {
        let mut r = self.r.lock_ok();
        let mut lost = self.prune(&mut r);
        let mut out = None;
        while r.cursor < r.q.len() {
            let i = r.cursor;
            r.cursor += 1;
            let e = &mut r.q[i];
            if e.sent {
                continue;
            }
            e.sent = true;
            if e.expired() {
                e.retain = false;
                lost += 1;
                continue;
            }
            out = Some(e.bytes());
            break;
        }
        lost += self.prune(&mut r);
        drop(r);
        self.count(lost);
        out
    }

    /// Drops the frames of dispatch lines' conversations, sent or not: the session is
    /// another person now (a handset's driver changed), or lost the dispatch permission.
    pub fn forget_private(&self) {
        self.forget(|e| e.private);
    }

    /// Drops the frames `which` picks out, sent or not.
    pub fn forget(&self, which: impl Fn(&Queued) -> bool) {
        let mut r = self.r.lock_ok();
        let old = std::mem::take(&mut *r);
        r.bytes = old.bytes;
        for (i, e) in old.q.into_iter().enumerate() {
            if which(&e) {
                r.bytes -= e.cost();
                self.budget.used.fetch_sub(e.cost(), Ordering::Relaxed);
                continue;
            }
            r.cursor += usize::from(i < old.cursor);
            r.q.push_back(e);
        }
    }

    /// Frames not yet sent.
    pub fn pending(&self) -> usize {
        let r = self.r.lock_ok();
        r.q.iter().skip(r.cursor).filter(|e| !e.sent).count()
    }

    /// A resumed handset's new queue with what `old` holds, past-window frames dropped.
    /// `have` (the client's last `seq` from each talker): what it got is sent, the rest —
    /// written into a link that died, or never sent — is sent again, in order. Without it,
    /// what was sent counts as received.
    pub fn take_from(old: &FrameQueue, have: Option<&HashMap<Sid, u32>>) -> FrameQueue {
        let q = FrameQueue::with_part(old.budget.clone(), old.part);
        let mut ring = std::mem::take(&mut *old.r.lock_ok());
        let lost = old.prune(&mut ring);
        if let Some(have) = have {
            for e in ring.q.iter_mut() {
                e.sent = have.get(&e.talker).is_some_and(|s| e.seq <= *s);
            }
            ring.cursor = 0;
        }
        q.dropped.store(
            old.dropped.load(Ordering::Relaxed) + lost,
            Ordering::Relaxed,
        );
        *q.r.lock_ok() = ring;
        // (What waits goes out as soon as the new connection's writer starts.)
        q.ready.notify_one();
        q
    }
}

impl Drop for FrameQueue {
    fn drop(&mut self) {
        let r = self.r.lock_ok();
        self.budget.used.fetch_sub(r.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(talker: Sid, seq: u32, keep_ms: u64, retain: bool) -> Queued {
        Queued {
            kind: 1,
            talker,
            channel: 3,
            seq,
            body: Arc::from(&[0xF8u8, seq as u8][..]),
            at: Instant::now(),
            keep: Duration::from_millis(keep_ms),
            retain,
            sent: false,
            private: false,
        }
    }

    /// A conversation's frames go, sent or not, when the session becomes someone else; the
    /// others stay, in order and counted.
    #[test]
    fn a_conversations_frames_are_forgotten() {
        let b = Arc::new(Budget::new(1 << 20));
        let q = FrameQueue::new(b.clone());
        for s in 1..=4 {
            let mut f = frame(7, s, 60_000, true);
            f.private = s % 2 == 0;
            q.push(f);
        }
        q.take().unwrap();
        q.take().unwrap();
        q.forget_private();
        assert_eq!(q.pending(), 1);
        assert_eq!(b.used(), 2 * (OVERHEAD + 2));
        assert_eq!(q.take().unwrap()[9..13], 3u32.to_le_bytes());
        assert!(q.take().is_none());
        // Nor does a resume bring them back.
        let r = FrameQueue::take_from(&q, Some(&HashMap::new()));
        assert_eq!(r.pending(), 2);
        drop((q, r));
        assert_eq!(b.used(), 0);
    }

    /// Frames past their window are dropped when taken and when moved to a resumed
    /// connection, not only when another is queued (stale sound on resume).
    #[test]
    fn past_their_window_frames_are_never_sent() {
        let b = Arc::new(Budget::new(1 << 20));
        let q = FrameQueue::new(b.clone());
        q.push(frame(1, 1, 30, true));
        q.push(frame(1, 2, 60_000, true));
        std::thread::sleep(Duration::from_millis(60));
        let f = q.take().unwrap();
        assert_eq!(f[9..13], 2u32.to_le_bytes());
        assert_eq!(q.dropped.load(Ordering::Relaxed), 1);
        let q2 = FrameQueue::new(b.clone());
        q2.push(frame(1, 1, 30, true));
        std::thread::sleep(Duration::from_millis(60));
        let moved = FrameQueue::take_from(&q2, None);
        assert_eq!(moved.pending(), 0);
        assert!(moved.take().is_none());
        drop((q, q2, moved));
        assert_eq!(b.used(), 0);
    }

    /// A handset's sent frames are kept: a resume with `have` sends again what the client
    /// didn't get, in order.
    #[test]
    fn a_resume_sends_again_what_the_client_did_not_get() {
        let b = Arc::new(Budget::new(1 << 20));
        let q = FrameQueue::new(b.clone());
        for s in 1..=4 {
            q.push(frame(7, s, 60_000, true));
        }
        q.push(frame(9, 1, 60_000, true));
        for _ in 0..5 {
            q.take().unwrap();
        }
        assert_eq!(q.pending(), 0);
        let have: HashMap<Sid, u32> = idn_voice_audio::have::parse("7:2, 9:1, junk");
        let r = FrameQueue::take_from(&q, Some(&have));
        assert_eq!(r.pending(), 2);
        assert_eq!(r.take().unwrap()[9..13], 3u32.to_le_bytes());
        assert_eq!(r.take().unwrap()[9..13], 4u32.to_le_bytes());
        assert!(r.take().is_none());
    }

    fn big(seq: u32) -> Queued {
        Queued {
            body: Arc::from(vec![seq as u8; 4000]),
            ..frame(1, seq, 60_000, false)
        }
    }

    /// Listeners who read nothing keep to their shares, and with the whole budget held by
    /// them a frame still reaches one who reads.
    #[test]
    fn stalled_listeners_take_nobody_elses_sound() {
        let limit = 64_000_000;
        let b = Arc::new(Budget::new(limit));
        let guest = FrameQueue::with_part(b.clone(), SHARE_GUEST);
        for s in 1..=1000 {
            guest.push(big(s));
        }
        assert!((900_000..=limit / SHARE_GUEST).contains(&b.used()));
        assert_eq!(b.dropped.load(Ordering::Relaxed), 0, "its own share alone");
        let stalled: Vec<_> = (0..10).map(|_| FrameQueue::new(b.clone())).collect();
        for s in 1..=2000 {
            for q in &stalled {
                q.push(big(s));
            }
        }
        // (Small ones too, for the last of the room.)
        for q in &stalled {
            q.push(frame(1, 2001, 60_000, false));
        }
        for q in &stalled {
            assert!(q.r.lock_ok().bytes <= limit / SHARE);
        }
        let healthy = FrameQueue::new(b.clone());
        for s in 1..=500 {
            assert_eq!(healthy.push(frame(9, s, 60_000, false)), 0);
            assert_eq!(healthy.take().unwrap()[9..13], s.to_le_bytes());
        }
        assert!(b.used() <= limit + limit / RESERVE);
        drop((guest, stalled, healthy));
        assert_eq!(b.used(), 0);
    }

    /// The site's budget: past it the queue's oldest go, counted.
    #[test]
    fn the_budget_holds() {
        let b = Arc::new(Budget::new(3 * (OVERHEAD + 2)));
        let q = FrameQueue::new(b.clone());
        for s in 1..=5 {
            q.push(frame(1, s, 60_000, false));
        }
        assert_eq!(q.pending(), 3);
        assert_eq!(q.dropped.load(Ordering::Relaxed), 2);
        assert!(b.dropped.load(Ordering::Relaxed) >= 2);
        assert_eq!(q.take().unwrap()[9..13], 3u32.to_le_bytes());
    }
}
