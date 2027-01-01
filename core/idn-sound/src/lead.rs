//! A card that leads.
//!
//! Where there is no site clock, nothing is gained by fitting a card to the machine's
//! steady clock and converting its sound twice, in and out. The card's own count of
//! frames is the timeline then: frame `n` of the card is sample `n`, and the time of the
//! timeline is the card's time. What the card takes and plays needs no converter. Only
//! what runs on another clock (a second card, sound from another machine) is fitted to
//! it, at its own edge.
//!
//! [`Lead`] sits where the leading card hands its blocks over. [`Led`] is the clock
//! everybody else reads: it turns a moment of the machine's steady clock into the
//! timeline's time, from the fit of the card's count to that clock.

use crate::fit::{Fit, FitSettings};
use crate::time::{Clock, Ns, SampleNo};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// The card's count against the machine's clock, as last fitted: read without a lock.
#[derive(Default)]
struct Line {
    /// Odd while it is being written.
    turn: AtomicU64,
    /// A moment of the machine's clock, in nanoseconds, and the card's count then.
    at: AtomicI64,
    frame: AtomicU64,
    /// Frames in a nanosecond of the machine's clock.
    slope: AtomicU64,
}

/// The leading card's end.
pub struct Lead {
    fit: Fit,
    rate: u32,
    mark: u64,
    /// The card's count of the next frame.
    frames: i64,
    /// Whether the fit has let go of the card's first second.
    begun: bool,
    line: Arc<Line>,
}

/// The timeline's time, led by a card. Cheap to copy; read from any thread.
#[derive(Clone)]
pub struct Led {
    line: Arc<Line>,
    rate: u32,
    mark: u64,
}

impl Lead {
    /// For a card of `rate` frames a second. `mark` names its clock: a word no other
    /// clock has (another one each time the card is opened: its count begins again).
    pub fn new(rate: u32, mark: u64, fit: FitSettings) -> (Self, Led) {
        let line = Arc::new(Line::default());
        let led = Led {
            line: line.clone(),
            rate,
            mark,
        };
        let lead = Self {
            fit: Fit::new(rate, fit),
            rate,
            mark,
            frames: 0,
            begun: false,
            line,
        };
        (lead, led)
    }

    /// The clock the card's numbers belong to.
    pub fn clock(&self) -> Clock {
        Clock::Own(self.mark)
    }

    /// One block of `len` frames from the card. `taken_at` is the moment its last frame
    /// was at the card, as well as is known, on the machine's steady clock. Gives the
    /// number of the block's first sample: the card's count.
    pub fn block(&mut self, len: usize, taken_at: Ns) -> SampleNo {
        if !self.begun && self.frames >= i64::from(self.rate) {
            // A card's first second is not like the rest: the fit lets go of it.
            self.begun = true;
            self.fit.forget();
        }
        let first = self.frames;
        self.frames += len as i64;
        self.fit.note(self.frames, taken_at);
        // The count now and a second on, by the fit: the line others read.
        let second = 1_000_000_000;
        if let (Some(now), Some(then)) = (
            self.fit.frame_at(taken_at),
            self.fit.frame_at(taken_at + second),
        ) {
            let line = &*self.line;
            line.turn.fetch_add(1, Ordering::AcqRel);
            line.at.store(
                taken_at.clamp(0, i128::from(i64::MAX)) as i64,
                Ordering::Relaxed,
            );
            line.frame.store(now.to_bits(), Ordering::Relaxed);
            line.slope
                .store(((then - now) / second as f64).to_bits(), Ordering::Relaxed);
            line.turn.fetch_add(1, Ordering::Release);
        }
        first
    }

    /// The card said it lost frames: its count stands behind the time by what was lost. The
    /// timeline is set by its count anew at the next block, and once more when its calls have
    /// settled ([`Fit::lost_frames`]): left to be found out, it would go on by the old line
    /// for up to a second and then go back.
    pub fn card_fault(&mut self) {
        self.fit.lost_frames();
    }

    /// How much slower than its nominal rate the card runs against the machine's clock,
    /// in parts in a million.
    pub fn drift_ppm(&self) -> f64 {
        self.fit.ppm()
    }
}

impl Led {
    /// The clock: the leading card's.
    pub fn clock(&self) -> Clock {
        Clock::Own(self.mark)
    }

    /// The timeline's time at the moment `machine` of the machine's steady clock, in
    /// nanoseconds. `None` until the card has handed over its first block.
    pub fn at(&self, machine: Ns) -> Option<Ns> {
        let line = &*self.line;
        loop {
            let turn = line.turn.load(Ordering::Acquire);
            if turn == 0 {
                return None;
            }
            let at = line.at.load(Ordering::Relaxed);
            let frame = f64::from_bits(line.frame.load(Ordering::Relaxed));
            let slope = f64::from_bits(line.slope.load(Ordering::Relaxed));
            if turn.is_multiple_of(2) && line.turn.load(Ordering::Acquire) == turn {
                let frames = frame + (machine - i128::from(at)) as f64 * slope;
                return Some((frames * 1e9 / f64::from(self.rate.max(1))).round() as Ns);
            }
            std::hint::spin_loop();
        }
    }
}
