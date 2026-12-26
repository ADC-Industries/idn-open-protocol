//! What the Site Manager keeps and tells: reach, tokens, machines, events.

use super::*;

/// How machines on the WebSocket can reach the QUIC port (idn-link.md §L.4.4), as `GET /api/reach` gives it.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[non_exhaustive]
pub struct Reach {
    /// QUIC is on here at all.
    pub quic: bool,
    /// The administrator's public `host:port` addresses, in the order machines try them.
    pub public: Vec<String>,
    /// The STUN servers asked (none: no hole punching).
    pub stun: Vec<String>,
    /// The QUIC socket's public address as STUN saw it last, and when.
    pub learned: Option<SocketAddr>,
    pub learned_ms: i64,
    /// A socket on `[::]` that takes IPv4 too: its public IPv4 address, and when, so
    /// machines with IPv4 only can punch as well (`learned` is the IPv6 one).
    pub learned_v4: Option<SocketAddr>,
    pub learned_v4_ms: i64,
    /// Why the last STUN query failed.
    pub stun_error: Option<String>,
    /// Port mapping on the router is on.
    pub portmap: bool,
    /// The address the router forwards to the QUIC port (`ip:port`), how it was mapped,
    /// and until when (ms since 1970; 0: a mapping without an end). Offered as a forwarded
    /// address is; kept through a failed renewal until the lease runs out.
    pub mapped: Option<String>,
    pub mapped_via: Option<idn_nat::portmap::Via>,
    pub mapped_until_ms: i64,
    /// Why the last mapping or renewal failed (the router refused, none answered, its
    /// outside address isn't public).
    pub portmap_error: Option<String>,
    /// Each service's reach from off site (§SM.17.2).
    pub services: Services,
    /// Site media's state (§SM.17.1).
    pub site_media: SiteMediaReach,
}

/// A token as stored.
#[derive(Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub id: String,
    pub(super) secret: String,
    /// The name the machine gets (else its own).
    pub name: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub created_ms: i64,
    pub expires_ms: i64,
    /// The machine that used it.
    pub used_by: Option<String>,
    /// Minted so that the machine joins as waiting ([`SiteManager::mint_token_waiting`]):
    /// its join is a request an administrator admits or refuses, and until then it holds
    /// no certificate and is sent nothing.
    #[serde(default)]
    pub waiting: bool,
    /// The request of the machine that used a waiting token.
    #[serde(default)]
    pub asked: Option<Asked>,
    /// Taken back by an administrator: no longer listed, and kept until it would have run
    /// out so that a machine asking with it is told so.
    #[serde(default)]
    pub(super) withdrawn: bool,
    /// Its machine was enrolled with it and hasn't linked since: until it does it may ask
    /// for its certificate again with this token (the answer that brought it may be lost).
    #[serde(default)]
    pub(super) unlinked: bool,
}

impl std::fmt::Debug for TokenRecord {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            id,
            secret: _,
            name,
            tags,
            created_ms,
            expires_ms,
            used_by,
            waiting,
            asked,
            withdrawn,
            unlinked,
        } = self;
        f.debug_struct("TokenRecord")
            .field("id", id)
            .field("secret", &idn_common::secret::Hidden)
            .field("name", name)
            .field("tags", tags)
            .field("created_ms", created_ms)
            .field("expires_ms", expires_ms)
            .field("used_by", used_by)
            .field("waiting", waiting)
            .field("asked", asked)
            .field("withdrawn", withdrawn)
            .field("unlinked", unlinked)
            .finish()
    }
}

/// A machine's request to join, made with a waiting token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Asked {
    /// The name it asked under (the token's, when the token gives one).
    pub name: String,
    pub asked_ms: i64,
    /// Admitted (true) or refused; `None`: waiting.
    pub decision: Option<bool>,
}

/// A machine as stored and listed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Machine {
    pub fingerprint: String,
    pub name: String,
    /// Its name in MQTT topics (`idn/<topic>/…`): the name, made safe and unique.
    #[serde(default)]
    pub topic: String,
    pub tags: BTreeMap<String, String>,
    pub enrolled_ms: i64,
    pub last_seen_ms: i64,
    #[serde(default)]
    pub version: String,
    /// The application carrying its IDN Node (its releases' product, idn-site-manager.md
    /// §SM.9), as its hello and `node/carrier` last said; empty: none (no releases offered).
    #[serde(default)]
    pub carrier: String,
    #[serde(default)]
    pub revoked: bool,
    /// It left the site (its Node's `leave`): its link refused until it joins again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// Now connected, by which transport, from where (not stored).
    #[serde(skip_deserializing)]
    pub online: Option<Online>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Online {
    pub transport: String,
    pub address: String,
    pub since_ms: i64,
    /// The machine's clock against the Site Manager's when it connected (ms; positive:
    /// the machine is behind), within the hello's travel time (idn-link.md §L.6.3).
    pub clock_offset_ms: i64,
    /// On QUIC after starting on the WebSocket: `direct` (an address offered) or
    /// `punched` (hole punching).
    pub quic_via: Option<String>,
    /// Why the machine's last attempt to move to QUIC failed (idn-link.md §L.4.4).
    pub quic_error: Option<String>,
    /// The link's round trip (ms): the Site Manager's own ping, every
    /// [`LinkLimits::sample`] (10 s), either transport; none until the first answer.
    pub rtt_ms: Option<f64>,
    /// The link's traffic and loss each way, whether it counts as slow, and its last link
    /// test (idn-link.md §L.4.9).
    pub bandwidth: Bandwidth,
}

/// Something that happened, for the application's side.
#[derive(Debug, Clone)]
pub enum Event {
    /// An item stored in the inbox (its sequence number).
    Stored(u64),
    /// A machine linked (its fingerprint).
    Online(String),
    /// A machine's link ended.
    Offline(String),
    /// A machine joined the site and has its record: how (`code`, `approval` or
    /// `token`, §SM.4.1).
    Enrolled(Box<Machine>, &'static str),
    /// A machine revoked.
    Revoked(String),
}
