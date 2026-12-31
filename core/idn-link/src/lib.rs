//! IDN's machine link (spec/extensions/idn-link.md): a machine's outbound
//! link to its Site Manager over QUIC or a WebSocket, the token join, and the outbox. The
//! IDN Node and the IDN Site Manager both use it.
//!
//! - [`tls`]: TLS 1.3 with site certificates, the link's ALPNs (`idn-machine/1`,
//!   `idn-machine-join/1`).
//! - [`transport`]: the two transports, QUIC and a WebSocket carrying IDN's own TLS with
//!   yamux streams inside it, the same above this module.
//! - [`punch`]: moving a WebSocket link to QUIC (idn-link.md §L.4.4), the offer and the timings.
//! - [`busy`]: a door with no room now, tried again soon and not counted as QUIC failing.
//! - [`bandwidth`]: a link's rates, loss and the on-demand link test (idn-link.md §L.4.9).
//! - [`token`]: enrolment tokens (idn-site-manager.md §SM.4.4), `IDNJ1-…`.
//! - [`wire`]: the items and answers that cross the link (idn-link.md §L.6).
//! - [`store`]: store and forward on disk (idn-link.md §L.6.3), the outbox and the claims.
//! - [`files`]: large files over the link (idn-link.md §L.9.2), the folder and the fetch.
//! - [`stream`]: live streams to a service (idn-link.md §L.9.3), the cap and the idle end.
//! - [`config`]: the Node's module settings (idn-node.md §N.45, §N.47), the types the
//!   Node runs and the Site Manager pushes.
//! - [`Value`]: a named value sent up the link (idn-link.md §L.6.2).

#![deny(missing_docs)]

pub mod bandwidth;
mod blocking;
pub mod busy;
pub mod config;
pub mod direct;
pub mod files;
pub mod http;
pub mod machine;
pub mod punch;
pub mod store;
pub mod stream;
pub mod tls;
pub mod token;
pub mod transport;
pub mod wire;

/// The MQTT bridge's item over the link (idn-site-manager.md §SM.6.4).
pub mod mqtt {
    /// The type of a message carrying MQTT messages between a machine's local endpoint
    /// and the site's broker, both ways (`idn_mqtt::bridge_encode`'s bytes).
    pub const KIND: &str = "idn.mqtt";
}

/// A machine's alerts over the link (idn-site-manager.md §SM.7.1), for a machine with no
/// trust connection to its site.
pub mod alert {
    /// A machine's request (op [`OP_LINK`](crate::wire::OP_LINK)): one alert, its payload the
    /// `<idn_node_alert …>` of the trust connection. Answered
    /// [`ST_OK`](crate::wire::ST_OK) once it is taken (one taken before too),
    /// [`ST_LATER`](crate::wire::ST_LATER) over the machine's rate of notices.
    pub const KIND: &str = "idn.link.alert";
}

/// A machine's crash reports over the link (idn-node.md §N.16), for a machine with no
/// trust connection to its site.
pub mod crash {
    /// A machine's request (op [`OP_LINK`](crate::wire::OP_LINK)): one crash report, its
    /// payload the `<idn_node_crash …>` of the trust connection (1 MiB at most). Answered
    /// [`ST_OK`](crate::wire::ST_OK) once it is kept (one kept before too),
    /// [`ST_LATER`](crate::wire::ST_LATER) over the machine's rate of notices.
    pub const KIND: &str = "idn.link.crash";
}

/// Updates over the link (idn-site-manager.md §SM.9.3).
pub mod update {
    /// The command offering a machine a release (JSON `{"manifest", "signature",
    /// "when"}`), held a day and claimed once.
    pub const OFFER: &str = "idn.update.offer";
    /// A machine's request for a piece of its platform's package (JSON `{"product",
    /// "version", "platform", "offset", "len"}`), answered by the Site Manager itself.
    pub const PIECE: &str = "idn.update.piece";
    /// The bytes of a package a machine asks for at a time, and the most the Site Manager
    /// answers a [`PIECE`] with.
    pub const PIECE_BYTES: usize = 1 << 20;
    /// The command asking a machine for the rollback (JSON `{}`).
    pub const ROLLBACK: &str = "idn.update.rollback";
}

/// A named value sent up the link (idn-link.md §L.6.2): a point's reading, a status, a health fact.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Value {
    /// The value's name (`silo/3/level`, `health/cpu/percent`).
    pub name: String,
    /// The value itself.
    pub value: serde_json::Value,
    /// Milliseconds since 1970 when read; 0: now.
    #[serde(default)]
    pub time_ms: i64,
    /// `good`, `uncertain`, `bad` or `stale`.
    #[serde(default = "good")]
    pub quality: String,
}

fn good() -> String {
    "good".into()
}
