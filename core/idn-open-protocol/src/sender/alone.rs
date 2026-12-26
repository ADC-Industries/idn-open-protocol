//! Real-time priority for a sending thread that carries sound alone. The same threads
//! encode pictures where the output has them, and encoding at real-time priority would
//! hold up the threads that feed it: what a thread carries is only seen as it runs.

use std::time::{Duration, Instant};

/// How long a thread carries sound without a picture before it asks.
const ALONE_FOR: Duration = Duration::from_secs(1);

/// What a sending thread has carried so far. [`frame`](Self::frame) is told of each frame
/// on the thread itself, before its work.
pub(super) struct SoundAlone {
    state: State,
    pause: idn_common::pause::Pause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// No frame yet.
    New,
    /// Sound only, since then.
    Since(Instant),
    /// Sound only, and asked; whether it was given.
    Asked(bool),
    /// It carried a picture: at normal priority for good.
    Pictures,
}

/// What to do for a frame.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Nothing,
    Ask,
    BackToNormal,
}

impl State {
    /// After a frame at `now`, with a `picture` to work on or not.
    fn step(&mut self, picture: bool, now: Instant) -> Step {
        if picture {
            let was = std::mem::replace(self, State::Pictures);
            return match was {
                State::Asked(true) => Step::BackToNormal,
                _ => Step::Nothing,
            };
        }
        match *self {
            State::New => *self = State::Since(now),
            State::Since(t) if now.saturating_duration_since(t) >= ALONE_FOR => return Step::Ask,
            _ => {}
        }
        Step::Nothing
    }
}

impl SoundAlone {
    pub(super) fn new() -> SoundAlone {
        SoundAlone {
            state: State::New,
            pause: idn_common::pause::Pause::new(),
        }
    }

    /// A frame comes, with a `picture` for this thread to work on or not: real-time once
    /// it has carried sound alone for a second (asked once, the way that never waits),
    /// normal again before its first picture.
    pub(super) fn frame(&mut self, picture: bool) {
        match self.state.step(picture, Instant::now()) {
            Step::Nothing => {}
            Step::Ask => {
                self.state = State::Asked(idn_common::rt::audio_this_thread_quick());
            }
            Step::BackToNormal => {
                idn_common::rt::normal_this_thread();
            }
        }
        if self.state == State::Asked(true) {
            self.pause.turn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asked for after a second of sound alone, once.
    #[test]
    fn sound_alone_asks_after_a_second() {
        let t = Instant::now();
        let mut s = State::New;
        assert_eq!(s.step(false, t), Step::Nothing);
        assert_eq!(s.step(false, t + Duration::from_millis(900)), Step::Nothing);
        assert_eq!(s.step(false, t + ALONE_FOR), Step::Ask);
        for got in [true, false] {
            let mut s = State::Asked(got);
            assert_eq!(s.step(false, t + 2 * ALONE_FOR), Step::Nothing);
            assert_eq!(s, State::Asked(got));
        }
    }

    /// A thread that carried a picture never asks, and one that was given real-time
    /// priority goes back.
    #[test]
    fn a_picture_puts_it_back_for_good() {
        let t = Instant::now();
        let mut s = State::Asked(true);
        assert_eq!(s.step(true, t), Step::BackToNormal);
        assert_eq!(s.step(true, t), Step::Nothing);
        assert_eq!(s.step(false, t + 9 * ALONE_FOR), Step::Nothing);
        assert_eq!(s, State::Pictures);
        let mut s = State::Since(t);
        assert_eq!(s.step(true, t), Step::Nothing);
        assert_eq!(s.step(false, t + 9 * ALONE_FOR), Step::Nothing);
        let mut s = State::Asked(false);
        assert_eq!(s.step(true, t), Step::Nothing);
    }
}
