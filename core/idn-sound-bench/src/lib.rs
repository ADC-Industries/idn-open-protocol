//! A bench for sound paths.
//!
//! Four things, each usable alone:
//!
//! - **Pretend time** ([`sim`]): a run in which nothing sleeps. Everything that would
//!   happen at a time (a card's callback, a packet's arrival) is an event in one queue,
//!   run in order on one thread. An hour of sound takes seconds and the same seed gives
//!   the same run, sample for sample.
//! - **Simulated equipment** ([`card`], [`net`]): sound cards whose callbacks come
//!   unevenly and whose clocks are a few parts in a million off, and networks that delay,
//!   jitter, lose and reorder.
//! - **Measurements** ([`signal`], [`measure`]): test sounds, and what a path did to
//!   them: its delay to the sample, how two sources line up, the largest step at a
//!   switch, and a converter's distortion, ripple and images.
//! - **Blocks in real time** ([`blocks`]): what each block of a running thread took
//!   against its time, and how much of that the system didn't run the thread.
//!
//! The measurements take plain sample buffers, so they serve a run in pretend time, a
//! run in real time and a recording from real cards alike.

pub mod blocks;
pub mod card;
pub mod measure;
pub mod net;
pub mod rng;
pub mod signal;
pub mod sim;
