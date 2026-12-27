//! Enrolment by token (idn-site-manager.md §SM.4.4): tokens minted, listed and revoked, joins checked against
//! them, machines listed and revoked.

use super::*;

mod join;
mod machines;
mod membership;
mod tokens;

pub(super) use join::{JOINS, JOINS_PER_ADDRESS};

impl SiteManager {
    /// The site's name as machines show it: the name the site is announced by on the LAN
    /// (this machine's name), so a machine joined by token shows the name it would show
    /// on finding the site there. A sidecar, never on a LAN (its machine's name is a
    /// container's): the host of its first public address, else this machine's name.
    pub fn site_name(&self) -> String {
        if self.sidecar().is_none() {
            return idn_open_protocol::discovery::hostname();
        }
        self.public_urls()
            .iter()
            .find_map(|u| {
                let rest = u.split_once("://").map_or(u.as_str(), |(_, r)| r);
                let host = rest.split(['/', '?']).next().unwrap_or("");
                // (An IPv6 address keeps its brackets; a port goes.)
                let host = match host.rfind(':') {
                    Some(i) if !host[i..].contains(']') => &host[..i],
                    _ => host,
                };
                (!host.is_empty()).then(|| host.to_owned())
            })
            .unwrap_or_else(idn_open_protocol::discovery::hostname)
    }

    /// A machine's topic (`idn/<topic>/…`), if it was given one
    /// ([`Topics`](crate::topics::Topics)).
    pub(crate) fn topic_of(&self, fp: &str) -> Option<String> {
        self.0.topics.level_of(fp)
    }
}

/// The machine's own name as its hello gives it (its Node's set name, else the
/// computer's), made safe for a record: control characters dropped, at most 64
/// characters; `None` when it gives none.
pub(crate) fn hello_name(hello: &serde_json::Value) -> Option<String> {
    hello
        .get("name")
        .and_then(|n| n.as_str())
        .map(|n| {
            n.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        })
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
}

/// The machine's IDN version as its hello gives it, made safe as its name is
/// ([`hello_name`]): at most 64 characters, no control characters; empty when it gives none.
pub(crate) fn hello_version(hello: &serde_json::Value) -> String {
    let v = hello["version"].as_str().unwrap_or("").trim().chars();
    v.filter(|c| !c.is_control()).take(64).collect()
}

/// The name a hello or a join gives that was set on purpose ([`hello_name`]): `None` for
/// the machine's default (`name_default`: the computer's), which never takes the place of
/// the name the site knows it by.
pub(crate) fn hello_set_name(hello: &serde_json::Value) -> Option<String> {
    hello_name(hello).filter(|_| hello["name_default"] != true)
}

/// A tag's key or value as the site takes it (§SM.6.2): letters, digits, `-`, `_` and
/// `.`, 64 at most. The one rule (the API's and a recovery's).
pub(super) fn tag_ok(x: &str) -> bool {
    !x.is_empty()
        && x.len() <= 64
        && x.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// A machine's tags as the site takes them ([`tag_ok`]). `InvalidInput` otherwise.
fn check_tags(tags: &BTreeMap<String, String>) -> io::Result<()> {
    if tags.iter().all(|(k, v)| tag_ok(k) && tag_ok(v)) {
        Ok(())
    } else {
        Err(idn_common::err::invalid_input(
            "a tag's key and value: letters, digits, -, _ and . (64 at most)",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A join as a machine with the key `mk` sends it, holding the token `t`.
    pub(super) fn join(
        sm: &SiteManager,
        t: &Token,
        mk: &idn_open_protocol::trust::pki::KeyFile,
    ) -> Item {
        join_as(sm, t, mk, "booth", false)
    }

    /// As [`join`], offering the name `name`, only the machine's default or not.
    pub(super) fn join_as(
        sm: &SiteManager,
        t: &Token,
        mk: &idn_open_protocol::trust::pki::KeyFile,
        name: &str,
        default: bool,
    ) -> Item {
        let ca = idn_open_protocol::trust::pki::Anchor::new(sm.0.authority.ca_der())
            .and_then(|a| a.ca_der_spki())
            .unwrap();
        let body = serde_json::json!({
            "token": t.id_hex(), "name": name, "name_default": default,
            "key": b64(mk.spki()),
            "mac": b64(t.mac("device", &mk.spki(), &ca)),
        });
        Item::new(wire::OP_JOIN, "idn.join", body.to_string().into_bytes())
    }

    pub(super) async fn started(dir: &std::path::Path) -> SiteManager {
        SiteManager::start(Config {
            data_dir: dir.to_owned(),
            listen: Listen {
                public_urls: vec!["wss://site.example.com/idn/link".into()],
                ..Default::default()
            },
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap()
    }

    /// Only a name set on purpose is a machine's own.
    #[test]
    fn a_default_name_is_not_a_set_one() {
        let hello = |default: serde_json::Value| {
            hello_set_name(&serde_json::json!({ "name": "HOST-1", "name_default": default }))
        };
        assert_eq!(hello(true.into()), None);
        assert_eq!(hello(false.into()).as_deref(), Some("HOST-1"));
        assert_eq!(hello(serde_json::Value::Null).as_deref(), Some("HOST-1"));
    }
}
