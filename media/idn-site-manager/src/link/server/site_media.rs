//! Site media through the door (idn-node.md §N.14.2): the site link of remote sites and
//! off-site machines crosses on their machine link. Each `site.media` stream is handed
//! to the gateway (`idn link serve`, a program of its own beside this one: a crash there
//! drops media only), and each `site.trust` stream to the site's authority (a remote
//! site's machines joining and keeping their membership, idn-node.md §N.14.2).

use super::streams::Incoming;
use super::*;
use idn_common::supervisor::{ChildSpec, Event, Keeper};
use idn_link::stream::Class;
use idn_open_protocol::link::{Handoff, SITE_MEDIA, SITE_TRUST, handoff_token};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// The site media service's settings (kept on the volume; off by default).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SiteMedia {
    /// The gateway runs.
    pub on: bool,
    /// The bandwidth each way per link, Mbit/s (`None`: 40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_mbps: Option<u32>,
    /// The groups whose sources cross, comma separated (`None`: `public`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<String>,
    /// How sound crosses: `auto`, `pcm` or `opus` (`None`: auto).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<String>,
}

impl SiteMedia {
    /// Checked as a whole.
    pub fn check(&self) -> io::Result<()> {
        if self.limit_mbps.is_some_and(|l| !(1..=10_000).contains(&l)) {
            return Err(idn_common::err::invalid_input("limit_mbps: 1-10000"));
        }
        if self
            .groups
            .as_deref()
            .is_some_and(|g| g.contains(['"', '\0']) || g.len() > 1024)
        {
            return Err(idn_common::err::invalid_input(
                "groups: names separated by commas",
            ));
        }
        if self
            .sound
            .as_deref()
            .is_some_and(|s| !matches!(s, "auto" | "pcm" | "opus"))
        {
            return Err(idn_common::err::invalid_input("sound: auto, pcm or opus"));
        }
        Ok(())
    }

    /// `idn link serve`'s arguments: hand-offs on a loopback port it picks itself and
    /// says ([`gateway_port`]), so no other program can take it between a pick here and
    /// its start.
    fn args(&self) -> Vec<String> {
        let mut a = vec![
            "link".into(),
            "serve".into(),
            "--local".into(),
            "127.0.0.1:0".into(),
        ];
        if let Some(l) = self.limit_mbps {
            a.extend(["--limit".into(), l.to_string()]);
        }
        if let Some(g) = &self.groups {
            a.extend(["--groups".into(), g.clone()]);
        }
        if let Some(s) = &self.sound {
            a.extend(["--sound".into(), s.clone()]);
        }
        a
    }
}

/// The gateway as it runs now: where its hand-offs go, and its secret.
#[derive(Clone, Default)]
pub(crate) struct GatewayNow {
    port: Option<u16>,
    token: String,
    /// What it last said went wrong (its exit, or no `idn-codec` here).
    pub(crate) error: Option<String>,
    /// The last line it printed since it started, for the error when it ends.
    said: Option<String>,
}

impl std::fmt::Debug for GatewayNow {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            port,
            token: _,
            error,
            said,
        } = self;
        f.debug_struct("GatewayNow")
            .field("port", port)
            .field("token", &idn_common::secret::Hidden)
            .field("error", error)
            .field("said", said)
            .finish()
    }
}

impl GatewayNow {
    /// The gateway runs now.
    pub(crate) fn running(&self) -> bool {
        self.port.is_some()
    }
}

/// The longest trust hello taken (the authority's own limit, with room for the relayed_*
/// attributes the remote end added).
const MAX_HELLO: usize = idn_open_protocol::trust::proto::MAX_PLAIN;
/// A trust stream's hello is read within this.
const HELLO_WAIT: Duration = Duration::from_secs(5);
/// The gateway's line saying where its hand-offs go (`idn-codec link serve`).
const HANDOFFS_ON: &str = "site gateway: hand-offs on 127.0.0.1:";

/// The error of a gateway that ended: why, and the last line it printed (its own reason,
/// such as a machine with no site identity).
fn ended_error(why: &str, said: Option<String>) -> String {
    match said {
        // (Where the reason for its end doesn't carry that line already.)
        Some(s) if !why.contains(&s) => format!("the gateway {why}: {s}"),
        _ => format!("the gateway {why}"),
    }
}

/// The hand-off port the gateway says it listens on, from one line of its output.
fn gateway_port(line: &str) -> Option<u16> {
    line.strip_prefix(HANDOFFS_ON)?.trim().parse().ok()
}

impl SiteManager {
    /// The site media service's settings.
    pub fn site_media(&self) -> SiteMedia {
        self.saved_settings().site_media.unwrap_or_default()
    }

    /// Changes the site media service's settings, kept in the site's store; the gateway starts,
    /// stops or starts again with them at once.
    pub fn set_site_media(&self, m: SiteMedia) -> io::Result<()> {
        m.check()?;
        self.update_settings(|s| s.site_media = Some(m))?;
        self.0.site_media_now.notify_one();
        Ok(())
    }

    /// The gateway's state, for the reach status (an error, or `None`).
    pub fn site_media_error(&self) -> Option<String> {
        self.0.gateway.lock_ok().error.clone()
    }

    /// Serves `site.media` and `site.trust` to the machines, and runs the gateway while
    /// the setting is on.
    pub(super) fn start_site_media(&self) -> io::Result<()> {
        // Weak: the handlers are the Site Manager's own (strong, it would never be dropped,
        // its store held open after a stop).
        let me = self.downgrade();
        self.serve_streams(SITE_MEDIA, Class::Normal, move |inc| {
            if let Some(me) = me.upgrade() {
                tokio::spawn(async move { me.hand_media(inc).await });
            }
        })?;
        let me = self.downgrade();
        self.serve_streams(SITE_TRUST, Class::Normal, move |inc| {
            if let Some(me) = me.upgrade() {
                tokio::spawn(async move { me.hand_trust(inc).await });
            }
        })?;
        self.keep_task(tokio::spawn(self.clone().keep_gateway()));
        Ok(())
    }

    /// A machine's site link, to the gateway (dropped, so closed, when none runs).
    async fn hand_media(self, inc: Incoming) {
        let now = self.0.gateway.lock_ok().clone();
        let Some(port) = now.port else {
            return;
        };
        let mut stream = inc.stream;
        let r = async {
            let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
            let _ = tcp.set_nodelay(true);
            let mut line = Vec::new();
            Handoff {
                token: now.token.clone(),
                service: SITE_MEDIA.into(),
                name: inc.name.clone(),
                fingerprint: inc.machine.clone(),
                addr: String::new(),
            }
            .write_to(&mut line)?;
            tcp.write_all(&line).await?;
            tokio::io::copy_bidirectional(&mut stream, &mut tcp).await?;
            io::Result::Ok(())
        }
        .await;
        if let Err(e) = r {
            self.log(&format!("site manager: site media of {}: {e}", inc.name));
        }
    }

    /// A trust connection a remote site's link end relays, to the authority: nothing but
    /// a trust connection (its first message the trust hello).
    async fn hand_trust(self, inc: Incoming) {
        let mut stream = tokio::io::BufReader::new(inc.stream);
        let mut first = Vec::new();
        let read = async {
            (&mut stream)
                .take(MAX_HELLO as u64)
                .read_until(0, &mut first)
                .await
        };
        let hello = match tokio::time::timeout(HELLO_WAIT, read).await {
            Ok(Ok(_)) if first.last() == Some(&0) => {
                first.pop();
                String::from_utf8(first).ok().filter(|t| {
                    idn_open_protocol::xml::parse(t).is_some_and(|e| e.name == "idn_trust")
                })
            }
            _ => None,
        };
        let Some(hello) = hello else {
            self.log(&format!(
                "site manager: a trust stream from {} that wasn't a trust connection, refused",
                inc.name
            ));
            return;
        };
        // The authority serves a socket: one end of a loopback pair, the stream piped
        // to the other.
        let r = async {
            let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let near = tokio::net::TcpStream::connect(l.local_addr()?).await?;
            let (far, _) = l.accept().await?;
            let far = far.into_std()?;
            let authority = self.0.authority.clone();
            tokio::task::spawn_blocking(move || authority.serve_relayed(far, &hello));
            let mut near = near;
            // What came after the hello, already read.
            let buffered = stream.buffer().to_vec();
            near.write_all(&buffered).await?;
            let mut stream = stream.into_inner();
            tokio::io::copy_bidirectional(&mut stream, &mut near).await?;
            io::Result::Ok(())
        }
        .await;
        if let Err(e) = r {
            self.log(&format!("site manager: trust relay from {}: {e}", inc.name));
        }
    }

    /// Runs the gateway while the setting is on, with the setting's values: kept running
    /// by the shared rules (`idn_common::supervisor::Keeper`: started again after a
    /// growing wait when it ends, ending with the Site Manager, none of its secrets but
    /// the hand-off's), started anew when the setting changes.
    async fn keep_gateway(self) {
        loop {
            // (Held until the setting changes: dropped, so stopped, at the end of this
            // turn, before the next starts; and when this task ends.)
            let want = self.site_media();
            let _kept: Option<Keeper> = if !want.on || self.stopping() {
                *self.0.gateway.lock_ok() = GatewayNow::default();
                None
            } else if let Some(codec) = idn_common::paths::find_program("idn-codec", false) {
                let token = handoff_token();
                *self.0.gateway.lock_ok() = GatewayNow {
                    port: None,
                    token: token.clone(),
                    error: None,
                    said: None,
                };
                let me = self.downgrade();
                let mut spec = ChildSpec::new(codec)
                    .args(want.args())
                    .env("IDN_SITE_LINK_TOKEN", &token)
                    .log_as("site media")
                    .watch(move |_, e| {
                        let Some(me) = me.upgrade() else { return };
                        let mut g = me.0.gateway.lock_ok();
                        match e {
                            // (An error stays until the gateway is really up: one that
                            // ends at every start showed none between its starts.)
                            Event::Started => g.said = None,
                            Event::Line { text, .. } => {
                                if let Some(p) = gateway_port(text) {
                                    g.port = Some(p);
                                    g.error = None;
                                } else if !text.trim().is_empty() {
                                    g.said = Some(text.trim().to_owned());
                                }
                            }
                            Event::Ended { why } => {
                                g.port = None;
                                g.error = Some(ended_error(why, g.said.take()));
                            }
                        }
                    });
                if let Some(node) = &self.0.cfg.node {
                    spec = spec.env("IDN_NODE", node);
                }
                Some(Keeper::start(spec))
            } else {
                *self.0.gateway.lock_ok() = GatewayNow {
                    error: Some("site media needs idn-codec beside the Site Manager".into()),
                    ..Default::default()
                };
                None
            };
            self.0.site_media_now.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gateways_port_is_read_from_its_line() {
        assert_eq!(
            super::gateway_port("site gateway: hand-offs on 127.0.0.1:40123"),
            Some(40123)
        );
        assert_eq!(super::gateway_port("no remote links connected"), None);
        assert_eq!(
            super::ended_error("ended with code 1", Some("no site identity".into())),
            "the gateway ended with code 1: no site identity"
        );
        assert_eq!(
            super::ended_error(
                "ended (exit status: 4): no identity",
                Some("no identity".into())
            ),
            "the gateway ended (exit status: 4): no identity"
        );
        assert_eq!(
            super::ended_error("was stopped", None),
            "the gateway was stopped"
        );
        assert_eq!(
            super::gateway_port("site gateway: hand-offs on 127.0.0.1:x"),
            None
        );
    }
}
