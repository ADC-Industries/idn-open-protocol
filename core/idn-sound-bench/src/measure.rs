//! What a path did to a test sound: delay, line-up, steps, converter quality.
//!
//! Every measurement takes plain buffers of one channel. Where a rate is asked for, it
//! is the rate of the buffer beside it, in samples a second.
//!
//! No measurement panics on an empty, short or silent buffer. It gives `None` or an
//! empty list instead, and its text says when.

pub mod delay;
pub mod fft;
pub mod level;
pub mod spectrum;
pub mod steps;
