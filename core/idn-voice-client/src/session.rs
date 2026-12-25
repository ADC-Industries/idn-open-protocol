//! The session's life on the library's runtime: connect (QUIC first, then the
//! WebSocket), read and answer, ping, notice a dead link, connect again with the newest
//! resume token and `have`, and while on the WebSocket try QUIC again every
//! `link_retry_s` (idn-nat's `upgrade` policy, with a fixed wait), moving the session over
//! when it connects. Every timing comes from
//! `hello`'s `link` block (the configuration's until the first `hello`); the latency mode
//! and the microphone's frame length from each channel's (its list entry's `latency` and
//! `frame_ms`), else the site's (`hello`'s and a `settings` message's), and a talk's
//! `talking`.
//!
//! - `state`: what the session knows (the link's timings, the channels, the talk held)
//!   and what the app's calls and the session task share.
//! - `handle`: each message from the server.
//! - `data`: app data: the requests waiting for their answers, and the pushes.
//! - `connect`: connecting (overlapped tries), the back-off, the session's retry loop.
//! - `drive`: one connection's life: reading, sending, pings, moves to QUIC.

mod connect;
mod data;
mod drive;
mod handle;
mod state;

pub(crate) use connect::run;
pub(crate) use state::{Shared, in_callback};

/// A connection that lived this long resets the back-off; a shorter one counts as a
/// failed try (a server that takes connections and drops them isn't hammered).
const LIVED: std::time::Duration = std::time::Duration::from_secs(5);
