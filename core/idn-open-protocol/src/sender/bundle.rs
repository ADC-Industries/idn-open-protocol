//! Sound bundled for a receiver on a slow path. Sound-only senders send
//! each block as it is made (a desk's 32 to 256 samples, a card's period): the smallest
//! packets make the lowest latency on a wired network, but on Wi-Fi or through a tunnel
//! every packet costs air time or a round of encryption and framing, and a receiver there
//! holds tens of milliseconds anyway. For such a receiver (its path as this machine routes
//! to it, or `x_idn_audio_ms`, idn-extensions.md §E.6), blocks of sound alone are joined
//! until they hold that many milliseconds; a frame with anything else in it goes as it
//! is, after what was held.

use super::MediaFrame;
use crate::frame::TIMECODE_SYNTHESIZE;
use idn_sound::time::Account;
use std::sync::Arc;
use std::time::Duration;

/// The least a packet of sound holds on Wi-Fi or through a tunnel, ms.
pub(super) const SLOW_PATH_MS: u32 = 5;

/// What a session holds back.
#[derive(Default)]
pub(super) struct Bundle {
    held: Option<MediaFrame>,
    /// How long the block last joined to it plays: the next is due about then.
    block: Duration,
}

/// Held sound waits at least this long for its next block (a source's blocks come a few
/// ms unevenly).
const WAIT_LEAST: Duration = Duration::from_millis(10);

/// A frame carrying sound and nothing else (what can be joined).
fn sound_only(f: &MediaFrame) -> bool {
    let gpu = {
        #[cfg(feature = "gpu")]
        {
            f.gpu.is_some()
        }
        #[cfg(not(feature = "gpu"))]
        {
            false
        }
    };
    f.planes.is_empty()
        && !gpu
        && f.hx_video.is_none()
        && f.hx_audio.is_none()
        // (Its own coded sound, AAC passed through: sent as it is.)
        && f.content_id.is_none()
        && f.captions.is_empty()
        // No metadata, or only the site clock's tag (every block in a site carries it:
        // none was ever joined there).
        && f.metadata.as_deref().is_none_or(clock_tag_only)
        && f.audio.first().is_some_and(|c| !c.is_empty())
}

/// Metadata that is just the site clock's tag (`<x_idn_clock gm="…"/>`).
fn clock_tag_only(m: &str) -> bool {
    crate::xml::parse(m).is_some_and(|e| e.name == "x_idn_clock" && e.children.is_empty())
}

/// Whether `t` is where `n` samples at `rate` from `start` end, within two samples (all
/// in 100 ns units). Never by a time the application left out (`TIMECODE_SYNTHESIZE`, on
/// every block alike: any two followed on, a gap between them or not).
fn ends_at(start: i64, n: usize, rate: u32, t: i64) -> bool {
    if start == TIMECODE_SYNTHESIZE || t == TIMECODE_SYNTHESIZE {
        return false;
    }
    let rate = i64::from(rate.max(1));
    let end = start.saturating_add(n as i64 * 10_000_000 / rate);
    t.abs_diff(end) <= (2 * 10_000_000 / rate) as u64
}

/// Whether sound with the account `next` goes on exactly where `n` samples with the account
/// `held` end: the same rate, clock and added time, and the next sample's number. Neither
/// with one: nothing said against it. One with and one without: no.
fn account_follows(held: Option<Account>, n: usize, next: Option<Account>) -> bool {
    held.map(|a| a.skip(n)) == next
}

fn copy_of(f: &MediaFrame) -> MediaFrame {
    MediaFrame {
        fourcc: f.fourcc,
        width: f.width,
        height: f.height,
        planes: f.planes.clone(),
        frame_rate: f.frame_rate,
        audio: f.audio.clone(),
        sample_rate: f.sample_rate,
        timecode: f.timecode,
        timestamp: f.timestamp,
        // (The site clock's tag, when it has one: the joined block's time is site time.)
        metadata: f.metadata.clone(),
        account: f.account,
        interlaced: f.interlaced,
        // (Its coded sound, if any was made, is the first block's alone.)
        content_id: None,
        ..Default::default()
    }
}

impl Bundle {
    /// What is held, to send now (the source went quiet: held sound isn't kept waiting).
    pub(super) fn flush(&mut self) -> Option<Arc<MediaFrame>> {
        self.held.take().map(Arc::new)
    }

    /// How long the next block is waited for before what is held goes on its own
    /// ([`flush`](Self::flush)): two blocks' time; none held, `None`. (The last sound
    /// before a pause waited 200 ms, and came too late to play.)
    pub(super) fn wait(&self) -> Option<Duration> {
        self.held
            .is_some()
            .then(|| (self.block * 2).max(WAIT_LEAST))
    }

    /// The frames to send now for `f`, in order (none while sound is being held):
    /// `min_ms` 0 sends everything as it comes.
    pub(super) fn take(&mut self, f: Arc<MediaFrame>, min_ms: u32) -> Vec<Arc<MediaFrame>> {
        if min_ms == 0 || !sound_only(&f) {
            return self
                .held
                .take()
                .map(Arc::new)
                .into_iter()
                .chain([f])
                .collect();
        }
        let mut out = Vec::new();
        // Joined only when it follows on: the same rate, channels and clock tag, and its
        // time where the held sound ends (within two samples) — a gap (a sender that
        // paused, blocks dropped on a slow path) isn't closed up. The time is the
        // sample-counted timecode or the timestamp: one taken as each block was
        // sent is off by the sender's scheduling, far more than two samples, and nothing
        // was joined. Accounts, where the blocks have them, must go on without a gap too;
        // the joined block keeps the first one's.
        let follows = self.held.as_ref().is_some_and(|h| {
            let (n, rate) = (h.audio[0].len(), h.sample_rate);
            h.sample_rate == f.sample_rate
                && h.audio.len() == f.audio.len()
                && h.metadata == f.metadata
                && account_follows(h.account, n, f.account)
                && (ends_at(h.timecode, n, rate, f.timecode)
                    || ends_at(h.timestamp, n, rate, f.timestamp))
        });
        match self.held.as_mut() {
            Some(h) if follows => {
                // (The held channel is this bundle's own after the first block joined:
                // taken back without a copy from then on.)
                for (d, s) in h.audio.iter_mut().zip(&f.audio) {
                    let mut joined = std::mem::take(d).into_vec();
                    joined.extend_from_slice(s);
                    *d = joined.into();
                }
            }
            _ => {
                out.extend(self.held.take().map(Arc::new));
                self.held = Some(copy_of(&f));
            }
        }
        self.block = super::queue::sound_len(&f);
        let enough = self.held.as_ref().is_some_and(|h| {
            h.audio[0].len() as u64 * 1000 >= u64::from(min_ms) * u64::from(h.sample_rate.max(1))
        });
        if enough {
            out.extend(self.held.take().map(Arc::new));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sound(n: usize, ts: i64) -> Arc<MediaFrame> {
        Arc::new(MediaFrame {
            audio: crate::samples::Samples::share(vec![vec![0.5; n]; 2]),
            sample_rate: 48_000,
            timestamp: ts,
            ..Default::default()
        })
    }

    #[test]
    fn a_gap_a_clock_tag_and_a_quiet_source() {
        let mut b = Bundle::default();
        // A gap (blocks missing): what was held goes, the next starts anew.
        assert!(b.take(sound(32, 0), SLOW_PATH_MS).is_empty());
        let out = b.take(sound(32, 100_000), SLOW_PATH_MS);
        assert_eq!(
            out.len(),
            1,
            "the held block alone, not closed up with the next"
        );
        assert_eq!(out[0].audio[0].len(), 32);
        // The source goes quiet: what is held is sent.
        let held = b.flush().expect("held");
        assert_eq!(held.timestamp, 100_000);
        assert!(b.flush().is_none());
        // In a site every block carries the clock's tag: still joined, the tag kept.
        let tagged = |ts: i64| {
            let mut f = copy_of(&sound(32, ts));
            f.metadata = Some(crate::ext::clock_metadata("ab12"));
            Arc::new(f)
        };
        let mut sent = Vec::new();
        for k in 0..8 {
            sent.extend(b.take(tagged(k * 6667), SLOW_PATH_MS));
        }
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].audio[0].len(), 256);
        assert!(
            sent[0]
                .metadata
                .as_deref()
                .is_some_and(|m| m.contains("x_idn_clock"))
        );
        // AAC passed through (a content id): as it is.
        let mut coded = copy_of(&sound(32, 0));
        coded.content_id = Some(7);
        assert_eq!(b.take(Arc::new(coded), SLOW_PATH_MS).len(), 1);
    }

    /// Blocks whose timecodes were left to the library are joined by their timestamps
    /// alone: a gap isn't closed up.
    #[test]
    fn blocks_without_a_timecode_are_not_joined_across_a_gap() {
        let block = |ts: i64| {
            let mut f = copy_of(&sound(32, ts));
            f.timecode = TIMECODE_SYNTHESIZE;
            Arc::new(f)
        };
        let mut b = Bundle::default();
        assert!(b.take(block(0), SLOW_PATH_MS).is_empty());
        assert!(b.take(block(6667), SLOW_PATH_MS).is_empty(), "follows on");
        let out = b.take(block(1_000_000), SLOW_PATH_MS);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].audio[0].len(), 64);
    }

    /// Blocks with accounts are joined while each goes on exactly where the one before
    /// ends, and the joined block has the first one's account.
    #[test]
    fn blocks_are_joined_only_when_their_accounts_go_on() {
        use idn_sound::time::Clock;
        let first = Account::taken(1_000, 48_000, Clock::Site(7)).after(500);
        let block = |k: i64, account: Option<Account>| {
            let mut f = copy_of(&sound(32, k * 6667));
            f.account = account;
            Arc::new(f)
        };
        let mut b = Bundle::default();
        let mut sent = Vec::new();
        for k in 0..8 {
            let account = first.skip(32 * k as usize);
            sent.extend(b.take(block(k, Some(account)), SLOW_PATH_MS));
        }
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].audio[0].len(), 256);
        assert_eq!(sent[0].account, Some(first), "the first block's");
        // The times go on, the accounts don't: not joined.
        let next = first.skip(32);
        for other in [
            Some(next.skip(1)),
            Some(first),
            Some(next.after(1)),
            Some(Account {
                rate: 44_100,
                ..next
            }),
            Some(Account {
                clock: Clock::Site(8),
                ..next
            }),
            Some(Account {
                clock: Clock::Own(7),
                ..next
            }),
            None,
        ] {
            let mut b = Bundle::default();
            assert!(b.take(block(0, Some(first)), SLOW_PATH_MS).is_empty());
            let out = b.take(block(1, other), SLOW_PATH_MS);
            assert_eq!(out.len(), 1, "{other:?}");
            assert_eq!(out[0].audio[0].len(), 32);
            assert_eq!(out[0].account, Some(first));
            assert_eq!(b.flush().expect("held").account, other);
        }
        // One without, then one with.
        let mut b = Bundle::default();
        assert!(b.take(block(0, None), SLOW_PATH_MS).is_empty());
        assert_eq!(b.take(block(1, Some(next)), SLOW_PATH_MS).len(), 1);
    }

    /// What is held waits about two blocks for the next, not a fifth of a second.
    #[test]
    fn held_sound_waits_for_its_next_block_only() {
        let mut b = Bundle::default();
        assert_eq!(b.wait(), None);
        b.take(sound(32, 0), 40);
        assert_eq!(b.wait(), Some(WAIT_LEAST));
        b.flush();
        b.take(sound(960, 0), 40);
        assert_eq!(b.wait(), Some(Duration::from_millis(40)));
        b.flush();
        assert_eq!(b.wait(), None);
    }

    #[test]
    fn small_blocks_joined_to_five_ms_on_a_slow_path() {
        let mut b = Bundle::default();
        // 32 samples (0.67 ms): eight make 5.33 ms.
        let mut sent = Vec::new();
        for k in 0..16 {
            sent.extend(b.take(sound(32, k * 6667), SLOW_PATH_MS));
        }
        assert_eq!(sent.len(), 2);
        assert!(
            sent.iter()
                .all(|f| f.audio[0].len() == 256 && f.audio.len() == 2)
        );
        assert_eq!(sent[0].timestamp, 0, "the first block's time");
        assert_eq!(sent[1].timestamp, 8 * 6667);
        assert!(sent[0].content_id.is_none());
        // Not on a fast path: each as it comes.
        assert_eq!(b.take(sound(32, 0), 0).len(), 1);
    }

    #[test]
    fn a_frame_with_more_than_sound_goes_after_what_was_held() {
        let mut b = Bundle::default();
        assert!(b.take(sound(32, 0), SLOW_PATH_MS).is_empty());
        let mut pic = copy_of(&sound(1600, 10));
        pic.metadata = Some("<x/>".into());
        let out = b.take(Arc::new(pic), SLOW_PATH_MS);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].audio[0].len(), 32);
        assert!(out[1].metadata.is_some());
    }

    /// Blocks stamped as they were sent (off by the sender's scheduling) are joined by
    /// their sample-counted timecode (only exact timestamps were).
    #[test]
    fn blocks_sent_late_are_joined_by_their_timecode() {
        let mut b = Bundle::default();
        let mut sent = Vec::new();
        for k in 0..8i64 {
            let mut f = copy_of(&sound(32, k * 6667 + (k % 3) * 3_000));
            f.timecode = 1_000_000 + k * 32 * 10_000_000 / 48_000;
            sent.extend(b.take(Arc::new(f), SLOW_PATH_MS));
        }
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].audio[0].len(), 256);
    }
}
