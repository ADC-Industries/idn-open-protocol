//! IDN Voice's client library (spec/extensions/idn-voice.md §V.13, §V.14; the protocol in
//! docs/VOICE-CLIENT.md): what a handset app links to be a Voice client without writing
//! the protocol again. Built for a fleet app on Android, on the Inrico B01 (trucks that
//! change networks all day), through its C ABI ([`ffi`], `include/idn_voice_client.h`)
//! and JNI; the Rust API is [`Client`]. The phone IEM library (media/idn-iem) builds its
//! talkback on it.
//!
//! - **Transports**: QUIC on IDN's link (ALPN `idn-voice/1`, connection migration, the
//!   server's link certificate pinned) first; the WebSocket over TLS when QUIC doesn't
//!   connect in `link_connect_ms`; QUIC tried again every `link_retry_s` while on the
//!   WebSocket, moving over when it connects. A connection that ends is resumed (the
//!   newest token and `have`); every timing comes from `hello`'s `link` block.
//! - **Who it is**: the credential is a handset's (`idnv1.…`), a program's API key, or a
//!   Site Manager site token for Voice (`idn1.…`, audience engine `app:voice`, from the
//!   Site Manager's `POST /api/v1/token`): the session is then that site user's.
//! - **Sound**: the app pushes its microphone's PCM ([`Client::push_mic_i16`]) and pulls
//!   the speaker's ([`Client::pull_speaker_i16`]); the library cuts frames of the talk's
//!   length (its channel's `frame_ms` in the channel list, else `hello`'s: 20 ms, or 10 ms
//!   where the mode is `low` or `datagram`; `talking` confirms it), codes Opus (mono, 24 kbit/s, in-band FEC) and sends only while talking;
//!   it plays each talker at a delay of its own (within each channel's jitter settings),
//!   decodes packets of any length (each by its own duration), conceals losses and mixes, at
//!   48 kHz mono. The microphone may come at any rate: one Opus doesn't code (44.1 kHz) is
//!   converted to 48 kHz first. The sound itself (Opus, a talker's receiving and playing, on
//!   IDN's sound engine) is idn-voice-audio's, shared with the Voice programs and idn-iem.
//!   Packets are decoded as they come, on the library's threads, what is missing is made up
//!   at its playing time, and the pull only plays.
//! - **Latency** ([`Latency`]: each channel's `latency` in the channel list, else the
//!   site's, `hello`'s): `standard` and `low` send sound on
//!   the reliable stream (QUIC) or the WebSocket, held through a dead zone and sent again
//!   after a silent drop. `datagram` sends it as QUIC datagrams on the link, numbered by
//!   talk start and packet (a talk's first packets, until the server confirms its start,
//!   and one too big for the path go on the stream), with no hold and no resend: a packet
//!   that can't go now, or made while the QUIC link is down, is dropped, counted; while
//!   on the WebSocket the reliable way is used (held through a dead zone).
//! - **App data** ([`Client::request_data`], [`Event::Data`]): small texts between the app and
//!   the site's program, on a QUIC stream of their own or in pieces on the WebSocket, so
//!   sound and commands go first. At most once: nothing is held or sent again.
//! - **Threads**: a small tokio runtime of its own (two worker threads); events come on
//!   them. See the README.
//!
//! # A talk-only app (talkback)
//!
//! An app that only talks into a channel (a phone's talkback to the desk) needs four
//! steps, all here:
//!
//! 1. **Configure** from the Site Manager's `GET /api/v1/voice` answer and a site token
//!    for Voice: [`Config::from_voice_info`] (or the same fields in [`Config::from_json`]).
//!    Set [`Config::listen`] to false: nothing is decoded or kept of what others say.
//! 2. **Connect**: [`Client::connect`]; [`Event::Hello`] says the session is up, and
//!    [`Client::channel_id`] finds a channel's id by its name once it has come.
//! 3. **Join**: [`Client::join`] (the server answers [`Event::Joined`], with `may_talk`).
//! 4. **Talk**: [`Client::talk_start`] with the channel, then feed the microphone as it
//!    comes ([`Client::push_mic_f32`] or `_i16`, mono at its own rate), then
//!    [`Client::talk_stop`]. [`Event::Talk`] says when the server started or ended it
//!    (refused: `on` false with the reason); [`Client::stats`] says whether it is
//!    connected and talking.
//!
//! ```no_run
//! use idn_voice_client::{Client, Config, Event};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let info = r#"{"https": "https://192.168.1.5:29203", "cert_sha256": "3F1A…",
//!                "link": {"port": 29203, "addrs": ["192.168.1.5:29203"],
//!                         "cert_sha256": "3F1A…"}}"#;
//! let mut cfg = Config::from_voice_info(info, "idn1.…")?;
//! cfg.listen = false;
//! let client = Client::connect(cfg, |e| {
//!     if let Event::Talk { on: false, why: Some(why) } = e {
//!         eprintln!("talk ended: {why}");
//!     }
//! })?;
//! // Once `Event::Hello` came:
//! if let Some(ch) = client.channel_id("Desk talkback") {
//!     client.join(ch, None);
//!     client.talk_start(ch);
//!     client.push_mic_f32(&[0.0; 480], 48_000)?;
//!     client.talk_stop();
//! }
//! client.close();
//! # Ok(()) }
//! ```

mod client;
mod config;
mod conn;
mod data;
mod event;
pub mod ffi;
mod framing;
mod mic;
mod outbox;
#[cfg(test)]
mod rules;
mod session;
mod speaker;
mod tls;
mod uplink;

pub use client::{Client, Stats, Target};
pub use config::{Config, Latency, ResumeState, TransportChoice, parse_fingerprint};
pub use data::{DataAnswer, Payload};
pub use event::{Event, Talker, Transport};
pub use framing::{AudioFrame, MAX_FRAME, MAX_FROM_SERVER, MAX_PACKET};
/// Why a request of app data failed ([`Client::request_data`]): its code, and the text a
/// person reads.
pub use idn_common::code::{Code, Refusal};

/// The speaker's sample rate (Opus's): 48 kHz.
pub const SPEAKER_RATE: u32 = 48_000;
/// The frame lengths a site or a channel may ask the microphone for (`frame_ms`), ms; the
/// first is the standard one.
pub const FRAME_MS_CHOICES: [u32; 2] = [20, 10];
/// The microphone rates coded as they are (the Opus encoder's own); any other (a 44.1 kHz
/// phone) is converted to 48 kHz first.
pub const MIC_RATES: [u32; 5] = idn_voice_audio::opus::ENCODER_RATES;

/// A lock a panicked holder left is still taken.
pub(crate) use idn_common::sync::LockOk;
