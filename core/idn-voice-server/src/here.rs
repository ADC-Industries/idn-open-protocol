//! Where a Voice is and what is on in it: what the Site Manager tells phones
//! (`GET /api/v1/voice`), made from the Voice in its own process or told to it by the Voice
//! server ([`wire::HERE`](crate::wire::HERE)).

use serde::{Deserialize, Serialize};

/// Where a Voice is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Here {
    /// The HTTPS port served.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub https: Option<Https>,
    /// Its configured addresses (`https://hub.example.com/voice`).
    pub urls: Vec<String>,
    /// IDN's link for handsets, where offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    /// What is on for the site.
    pub features: Features,
    /// The site's latency mode.
    pub latency: String,
    /// The talkback channels' names, by the channels' numbers.
    pub talkback: Vec<String>,
    /// Where programs on its machine reach it over plain HTTP (`http://127.0.0.1:PORT/voice`):
    /// the administrators' API with the program key. Told by a Voice server alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
}

/// An HTTPS port and its certificate's SHA-256.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Https {
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_sha256: Option<String>,
}

/// IDN's link as handsets are offered it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The UDP port.
    pub port: u16,
    /// Addresses from the configured ones (`host:port`).
    #[serde(default)]
    pub addrs: Vec<String>,
    /// Where it is reached from outside (`host:port`, the port as forwarded).
    #[serde(default)]
    pub outside: Vec<String>,
    pub cert_sha256: String,
    /// The TLS server name handsets send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

/// What is switched on for the site in IDN Voice (its settings `voice_on`, `messaging_on`
/// and `data_on`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct Features {
    /// Talks, calls, feeds and recordings.
    pub voice: bool,
    /// Text messages.
    pub messaging: bool,
    /// App data: requests of people's sessions to the site's program, and its pushes.
    pub data: bool,
}

impl Features {
    /// As the site's settings `s` have them.
    pub fn of(s: &idn_voice::model::Settings) -> Features {
        Features {
            voice: s.voice_on,
            messaging: s.messaging_on,
            data: s.data_on,
        }
    }
}

impl Here {
    /// Where the Voice of `hub` is, its HTTPS port (with that certificate's SHA-256) and its
    /// configured addresses given.
    pub fn of(
        hub: &idn_voice::hub::Hub,
        https: Option<(u16, Option<String>)>,
        urls: &[String],
    ) -> Here {
        let s = hub.settings();
        let mut channels = hub.channels();
        channels.sort_by_key(|c| c.id);
        Here {
            https: https.map(|(port, cert_sha256)| Https { port, cert_sha256 }),
            urls: urls.to_vec(),
            link: hub.link_offer().map(|o| Link {
                port: o.port,
                addrs: o.addrs,
                outside: hub.link_outside(),
                cert_sha256: o.cert_sha256,
                server_name: o.server_name,
            }),
            features: Features::of(&s),
            latency: s.latency.as_str().to_owned(),
            talkback: channels
                .into_iter()
                .filter(|c| c.talkback)
                .map(|c| c.name)
                .collect(),
            local: None,
        }
    }

    /// What tells this one from another: the SHA-256 of its JSON.
    pub fn tag(&self) -> String {
        let text = serde_json::to_vec(self).unwrap_or_default();
        idn_open_protocol::hash::sha256_hex(&text)
    }
}
