//! IDN Voice's server, for the two programs that run it:
//!
//! - in a Site Manager (`voice: true`), which starts it with [`start`] and keeps it with
//!   [`Kept`], its users and audit asked in the same process;
//! - as a program of its own ([`run`], the program `idn-voice-server`), beside a Site Manager
//!   started with `voice: "elsewhere"`: talks, calls and the phones connected go on while that
//!   Site Manager restarts.
//!
//! In a program of its own Voice asks the site through [`Remote`], over the few calls of
//! [`wire`] on this machine: it answers Voice from what the Site Manager last said (kept on
//! disk too), and hands over the audit records and publications that wait ([`queue`]). The
//! other way round the Site Manager passes on what comes under its own `/voice` ([`pass`]) and
//! asks what its program would ask of a Voice in its process ([`asks`]). The data folder is the
//! same either way (`voice/` in the Site Manager's): nothing to convert.

pub mod asks;
mod back;
mod data;
pub mod health;
pub mod here;
pub mod keep;
pub mod one;
pub mod pass;
pub mod ports;
pub mod queue;
pub mod remote;
pub mod server;
pub mod start;
pub mod token;
pub mod transcripts;
pub mod wire;

pub use here::Here;
pub use keep::{By, Kept, Off, Runs, Told};
pub use one::runs_on;
pub use remote::{Remote, SiteSettings};
pub use server::{Config, Server, run};
pub use start::{Hooks, Running, Start, start};
pub use transcripts::VoiceTranscripts;

use idn_common::code::{Code, Refusal};
use std::sync::Arc;

/// The event of a part of Voice that doesn't run (`part`: `start`, `https`, `link`), and with
/// `over` that it does again.
pub const FAILED: &str = "voice_failed";

/// Where Voice's log lines go.
pub type Say = Arc<dyn Fn(&str) + Send + Sync>;

/// Where what happens to Voice is told ([`FAILED`]): how bad (`error`, `ok`), the text, the
/// fields.
pub type Events = Arc<dyn Fn(&str, &str, serde_json::Value) + Send + Sync>;

/// Why nothing can be asked of a Voice that isn't there.
pub fn not_running() -> Refusal {
    Code::NotRunning.why("IDN Voice isn't running here")
}
