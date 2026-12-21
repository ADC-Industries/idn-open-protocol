//! Sound processing the IDN programs share, beside the protocol library: noise
//! suppression ([`denoise`]) for the mixer's channels and the switcher's stream sound
//! (it lived in the sound-card crate, `idn-audio`, which the switcher took for it alone);
//! and what the desk's recordings and exports share with IDN Voice's recordings: waveform
//! pairs ([`peaks`]), loudness ([`loudness`]) and finishing sound into a file
//! ([`finish`]: the gain to a loudness target, a limiter, chapters).

#[cfg(feature = "denoise")]
pub mod denoise;
pub mod finish;
pub mod loudness;
pub mod peaks;
