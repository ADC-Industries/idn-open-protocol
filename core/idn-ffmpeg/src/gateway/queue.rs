//! A destination's packets waiting to be written, and what gives when there are too many.
//!
//! A stream skips to the next keyframe (its viewers stay near live). A recording waits for
//! its disk, up to a limit in memory: past it, what is queued is still written, the packets
//! coming meanwhile are left out, and once half of it is written the recording goes on in a
//! new file. So a file never has a hole in it.

use super::*;

/// A packet waiting.
pub(super) struct Waiting {
    pub(super) pkt: Arc<Pkt>,
    /// Packets were left out before this one: a recording goes on with it in a new file.
    pub(super) new_file: bool,
}

/// What [`Queue::offer_file`] did with a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Put {
    Queued,
    /// Over the limit with this packet: left out, and so are those after it for now.
    Full,
    /// Left out: the disk hasn't caught up yet.
    LeftOut,
    /// The disk caught up: queued, the first of a new file (which needs a keyframe).
    Resumed,
}

/// The packets waiting for one destination.
#[derive(Default)]
pub(super) struct Queue {
    packets: VecDeque<Waiting>,
    /// What they take in memory.
    bytes: usize,
    /// Its writer has the file or connection open and empties the queue.
    open: bool,
    /// Over the limit: packets are left out until half of it is written.
    full: bool,
}

/// What a packet takes in memory.
fn size(p: &Pkt) -> usize {
    p.data.len() + std::mem::size_of::<Pkt>()
}

impl Queue {
    pub(super) fn len(&self) -> usize {
        self.packets.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// The packet waiting longest.
    pub(super) fn front(&self) -> Option<&Arc<Pkt>> {
        self.packets.front().map(|w| &w.pkt)
    }

    pub(super) fn push(&mut self, pkt: Arc<Pkt>, new_file: bool) {
        self.bytes += size(&pkt);
        self.packets.push_back(Waiting { pkt, new_file });
    }

    pub(super) fn pop(&mut self) -> Option<Waiting> {
        let w = self.packets.pop_front()?;
        self.bytes -= size(&w.pkt);
        Some(w)
    }

    /// Everything waiting dropped, its memory given back.
    pub(super) fn clear(&mut self) {
        self.packets = VecDeque::new();
        self.bytes = 0;
        self.full = false;
    }

    /// The writer starts afresh on an open file or connection: nothing from before.
    pub(super) fn start(&mut self) {
        self.clear();
        self.open = true;
    }

    /// The writer has no file or connection open: what comes now is dropped by
    /// [`start`](Self::start).
    pub(super) fn close(&mut self) {
        self.open = false;
    }

    /// A recording's packet, with at most `limit` bytes waiting (one packet always may).
    pub(super) fn offer_file(&mut self, p: Arc<Pkt>, limit: usize) -> Put {
        if self.full {
            if self.bytes > limit / 2 {
                return Put::LeftOut;
            }
            self.full = false;
            self.push(p, true);
            return Put::Resumed;
        }
        if !self.is_empty() && self.bytes + size(&p) > limit {
            self.full = true;
            return Put::Full;
        }
        self.push(p, false);
        Put::Queued
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(pts: i64, bytes: usize) -> Arc<Pkt> {
        Arc::new(Pkt {
            made: Instant::now(),
            video: true,
            track: 0,
            data: vec![0; bytes],
            pts,
            key: false,
            stamp: 0,
        })
    }

    /// Past the limit packets are left out until half of it is written; the first one after
    /// them starts a new file, and what was queued before is all there, in order.
    #[test]
    fn a_full_queue_goes_on_in_a_new_file_once_half_is_written() {
        let one = size(&pkt(0, 1000));
        let limit = 10 * one;
        let mut q = Queue::default();
        q.start();
        assert!((0..10).all(|i| q.offer_file(pkt(i, 1000), limit) == Put::Queued));
        assert_eq!(q.bytes(), limit);
        assert_eq!(q.offer_file(pkt(10, 1000), limit), Put::Full);
        assert_eq!(q.offer_file(pkt(11, 1000), limit), Put::LeftOut);
        for i in 0..4 {
            let w = q.pop().unwrap();
            assert!(w.pkt.pts == i && !w.new_file);
        }
        // Six of ten still wait.
        assert_eq!(q.offer_file(pkt(12, 1000), limit), Put::LeftOut);
        q.pop().unwrap();
        assert_eq!(q.offer_file(pkt(13, 1000), limit), Put::Resumed);
        assert_eq!(q.offer_file(pkt(14, 1000), limit), Put::Queued);
        let rest: Vec<(i64, bool)> =
            std::iter::from_fn(|| q.pop().map(|w| (w.pkt.pts, w.new_file))).collect();
        let want = [5, 6, 7, 8, 9, 13, 14].map(|i| (i, i == 13));
        assert_eq!(rest, want);
        assert_eq!(q.bytes(), 0);
    }

    /// A packet bigger than the limit is taken when nothing else waits.
    #[test]
    fn one_packet_always_may_wait() {
        let mut q = Queue::default();
        q.start();
        assert_eq!(q.offer_file(pkt(0, 1000), 10), Put::Queued);
        assert_eq!(q.offer_file(pkt(1, 1000), 10), Put::Full);
    }
}
