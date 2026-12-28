//! Sound a recording's writer couldn't take yet, its queue being full: it goes with the next
//! frame's, stamped from its own start, up to 2 s; beyond that the oldest is dropped, counted
//! and said. (It was dropped without a word, or went stamped as the frame it was written with:
//! the recording had a hole as long as it had waited, then lost as much sound.)

use super::*;

/// The most kept for a writer, seconds.
const KEPT_S: usize = 2;

/// What one writer is owed.
pub(super) struct Owed {
    /// Whose writer, for the log.
    who: &'static str,
    sound: Option<Carried>,
    /// Samples of each channel dropped so far, and the log's throttle for saying so.
    dropped: u64,
    said: idn_open_protocol::log::Throttle,
}

impl Owed {
    pub(super) fn new(who: &'static str) -> Owed {
        Owed {
            who,
            sound: None,
            dropped: 0,
            said: idn_open_protocol::log::Throttle::new(Duration::from_secs(10)),
        }
    }

    /// `sound` at `rate`, taken at `at` (timecode, timestamp), after what is owed: all there is
    /// to write now, and when it was taken.
    pub(super) fn with(&mut self, sound: Vec<Vec<f32>>, rate: u32, at: (i64, i64)) -> Carried {
        let (mut all, at) = match self.sound.take() {
            Some((mut held, from)) => {
                let n = held.first().map_or(0, Vec::len);
                if held.len() < sound.len() {
                    held.resize(sound.len(), vec![0.0; n]);
                }
                for (h, s) in held.iter_mut().zip(&sound) {
                    h.extend_from_slice(s);
                }
                (held, from)
            }
            None => (sound, at),
        };
        let most = rate as usize * KEPT_S;
        let over = all.first().map_or(0, |c| c.len().saturating_sub(most));
        if over == 0 {
            return (all, at);
        }
        for c in &mut all {
            c.drain(..over.min(c.len()));
        }
        self.dropped += over as u64;
        self.said.log(
            &format!(
                "switcher: {}'s writer is over {KEPT_S} s behind: {over} samples of each channel dropped ({} so far)",
                self.who, self.dropped
            ),
            "drops",
        );
        let d = over as i64 * 10_000_000 / i64::from(rate.max(1));
        (all, (at.0 + d, at.1 + d))
    }

    /// The writer couldn't take `sound`, taken at `at`.
    pub(super) fn keep(&mut self, sound: Vec<Vec<f32>>, at: (i64, i64)) {
        if sound.first().is_some_and(|c| !c.is_empty()) {
            self.sound = Some((sound, at));
        }
    }

    /// Samples of each channel dropped so far.
    #[cfg(test)]
    pub(super) fn dropped(&self) -> u64 {
        self.dropped
    }
}
