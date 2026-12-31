//! Sound cards for the IDN Open Protocol: a sound card's input as a source (an IDN
//! output with audio), and a source's sound on a sound card's output (from an IDN
//! input). WASAPI on Windows, CoreAudio on macOS, ALSA on Linux, through `cpal`; JACK
//! and ASIO behind the `jack` / `asio` features. AES67 streams, both ways: [`aes67`].
//! Dante works through Dante Virtual Soundcard, which is a sound card to the system, or
//! through IDN's own network audio device (`idn-aoip`, run by the IDN Node).
//!
//! Sound cards keep their own clocks, tens of parts per million off the machine's and
//! each other's. What a card takes is numbered on the site's sample timeline
//! ([`Capture::start_timed`]) and what a card plays is played by its numbers
//! ([`Playback::receiver`]), each card's clock fitted to the timeline once, at its own end
//! ([`timed`]). A capture that is not a sound card's (one program's sound, what a computer
//! plays) is corrected with a slow servo on a windowed-sinc resampler
//! ([`CaptureStats::correction_ppm`]), so its timecodes stay true to the clock.
//!
//! ```no_run
//! use idn_open_protocol::api::{
//!     AudioOptions, Output, OutputConfig, Publisher, PublisherConfig,
//! };
//! use idn_audio::{Capture, CaptureConfig};
//! use std::sync::Arc;
//!
//! let p = Publisher::new(PublisherConfig::default()).unwrap();
//! let out = Arc::new(Output::new(&p, OutputConfig::new("Mixer")).unwrap());
//! let o = out.clone();
//! let capture = Capture::start(&CaptureConfig::default(), move |block, timecode, age| {
//!     // The capture's own block: taken to be sent (its channels made anew for the next).
//!     let opts = AudioOptions {
//!         timecode: Some(timecode),
//!         timestamp: Some(idn_open_protocol::api::timestamp_ago(age)),
//!         ..AudioOptions::default()
//!     };
//!     let _ = o.send_audio(std::mem::take(block), opts);
//! })
//! .unwrap();
//! ```
//!
//! All that opens sound cards is behind the `cards` feature, on by default. Without it
//! there are the sound engine's ends alone ([`timed`], [`timed_recv`], [`timed_pull`]),
//! for a program that has an output of its own, and Android's ([`aaudio`]).

#[cfg(any(target_os = "android", test))]
pub mod aaudio;
#[cfg(feature = "cards")]
pub mod aes67;
#[cfg(all(windows, feature = "cards"))]
mod app;
#[cfg(all(target_os = "linux", feature = "cards"))]
pub mod app_linux;
#[cfg(all(any(windows, target_os = "linux"), feature = "asio"))]
mod asio_host;
#[cfg(feature = "cards")]
mod asio_samples;
#[cfg(feature = "cards")]
mod capture;
pub mod card_margin;
#[cfg(feature = "cards")]
mod card_side;
pub mod channels;
/// Noise suppression, now shared from [`idn_dsp`].
pub use idn_dsp::denoise;
#[cfg(feature = "cards")]
mod devices;
#[cfg(feature = "cards")]
mod health;
#[cfg(feature = "cards")]
mod held;
#[cfg(feature = "cards")]
pub mod identify;
pub mod kept_delays;
pub mod places;
#[cfg(feature = "cards")]
mod playback;
#[cfg(feature = "cards")]
pub mod program;
#[cfg(feature = "cards")]
pub mod reopen;
#[cfg(feature = "cards")]
mod said;
// (Without cards nobody leads and nobody tells of a fault from inside.)
#[cfg_attr(not(feature = "cards"), allow(dead_code))]
pub mod timed;
#[cfg(feature = "cards")]
pub mod timed_desk;
pub mod timed_pull;
pub mod timed_recv;
#[cfg(all(target_os = "linux", feature = "cards"))]
pub mod virtual_dev;
#[cfg(all(windows, feature = "cards"))]
mod wasapi_low;

#[cfg(feature = "cards")]
pub use capture::{Capture, CaptureConfig, CaptureStats};
#[cfg(feature = "cards")]
pub use devices::*;
#[cfg(feature = "cards")]
pub use health::{
    DeviceProbe, DeviceProblem, DeviceState, DeviceStatus, Direction, ERROR_RECENT, LOST_AFTER,
    probe_device,
};
#[cfg(feature = "cards")]
pub use playback::{Playback, PlaybackConfig, PlaybackStats};
