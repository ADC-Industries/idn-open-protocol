//! The timings and limits a Voice server sends in `hello`'s `link` (idn-voice.md §V.13,
//! §V.14): each one's name, default and range, in one place for the server (which checks
//! its site settings against them) and the handset library (which uses the defaults until
//! the first `hello` and keeps what a server sends within the ranges).

/// One setting: its name in `hello.link` and the site settings, its default and range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub name: &'static str,
    pub default: u32,
    pub min: u32,
    pub max: u32,
}

impl Setting {
    /// `v` within the range.
    pub fn clamp(&self, v: u64) -> u64 {
        v.clamp(self.min as u64, self.max as u64)
    }
}

/// The jitter buffer clients start with, ms.
pub const JITTER_START_MS: Setting = Setting {
    name: "jitter_start_ms",
    default: 200,
    min: 20,
    max: 5_000,
};
/// The jitter buffer at most, ms (the server also keeps it at least the start).
pub const JITTER_MAX_MS: Setting = Setting {
    name: "jitter_max_ms",
    default: 2_000,
    min: 20,
    max: 20_000,
};
/// How long QUIC may take to connect before the WebSocket is used, ms.
pub const LINK_CONNECT_MS: Setting = Setting {
    name: "link_connect_ms",
    default: 3_000,
    min: 500,
    max: 30_000,
};
/// On the WebSocket, how often QUIC is tried again, seconds.
pub const LINK_RETRY_S: Setting = Setting {
    name: "link_retry_s",
    default: 60,
    min: 5,
    max: 3_600,
};
/// QUIC keep-alive, ms (the server also keeps it below the idle timeout).
pub const LINK_KEEPALIVE_MS: Setting = Setting {
    name: "link_keepalive_ms",
    default: 5_000,
    min: 1_000,
    max: 60_000,
};
/// A connection with nothing heard this long is dead, seconds.
pub const IDLE_TIMEOUT_S: Setting = Setting {
    name: "idle_timeout_s",
    default: 30,
    min: 20,
    max: 600,
};
/// Clients ping this often, seconds (the server also keeps it at most half the idle
/// timeout).
pub const PING_S: Setting = Setting {
    name: "ping_s",
    default: 10,
    min: 2,
    max: 300,
};
/// An app-data payload at most, bytes.
pub const DATA_MAX_BYTES: Setting = Setting {
    name: "data_max_bytes",
    default: 16_384,
    min: 1_024,
    max: 32_768,
};
/// The longest app-data message that goes whole on a WebSocket, bytes; a longer one goes in
/// pieces of this length.
pub const DATA_PIECE_BYTES: Setting = Setting {
    name: "data_piece_bytes",
    default: 4_096,
    min: 1_024,
    max: 16_384,
};

/// All of them.
pub const ALL: [Setting; 9] = [
    PING_S,
    IDLE_TIMEOUT_S,
    LINK_CONNECT_MS,
    LINK_RETRY_S,
    LINK_KEEPALIVE_MS,
    JITTER_START_MS,
    JITTER_MAX_MS,
    DATA_MAX_BYTES,
    DATA_PIECE_BYTES,
];
