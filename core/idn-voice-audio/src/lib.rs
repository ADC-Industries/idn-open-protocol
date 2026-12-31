//! IDN Voice's sound, one copy for every program that plays or codes it
//! (spec/extensions/idn-voice.md §V.8, §V.13.5; docs/VOICE-CLIENT.md §7): the handset
//! library (idn-voice-client), the phone IEM library (idn-iem) and the Voice programs in
//! idn-ffmpeg (`voice-feed`, `voice-out`).
//!
//! - [`opus`]: Opus encoders and decoders as each user configures them.
//! - [`jitter`]: a talker's packets counted (their numbers, what became of them) and how long
//!   its gaps, pauses and backlogs may be.
//! - [`timed`]: one talker received and played, on the sound engine's parts: its timed ring,
//!   its one decision for the delay, its converter and its last stage; what is missing made
//!   up, what waits caught up on; mono or stereo out.
//! - [`limit`]: talkers summed held under full scale (a soft clip).
//! - [`frame`]: the sound frame's 13-byte header from the server, and the client's.
//! - [`data`]: app data's rules: a topic's form, a long message's pieces.
//! - [`hello`]: the timings and limits in `hello`'s `link` block; [`have`]: a resume's
//!   `have` text; [`reason`]: the `bye` and `talking` off reasons clients act on (the
//!   server's and the handset library's one copy).
//! - `message` (the feature of that name): the server's JSON messages and the commands of the
//!   Voice programs, as types; `feed` (the same): those programs' connection.
//! - [`ogg`]: Ogg Opus streams written page by page (Voice's recordings and exports) or
//!   made at once with an exact end (a media library's recording played in a browser, a
//!   segment at a time), and read back; an Opus packet's own length
//!   ([`ogg::packet_samples`]).
//! - `transcribe` (feature `transcribe`): transcripts of recorded sound made on request:
//!   what the askers and a host's transcriber share, and an asker's queue of jobs.
//!
//! With the features the phones use it depends on nothing but libopus (opusic-c), so it builds for Android and iOS; with
//! the default feature `opus` off, `opus` and `timed` are left out and nothing of C is
//! built (the Site Manager's Voice, which needs only the frame's header).

pub mod data;
#[cfg(feature = "feed")]
pub mod feed;
pub mod frame;
pub mod have;
pub mod hello;
pub mod jitter;
pub mod limit;
#[cfg(feature = "link")]
pub mod link;
#[cfg(feature = "message")]
pub mod message;
pub mod ogg;
#[cfg(feature = "opus")]
pub mod opus;
pub mod reason;
#[cfg(feature = "opus")]
pub mod timed;
#[cfg(feature = "transcribe")]
pub mod transcribe;

pub use frame::AudioFrame;
pub use limit::soft_clip;
pub use ogg::packet_samples;
#[cfg(feature = "opus")]
pub use opus::{App, Decoder, Encoder, EncoderConfig, StreamEncoder};

/// Opus's rate, and every Voice stream's: 48 kHz.
pub const RATE: u32 = 48_000;
/// Samples in a millisecond at [`RATE`].
pub const SAMPLES_PER_MS: u32 = RATE / 1000;
