//! IDN Voice's sound, one copy for every program that plays or codes it
//! (spec/extensions/idn-voice.md §V.8, §V.13.5; docs/VOICE-CLIENT.md §7): the handset
//! library (idn-voice-client), the phone IEM library (idn-iem) and the Voice programs in
//! idn-ffmpeg (`voice-feed`, `voice-out`).
//!
//! - [`opus`]: Opus encoders and decoders as each user configures them, and an Opus
//!   packet's own length ([`opus::packet_samples`]).
//! - [`jitter`]: one talker's sequence jitter buffer; how it treats a gap is its
//!   [`jitter::Policy`] (a handset's reliable link jumps it, a live desk input conceals it).
//! - [`talker`]: one talker played: its jitter buffer, its decoder, catching up when more
//!   waits than its target, fades; mono or stereo out.
//! - [`limit`]: talkers summed held under full scale (a smoothed limiter, a soft clip).
//! - [`frame`]: the sound frame's 13-byte header from the server, and the client's.
//! - [`hello`]: the timing settings in `hello`'s `link` block; [`have`]: a resume's
//!   `have` text; [`reason`]: the `bye` and `talking` off reasons clients act on (the
//!   server's and the handset library's one copy).
//! - [`resample`]: a small streaming sample-rate converter (a 44.1 kHz microphone to
//!   48 kHz, a mix to a sound card's rate).
//! - [`ogg`]: whole Ogg Opus streams made at once and read back, each with its own
//!   pre-skip and exact end (a media library's recording played in a browser, a segment
//!   at a time).
//!
//! It depends on nothing but libopus (opusic-c), so it builds for Android and iOS; with
//! the default feature `opus` off, `opus` and `talker` are left out and nothing of C is
//! built (the Site Manager's Voice, which needs only the frame's header).

pub mod frame;
pub mod have;
pub mod hello;
pub mod jitter;
pub mod limit;
#[cfg(feature = "link")]
pub mod link;
pub mod ogg;
#[cfg(feature = "opus")]
pub mod opus;
pub mod reason;
pub mod resample;
#[cfg(feature = "opus")]
pub mod talker;

pub use frame::AudioFrame;
pub use jitter::{Gap, Jitter, Policy, Pop};
pub use limit::{Limiter, soft_clip};
#[cfg(feature = "opus")]
pub use opus::{App, Decoder, Encoder, EncoderConfig, StreamEncoder, packet_samples};
pub use resample::Resampler;
#[cfg(feature = "opus")]
pub use talker::{Talker, TalkerPolicy};

/// Opus's rate, and every Voice stream's: 48 kHz.
pub const RATE: u32 = 48_000;
/// Samples in a millisecond at [`RATE`].
pub const SAMPLES_PER_MS: u32 = RATE / 1000;

/// Milliseconds as frames of `unit` samples at 48 kHz, rounded up (at least one).
pub fn frames(ms: u32, unit: u32) -> u32 {
    ms.saturating_mul(SAMPLES_PER_MS)
        .div_ceil(unit.max(1))
        .max(1)
}
