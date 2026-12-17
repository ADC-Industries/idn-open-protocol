//! What the Site Manager asks of a machine's Node, each command written once (E9,
//! idn-site-manager.md §SM.7.6): its two encodings (the trust connection's `idn_node_set`,
//! idn-node.md §N.11.2, and the link's request item, idn-link.md) and its limits, read
//! back by the Node from either way into the same [`Command`] for its one handler.

use crate::xml::Element;

/// How long a machine shows its name when asked without a time, seconds.
pub const IDENTIFY_DEFAULT_S: u64 = 10;
/// The longest it shows it, seconds.
pub const IDENTIFY_MAX_S: u64 = 60;

/// The link item asking for a machine's name on its screens.
pub const LINK_IDENTIFY: &str = "idn.identify";
/// The link item restarting one of its services.
pub const LINK_RESTART: &str = "idn.restart";
/// The link item asking for its recent logs.
pub const LINK_LOGS: &str = "idn.logs";
/// The link item carrying the site's settings for a Node with no trust connection: the
/// payload is the `idn_node_set` (settings as attributes, idn-node.md §N.11.2) as XML
/// text, the answer its `idn_node_set_result`.
pub const LINK_NODE_SET: &str = "idn.node_set";
/// The link item asking a Node with no trust connection for its report: no payload, the
/// answer its `idn_node_report` (idn-node.md §N.11.2) as XML text. A Node of a build
/// without it answers `unknown`.
pub const LINK_NODE_REPORT: &str = "idn.node_report";

/// A command for a machine's Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Its name on every screen its display service drives, for `seconds` (1 to
    /// [`IDENTIFY_MAX_S`]).
    Identify {
        /// How long.
        seconds: u64,
    },
    /// One of its services off, then on (only one that is on).
    Restart {
        /// The service's id.
        service: String,
    },
    /// Its recent logs.
    Logs,
}

impl Command {
    /// Identify for `seconds` ([`IDENTIFY_DEFAULT_S`] when not given), kept within 1 to
    /// [`IDENTIFY_MAX_S`].
    pub fn identify(seconds: Option<u64>) -> Command {
        Command::Identify {
            seconds: seconds
                .unwrap_or(IDENTIFY_DEFAULT_S)
                .clamp(1, IDENTIFY_MAX_S),
        }
    }

    /// Restart `service`; `None` for no service named.
    pub fn restart(service: &str) -> Option<Command> {
        let service = service.trim();
        (!service.is_empty()).then(|| Command::Restart {
            service: service.to_owned(),
        })
    }

    /// Its name for people and the audit (`identify`, `restart`, `logs`).
    pub fn name(&self) -> &'static str {
        match self {
            Command::Identify { .. } => "identify",
            Command::Restart { .. } => "restart",
            Command::Logs => "logs",
        }
    }

    /// On the trust connection: the `idn_node_set` that carries it (`identify="S"`,
    /// `restart="ID"`, or a `<logs/>` child).
    pub fn node_set(&self) -> Element {
        let e = Element::new("idn_node_set");
        match self {
            Command::Identify { seconds } => e.with_attr("identify", &seconds.to_string()),
            Command::Restart { service } => e.with_attr("restart", service),
            Command::Logs => e.with_child(Element::new("logs")),
        }
    }

    /// The command an `idn_node_set` carries; `None` when it carries none (a settings
    /// change, routes, an update…).
    pub fn from_node_set(m: &Element) -> Option<Command> {
        if let Some(id) = m.attr("restart").filter(|i| !i.is_empty()) {
            return Command::restart(id);
        }
        if let Some(s) = m.attr("identify") {
            return Some(Command::identify(s.trim().parse().ok()));
        }
        m.children_named("logs").next().map(|_| Command::Logs)
    }

    /// On the link: the request item's kind and its JSON payload.
    pub fn link_item(&self) -> (&'static str, Vec<u8>) {
        let body = match self {
            Command::Identify { seconds } => serde_json::json!({ "seconds": seconds }),
            Command::Restart { service } => serde_json::json!({ "service": service }),
            Command::Logs => serde_json::json!({}),
        };
        let kind = match self {
            Command::Identify { .. } => LINK_IDENTIFY,
            Command::Restart { .. } => LINK_RESTART,
            Command::Logs => LINK_LOGS,
        };
        (kind, serde_json::to_vec(&body).unwrap_or_default())
    }

    /// The command a link request item carries; `None` for another kind (or a restart
    /// naming no service).
    pub fn from_link(kind: &str, payload: &[u8]) -> Option<Command> {
        let body: serde_json::Value = serde_json::from_slice(payload).unwrap_or_default();
        match kind {
            LINK_IDENTIFY => Some(Command::identify(body["seconds"].as_u64())),
            LINK_RESTART => Command::restart(body["service"].as_str().unwrap_or("")),
            LINK_LOGS => Some(Command::Logs),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each command read back the same from either way it travels, its limits kept.
    #[test]
    fn a_command_is_the_same_both_ways() {
        let all = [
            Command::identify(Some(5)),
            Command::restart("display").unwrap(),
            Command::Logs,
        ];
        for c in &all {
            let back = crate::xml::parse(&c.node_set().to_xml()).unwrap();
            assert_eq!(Command::from_node_set(&back).as_ref(), Some(c));
            let (kind, body) = c.link_item();
            assert_eq!(Command::from_link(kind, &body).as_ref(), Some(c));
        }
        assert_eq!(
            Command::identify(Some(600)),
            Command::Identify { seconds: 60 }
        );
        assert_eq!(Command::identify(Some(0)), Command::Identify { seconds: 1 });
        assert_eq!(Command::identify(None), Command::Identify { seconds: 10 });
        assert!(Command::restart("  ").is_none());
        assert!(Command::from_link("sql.query", b"{}").is_none());
        assert!(Command::from_link(LINK_RESTART, b"{}").is_none());
        // A settings change carries no command.
        let set = Element::new("idn_node_set").with_attr("name", "Booth");
        assert!(Command::from_node_set(&set).is_none());
    }
}
