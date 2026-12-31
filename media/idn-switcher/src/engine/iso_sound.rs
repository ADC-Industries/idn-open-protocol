//! What waits for the worker of an input's own recording ([`super::Switcher::tap_input`]): its
//! pictures, and its sound beside them, which comes on its own and in smaller pieces.

/// The pictures that may wait there, and the stretches of sound beside them.
pub(super) const ISO_PICTURES: usize = 8;
pub(super) const ISO_SOUNDS: usize = 24;

/// The stretches of sound kept from before a recording's first picture.
pub(super) const ISO_EARLY: usize = 50;

/// The moment sound ends, as it is stamped (100 ns).
pub(super) fn sound_ends(f: &idn_open_protocol::api::TappedFrame) -> i64 {
    let n = f.audio.first().map_or(0, |c| c.len()) as i64;
    f.timestamp + n * 10_000_000 / i64::from(f.sample_rate.max(1))
}
