//! What waits to be written on a connection's media streams, and the rule for skipping a
//! message instead of letting it wait.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

/// What a media stream carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Pictures,
    Sound,
}

impl Kind {
    pub(crate) fn of(is_video: bool) -> Kind {
        if is_video {
            Kind::Pictures
        } else {
            Kind::Sound
        }
    }
}

/// A message's bytes on its stream: its length, then the frame (§2.3.2).
pub(crate) fn message_len(frame: &[u8]) -> u64 {
    frame.len() as u64 + 4
}

/// The bytes of pictures that may wait before a new one of `len` bytes is skipped: about two
/// of its size, at least 512 kB. A receiver that is behind then loses whole pictures, and the
/// delay stays at a few of them instead of growing to seconds.
pub(crate) fn pictures_limit(len: u64) -> u64 {
    (2 * len).clamp(512 << 10, 16 << 20)
}

/// How long pictures leave the room to waiting sound of which nothing gets written. A
/// receiver that stopped taking the sound alone must not hold the pictures for good.
const SOUND_STUCK: Duration = Duration::from_millis(500);
/// [`Backlog::stuck_at`]: the sound isn't stuck.
const NOT_STUCK: u64 = u64::MAX;

/// The bytes queued for a connection's media streams and not yet taken by quinn. Pictures
/// and sound are counted apart and each is judged by its own: with one count for both,
/// waiting sound kept every picture skipped on a slow path.
pub(crate) struct Backlog {
    pictures: AtomicU64,
    sound: AtomicU64,
    /// Sound is skipped only far behind: with this much of it waiting.
    sound_limit: u64,
    /// Sound messages done with so far.
    sound_done: AtomicU64,
    /// The count of [`Self::sound_done`] at which the pictures last gave up waiting for the
    /// sound: they don't wait again until it moves.
    stuck_at: AtomicU64,
    /// The sound stream has ended: what is still counted for it never goes.
    sound_over: AtomicBool,
    /// No sound waits any more, or its stream ended.
    sound_out: Notify,
}

impl Backlog {
    pub(crate) fn new(sound_limit: u64) -> Backlog {
        Backlog {
            pictures: AtomicU64::new(0),
            sound: AtomicU64::new(0),
            sound_limit,
            sound_done: AtomicU64::new(0),
            stuck_at: AtomicU64::new(NOT_STUCK),
            sound_over: AtomicBool::new(false),
            sound_out: Notify::new(),
        }
    }

    fn count(&self, kind: Kind) -> &AtomicU64 {
        match kind {
            Kind::Pictures => &self.pictures,
            Kind::Sound => &self.sound,
        }
    }

    /// The bytes of `kind` waiting.
    pub(crate) fn waiting(&self, kind: Kind) -> u64 {
        self.count(kind).load(Ordering::Acquire)
    }

    /// Whether a message of `len` bytes may wait too; if not, it is skipped.
    pub(crate) fn takes(&self, kind: Kind, len: u64) -> bool {
        self.waiting(kind)
            < match kind {
                Kind::Pictures => pictures_limit(len),
                Kind::Sound => self.sound_limit,
            }
    }

    /// A message of `len` bytes was queued.
    pub(crate) fn add(&self, kind: Kind, len: u64) {
        self.count(kind).fetch_add(len, Ordering::AcqRel);
    }

    /// A message counted with [`add`](Self::add) was written, or never will be.
    pub(crate) fn done(&self, kind: Kind, len: u64) {
        let before = self.count(kind).fetch_sub(len, Ordering::AcqRel);
        if kind == Kind::Sound {
            self.sound_done.fetch_add(1, Ordering::AcqRel);
            if before == len {
                self.sound_out.notify_waiters();
            }
        }
    }

    /// The sound stream ended: pictures wait for it no more.
    pub(super) fn end_sound(&self) {
        self.sound_over.store(true, Ordering::Release);
        self.sound_out.notify_waiters();
    }

    /// Waits until no sound waits to be written. The room a connection has for data on its
    /// way is one for all its streams: pictures that went on writing took what the receiver's
    /// acknowledgements freed, and the sound behind them came late or was dropped.
    pub(super) async fn sound_first(&self) {
        loop {
            // (Made before the check: an end between the two still wakes it.)
            let out = self.sound_out.notified();
            let done = self.sound_done.load(Ordering::Acquire);
            if self.waiting(Kind::Sound) == 0
                || self.sound_over.load(Ordering::Acquire)
                || self.stuck_at.load(Ordering::Acquire) == done
            {
                return;
            }
            if tokio::time::timeout(SOUND_STUCK, out).await.is_err()
                && self.sound_done.load(Ordering::Acquire) == done
            {
                self.stuck_at.store(done, Ordering::Release);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn pictures_are_skipped_behind_two_of_them_and_sound_only_far_behind() {
        const KB: u64 = 1 << 10;
        const MB: u64 = 1 << 20;
        // (kind, its length, pictures waiting, sound waiting, taken)
        let cases = [
            // Nothing waits: anything goes, however large.
            (Kind::Pictures, 64 * MB, 0, 0, true),
            (Kind::Sound, 4 * MB, 0, 0, true),
            // Small pictures may wait up to 512 kB, large ones up to two of their size, and
            // never more than 16 MB.
            (Kind::Pictures, 10 * KB, 512 * KB - 1, 0, true),
            (Kind::Pictures, 10 * KB, 512 * KB, 0, false),
            (Kind::Pictures, MB, 2 * MB - 1, 0, true),
            (Kind::Pictures, MB, 2 * MB, 0, false),
            (Kind::Pictures, 20 * MB, 16 * MB - 1, 0, true),
            (Kind::Pictures, 20 * MB, 16 * MB, 0, false),
            // Sound up to its own limit, whatever its length.
            (Kind::Sound, KB, 0, 2 * MB - 1, true),
            (Kind::Sound, KB, 0, 2 * MB, false),
            // Neither is held to the other's backlog.
            (Kind::Pictures, 10 * KB, 0, 64 * MB, true),
            (Kind::Sound, KB, 64 * MB, 0, true),
        ];
        for (kind, len, pictures, sound, want) in cases {
            let b = Backlog::new(2 * MB);
            b.add(Kind::Pictures, pictures);
            b.add(Kind::Sound, sound);
            assert_eq!(
                b.takes(kind, len),
                want,
                "{kind:?} of {len} with {pictures} of pictures and {sound} of sound waiting"
            );
        }
    }

    #[test]
    fn a_message_done_no_longer_waits() {
        let b = Backlog::new(100);
        b.add(Kind::Sound, 60);
        b.add(Kind::Sound, 40);
        b.add(Kind::Pictures, 7);
        assert!(!b.takes(Kind::Sound, 1));
        b.done(Kind::Sound, 60);
        assert!(b.takes(Kind::Sound, 1));
        assert_eq!((b.waiting(Kind::Sound), b.waiting(Kind::Pictures)), (40, 7));
    }

    /// Runs the pictures' wait beside `then` (after 50 ms): how long it took.
    fn waited(b: &Arc<Backlog>, then: impl FnOnce(&Backlog) + Send + 'static) -> Duration {
        let other = b.clone();
        crate::quic::runtime().block_on(async {
            let t = Instant::now();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                then(&other);
            });
            tokio::time::timeout(Duration::from_secs(10), b.sound_first())
                .await
                .expect("the pictures go on");
            t.elapsed()
        })
    }

    #[test]
    fn pictures_wait_until_the_sound_is_out() {
        let b = Arc::new(Backlog::new(1000));
        b.add(Kind::Sound, 10);
        let t = waited(&b, |b| b.done(Kind::Sound, 10));
        assert!(t >= Duration::from_millis(45), "{t:?}");
        // The sound stream ended with some of it still counted.
        b.add(Kind::Sound, 10);
        let t = waited(&b, |b| b.end_sound());
        assert!(t >= Duration::from_millis(45), "{t:?}");
        // Nothing is waited for after that.
        let t = Instant::now();
        crate::quic::runtime().block_on(b.sound_first());
        assert!(t.elapsed() < Duration::from_millis(400));
    }

    #[test]
    fn sound_that_never_moves_holds_the_pictures_only_once() {
        let b = Arc::new(Backlog::new(1000));
        b.add(Kind::Sound, 10);
        b.add(Kind::Sound, 10);
        let t = waited(&b, |_| ());
        assert!(t >= SOUND_STUCK - Duration::from_millis(5), "{t:?}");
        let t = Instant::now();
        crate::quic::runtime().block_on(b.sound_first());
        assert!(t.elapsed() < SOUND_STUCK, "not waited for again");
        // It moves: the pictures leave it the room again.
        b.done(Kind::Sound, 10);
        let t = waited(&b, |b| b.done(Kind::Sound, 10));
        assert!(t >= Duration::from_millis(45), "{t:?}");
    }
}
