//! What the running desk shows of itself to threads that don't run it.
//!
//! Whoever runs the desk's blocks fills a [`Seen`] between two of them; the others read
//! that copy and never take the desk for it. Filling takes no memory once the lists have
//! their room ([`Seen::with_room`]).

use super::*;

/// The desk as last looked at by the thread that runs it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seen {
    /// Whether each channel is in use ([`Desk::active`]).
    pub active: Vec<bool>,
    /// Whether each channel plays its backup input ([`Desk::uses_b`]).
    pub on_b: Vec<bool>,
    /// Whether each strip learns its room: the channels, then the bus strips
    /// ([`Desk::learning`]).
    pub learning: Vec<bool>,
    /// The insert chains asleep ([`Desk::sleeping`]).
    pub sleeping: Vec<u32>,
    /// How late each output is for the desk's own processing, samples
    /// ([`Desk::outputs_late`]).
    pub outputs_late: Vec<usize>,
    /// How much of that is the last stage's, alike for all ([`Desk::last_delay`]).
    pub last_delay: usize,
    /// The banks at rest ([`Desk::resting_banks`]).
    pub resting_banks: usize,
    /// [`Desk::inputs_silent`] and [`Desk::outputs_silent`].
    pub inputs_silent: bool,
    pub outputs_silent: bool,
    /// The number of the next block's first sample ([`Desk::next_sample`]): a change that is
    /// to begin at a sample names one later than this.
    pub next_sample: i64,
    /// The latency test, where it stands ([`Desk::round_trip`]).
    pub round_trip: RoundTrip,
}

impl Seen {
    /// Empty, with room for a desk of `channels` channels and `outputs` outputs: filled
    /// without taking memory.
    pub fn with_room(channels: usize, outputs: usize) -> Self {
        Self {
            active: Vec::with_capacity(channels),
            on_b: Vec::with_capacity(channels),
            learning: Vec::with_capacity(channels + BUS_STRIPS),
            // (A chain a strip.)
            sleeping: Vec::with_capacity(channels + BUS_STRIPS),
            outputs_late: Vec::with_capacity(outputs),
            ..Self::default()
        }
    }

    /// Whether channel `i` (from 0) is in use.
    pub fn active(&self, i: usize) -> bool {
        self.active.get(i).copied().unwrap_or(false)
    }

    /// Whether channel `i` (from 0) plays its backup input.
    pub fn uses_b(&self, i: usize) -> bool {
        self.on_b.get(i).copied().unwrap_or(false)
    }
}

impl Desk {
    /// The desk as it is now, into `seen`.
    pub fn seen_into(&self, seen: &mut Seen) {
        let n = self.settings.channels.len();
        self.active_into(&mut seen.active);
        seen.on_b.clear();
        seen.on_b.extend((0..n).map(|i| self.uses_b(i)));
        self.learning_into(&mut seen.learning);
        self.sleeping_into(&mut seen.sleeping);
        self.outputs_late(&mut seen.outputs_late);
        seen.last_delay = self.last_delay();
        seen.resting_banks = self.resting_banks();
        seen.inputs_silent = self.inputs_silent();
        seen.outputs_silent = self.outputs_silent();
        seen.next_sample = self.next_sample();
        seen.round_trip = self.round_trip;
    }
}
