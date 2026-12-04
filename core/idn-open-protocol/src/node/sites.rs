//! The sites the IDN Node remembers, for a program that is its client (idn-node.md
//! §N.43.5): listed, the auto-switch held back while the program needs the machine to
//! stay where it is, and the Node's notices (a site switched to, one that revoked it).

use super::Node;
use crate::xml::Element;
use idn_common::sync::LockOk as _;
use std::io;

/// The hold among the registrations sent again after a reconnect (no handle is like it).
const HOLD_KEY: &str = " site_hold";

/// A site the Node remembers ([`Node::sites`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RememberedSite {
    /// Its slot (`site-N`): what switching and forgetting take (its id or name too).
    pub slot: String,
    /// The site's id (the first 16 hex digits of its CA's fingerprint, the `site` of its
    /// tokens); empty while the machine waits to join it.
    pub id: String,
    /// Its name as announced, else the Site Manager's host name.
    pub name: String,
    /// Its server as set.
    pub server: String,
    /// The address it was last reached at.
    pub last_address: Option<String>,
    /// This machine holds the site's administrator role.
    pub admin: bool,
    /// Active now.
    pub active: bool,
    /// Its Site Manager was found on the network at the last look.
    pub found: bool,
    /// It locks this machine (while active).
    pub locked: bool,
    /// It revoked this machine.
    pub revoked: bool,
    /// It approved this machine (false while waiting to join).
    pub joined: bool,
    /// When it was last active (Unix seconds; 0: not yet).
    pub last_active: u64,
    /// How it is reached: `lan` (a server set), `link` (joined by token, over the link
    /// only) or `both`.
    pub via: String,
    /// The link to it, while it is active and the link runs for it: `Some(true)`
    /// connected, `Some(false)` connecting; `None` otherwise.
    pub link_connected: Option<bool>,
}

/// The remembered sites and the auto-switch ([`Node::sites`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Sites {
    /// In slot order.
    pub sites: Vec<RememberedSite>,
    /// The auto-switch is on (the setting, or the hosting program's choice).
    pub auto_switch: bool,
    /// How long the active site is out of reach before it switches (seconds).
    pub switch_after_s: u64,
    /// How many joined sites are remembered at most.
    pub max: u32,
    /// The programs holding the auto-switch back now, with why
    /// ([`Node::hold_site`]); while any does, it doesn't switch by itself.
    pub held_by: Vec<(String, String)>,
}

impl Sites {
    /// From the Node's `<sites>` (IPC `sites`, or the status's child).
    pub fn from_element(e: &Element) -> Sites {
        let a = |x: &Element, k: &str| x.attr(k).unwrap_or("").to_owned();
        let t = |x: &Element, k: &str| x.attr(k) == Some("true");
        Sites {
            auto_switch: e.attr("auto_switch") != Some("off"),
            switch_after_s: a(e, "switch_after").parse().unwrap_or(120),
            max: a(e, "max").parse().unwrap_or(8),
            held_by: e
                .children_named("hold")
                .map(|h| (a(h, "app"), a(h, "reason")))
                .collect(),
            sites: e
                .children_named("site")
                .map(|x| RememberedSite {
                    slot: a(x, "slot"),
                    id: a(x, "id"),
                    name: a(x, "name"),
                    server: a(x, "server"),
                    last_address: Some(a(x, "last_address")).filter(|v| !v.is_empty()),
                    admin: x.attr("role") == Some("admin"),
                    active: t(x, "active"),
                    found: t(x, "found"),
                    locked: t(x, "locked"),
                    revoked: t(x, "revoked"),
                    joined: t(x, "joined"),
                    last_active: a(x, "last_active").parse().unwrap_or(0),
                    via: a(x, "via"),
                    link_connected: match x.attr("link") {
                        Some("connected") => Some(true),
                        Some("connecting") => Some(false),
                        _ => None,
                    },
                })
                .collect(),
        }
    }

    /// The active site, if any.
    pub fn active(&self) -> Option<&RememberedSite> {
        self.sites.iter().find(|s| s.active)
    }
}

/// One of the Node's typed events (idn-node.md §N.41) for a client ([`Node::notices_since`]).
///
/// Remembered sites' (§N.43), in `fields`: `site_switched` with `from` and `to` (site
/// ids; `from` null when none was active), `from_name`, `to_name` and `why` (exactly
/// `"hand"` or `"auto"`); `site_revoked` with `site` (the site's id) and `server`;
/// `too_many_sites` with `max`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Notice {
    /// Its place: ask from the last one seen.
    pub seq: u64,
    /// Its name (`site_switched`, `site_revoked`, a problem's name, …).
    pub event: String,
    /// `error`, `warning`, `info` or `ok` (a problem over).
    pub level: String,
    /// For people.
    pub text: String,
    /// When (Unix seconds).
    pub at: u64,
    /// The whole event as the Node keeps it (its own fields among `event`, `level`, `text`,
    /// `at`).
    pub fields: serde_json::Value,
}

impl Node {
    /// The sites the Node remembers, one active, and its auto-switch (idn-node.md §N.43).
    pub fn sites(&self) -> io::Result<Sites> {
        self.request(Element::new("sites"))
            .map(|e| Sites::from_element(&e))
    }

    /// Holds the Node's auto-switch back while this connection lasts (§N.43.5): it doesn't
    /// move the machine to another remembered site by itself, e.g. while a presentation
    /// server's outputs must stay where they are. `reason` is shown with it (the panel,
    /// `idn-node sites`). Ends with [`release_site`](Self::release_site), or when this
    /// program disconnects or ends. Switching by hand still works.
    pub fn hold_site(&self, reason: &str) -> io::Result<()> {
        let e = Element::new("site_hold")
            .with_attr("on", "true")
            .with_attr("reason", reason);
        self.request(e.clone())?;
        // Sent again after a reconnect, as registrations are: a Node that restarted knew
        // no hold, and the program never heard (bug run 2026-12-02).
        self.conn.regs.lock_ok().insert(HOLD_KEY.to_owned(), e);
        Ok(())
    }

    /// Lets go of [`hold_site`](Self::hold_site).
    pub fn release_site(&self) -> io::Result<()> {
        self.conn.regs.lock_ok().remove(HOLD_KEY);
        self.request(Element::new("site_hold").with_attr("on", "false"))
            .map(|_| ())
    }

    /// The Node's notices after place `after` (0: those kept, the newest 500), oldest
    /// first; the place to ask from next; and whether some after `after` are no longer
    /// kept (then read the state again, e.g. [`sites`](Self::sites)). Ask every second or
    /// so for a live view.
    pub fn notices_since(&self, after: u64) -> io::Result<(Vec<Notice>, u64, bool)> {
        let e = self.request(Element::new("notices").with_attr("after", &after.to_string()))?;
        let now = e.attr("now").and_then(|v| v.parse().ok()).unwrap_or(after);
        let lost = e.attr("lost") == Some("true");
        let list = e
            .children_named("notice")
            .filter_map(|n| {
                let v: serde_json::Value = serde_json::from_str(&n.text).ok()?;
                Some(Notice {
                    seq: n.attr("seq")?.parse().ok()?,
                    event: v["event"].as_str().unwrap_or("").to_owned(),
                    level: v["level"].as_str().unwrap_or("").to_owned(),
                    text: v["text"].as_str().unwrap_or("").to_owned(),
                    at: v["at"].as_u64().unwrap_or(0),
                    fields: v,
                })
            })
            .collect();
        Ok((list, now, lost))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_read_from_the_nodes_element() {
        let e = crate::xml::parse(
            r#"<sites auto_switch="off" switch_after="300" max="4">
                 <hold app="Presenter" reason="service running"/>
                 <site slot="site-1" id="0123456789abcdef" name="St Mark" server="10.0.0.2:5959"
                   last_address="10.0.0.2" role="admin" active="true" found="true"
                   locked="false" revoked="false" joined="true" last_active="1764000000"/>
                 <site slot="site-2" id="" name="hall" server="hall:5959" last_address=""
                   role="member" active="false" found="false" locked="false"
                   revoked="false" joined="false" last_active="0"/>
               </sites>"#,
        )
        .unwrap();
        let s = Sites::from_element(&e);
        assert!(!s.auto_switch);
        assert_eq!((s.switch_after_s, s.max), (300, 4));
        assert_eq!(
            s.held_by,
            vec![("Presenter".into(), "service running".into())]
        );
        assert_eq!(s.sites.len(), 2);
        let a = s.active().unwrap();
        assert_eq!((a.slot.as_str(), a.admin, a.joined), ("site-1", true, true));
        assert_eq!(a.last_address.as_deref(), Some("10.0.0.2"));
        assert_eq!(s.sites[1].last_address, None);
        assert!(!s.sites[1].joined && !s.sites[1].admin);
    }
}
