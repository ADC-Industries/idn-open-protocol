//! The Node's settings in one table: each setting's name on the
//! command line (`idn-node set`), as an attribute (a program's request and the Site
//! Manager's message, §N.11.2), in the panel's JSON and in the settings document
//! (`node.toml`, §N.45); who may change it; and how each notation's value becomes a
//! [`Change`]. The command line, the requests, the Site Manager's messages, the panel, the
//! document and the list of a site's pushed values a change here drops all read it.
//!
//! A setting missing from a notation is missing on purpose (the Site Manager doesn't set
//! the server; only it sets the site's lock). Each notation keeps its own reading of a
//! value where they differ (a request's `require=maybe` is off; the panel takes only
//! `true` or `false`).

use super::*;
use idn_open_protocol::ptp::parse_leaders;
use serde_json::Value;

/// Who may change a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Anyone who may change settings.
    Anyone,
    /// An administrator: a program's request only from root or an elevated
    /// administrator; refused to a panel session a program opened.
    Admin,
    /// As [`Gate::Admin`], on a program's request only while programs need approval (a
    /// panel session a program opened is one made while they do).
    AdminWhileApproving,
}

/// One value, or a table of values by name (`video.threads`).
pub(crate) enum Kind {
    /// One value.
    One,
    /// A table: the row's attribute is the prefix of its members' (`video.`).
    Table {
        /// The change's edits of this table.
        edits: fn(&Change) -> &Vec<(String, String)>,
        /// The same, to fill.
        edits_mut: fn(&mut Change) -> &mut Vec<(String, String)>,
    },
}

/// How an attribute (a request's or a Site Manager message's) becomes part of a change.
pub(crate) enum ByAttr {
    /// Not taken this way.
    No,
    /// One value: its text put into the change.
    One(fn(&mut Change, &str)),
    /// The table's members, by their attributes (`video.threads="4"`).
    Table,
}

/// How the panel's JSON value becomes part of a change.
pub(crate) enum ByJson {
    /// Not taken this way.
    No,
    /// One value (only a given one: a key absent changes nothing).
    One(fn(&mut Change, &Value) -> Result<(), String>),
    /// The table's members, an object of them by name, each as text.
    Table,
}

/// How a settings document's value becomes part of a change: from the settings now and
/// the settings the document asks for.
pub(crate) enum ByDocument {
    /// Not this way (not in the document, one the document can't change, or taken apart).
    No,
    /// The difference put into the change.
    Diff(fn(&Settings, &Settings, &mut Change)),
}

/// An attribute's value refused before anything is done (the request's or message's
/// answer says so).
pub(crate) enum Refuse {
    /// Taken as it reads.
    No,
    /// Refused when this says why.
    Unless(fn(&str) -> Result<(), &'static str>),
}

/// Whether a change made here sets it: the active site's pushed value for it then gives
/// way (§N.43.1).
pub(crate) enum Pushed {
    /// Never a site's pushed value (or kept apart, as the services switched).
    No,
    /// Set by a change when this says so.
    When(fn(&Prepared) -> bool),
    /// The table's members the change sets.
    Table,
}

/// One setting: its names in each notation and how each takes it.
pub(crate) struct Row {
    /// The attribute in a program's request and the Site Manager's message; for a table,
    /// the prefix of its members' (`video.`).
    pub attr: &'static str,
    /// `idn-node set`'s names: (command-line name, the attribute it sends).
    pub cli: &'static [(&'static str, &'static str)],
    /// Where in the panel's JSON body (`clock/on`: `"clock": {"on": …}`).
    pub json: Option<&'static str>,
    /// The key in the settings document (`clock.on`: `[clock] on = …`). (Read by the
    /// tests, which hold it to the document's keys: the document is read whole.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub toml: Option<&'static str>,
    /// Who may change it.
    pub gate: Gate,
    /// One value or a table.
    pub kind: Kind,
    /// From a program's request (`idn-node set`).
    pub request: ByAttr,
    /// From the Site Manager's message.
    pub site: ByAttr,
    /// From the panel.
    pub panel: ByJson,
    /// From a settings document.
    pub document: ByDocument,
    /// A request's or message's value refused.
    pub refuse: Refuse,
    /// Set by a change made here.
    pub pushed: Pushed,
}

impl Row {
    /// Whether request or message `m` gives it.
    pub(crate) fn given_in(&self, m: &Element) -> bool {
        match self.kind {
            Kind::One => m.attr(self.attr).is_some(),
            Kind::Table { .. } => m.attrs.iter().any(|(k, _)| k.starts_with(self.attr)),
        }
    }

    /// Its value in the panel's JSON body `v`, where given.
    pub(crate) fn in_json<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.pointer(&format!("/{}", self.json?))
    }

    /// Its table's edits in `c`, for a table.
    fn edits_mut<'a>(&self, c: &'a mut Change) -> Option<&'a mut Vec<(String, String)>> {
        match self.kind {
            Kind::One => None,
            Kind::Table { edits_mut, .. } => Some(edits_mut(c)),
        }
    }
}

/// A row with nothing: the rows below give what they have.
const NONE: Row = Row {
    attr: "",
    cli: &[],
    json: None,
    toml: None,
    gate: Gate::Anyone,
    kind: Kind::One,
    request: ByAttr::No,
    site: ByAttr::No,
    panel: ByJson::No,
    document: ByDocument::No,
    refuse: Refuse::No,
    pushed: Pushed::No,
};

/// A switch as a request or message gives it: on only when it says so.
fn on_off(v: &str) -> bool {
    idn_common::text::parse_on_off(v) == Some(true)
}

/// A switch on unless it says off.
fn not_off(v: &str) -> bool {
    !idn_common::switches::says_off(v)
}

/// An optional text: empty clears it.
fn opt(v: &str) -> Option<String> {
    Some(v.to_owned()).filter(|v| !v.is_empty())
}

/// The panel's optional text `key`: empty or null clears it; not a text, refused (a
/// password given as a number cleared it).
fn json_opt(key: &str, x: &Value) -> Result<Option<String>, String> {
    match x {
        Value::Null => Ok(None),
        Value::String(t) => Ok(Some(t.clone()).filter(|t| !t.is_empty())),
        _ => Err(format!("{key}: a text (empty or null: none)")),
    }
}

/// The panel's switch `key`: null leaves it; not `true` or `false`, refused.
fn json_bool(key: &str, x: &Value) -> Result<Option<bool>, String> {
    match x {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(format!("{key}: true or false")),
    }
}

/// A switch's change between two settings: the new value where it differs.
fn flag(now: bool, want: bool) -> Option<bool> {
    (now != want).then_some(want)
}

/// A program rule from a request: the first of allow, block or forget given (the rows'
/// order); its name is the caller's to fill.
fn program(c: &mut Change, action: &str, path: &str) {
    if c.program.is_none() {
        c.program = Some((action.to_owned(), path.to_owned(), String::new()));
    }
}

/// The attributes of `m` under `prefix`, as a table's edits (in the message's order).
fn prefixed(m: &Element, prefix: &str) -> Vec<(String, String)> {
    m.attrs
        .iter()
        .filter_map(|(k, v)| Some((k.strip_prefix(prefix)?.to_owned(), v.clone())))
        .collect()
}

/// The panel's object of table `key`'s members, each as text (`true`/`false` as on/off,
/// null as empty); null: none; not an object, refused.
fn json_edits(key: &str, x: &Value) -> Result<Vec<(String, String)>, String> {
    let o = match x {
        Value::Null => return Ok(Vec::new()),
        Value::Object(o) => o,
        _ => return Err(format!("{key}: an object of its settings")),
    };
    Ok(o.iter()
        .map(|(k, x)| {
            let x = match x {
                Value::String(t) => t.clone(),
                Value::Null => String::new(),
                Value::Bool(b) => if *b { "on" } else { "off" }.to_owned(),
                other => other.to_string(),
            };
            (k.clone(), x)
        })
        .collect())
}

/// The Node's settings, one row each (a table of settings is one row). The order counts
/// where two attributes set one thing (the first given wins: `program_allow` before
/// `program_block` before `program_forget`, `service_on` before `service_off`,
/// `service_run` before `service_stop`) and for the values refused (`clock_protocol`'s
/// answer before `audio_rate`'s).
pub(crate) static ROWS: &[Row] = &[
    Row {
        attr: "name",
        cli: &[("name", "name")],
        json: Some("name"),
        toml: Some("name"),
        request: ByAttr::One(|c, v| c.name = Some(v.to_owned())),
        site: ByAttr::One(|c, v| c.name = Some(v.to_owned())),
        panel: ByJson::One(|c, x| {
            // (Null leaves it: a machine has one.)
            c.name = match x {
                Value::Null => None,
                Value::String(t) => Some(t.clone()),
                _ => return Err("name: a text".into()),
            };
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            // (The default given as a name: set on purpose from then on.)
            if want.name != now.name || want.name_set != now.name_set {
                c.name = Some(want.name.clone());
            }
        }),
        pushed: Pushed::When(|p| p.c.name.is_some()),
        ..NONE
    },
    Row {
        attr: "server",
        cli: &[("server", "server")],
        json: Some("server"),
        toml: Some("server"),
        gate: Gate::AdminWhileApproving,
        request: ByAttr::One(|c, v| c.server = Some(opt(v))),
        panel: ByJson::One(|c, x| {
            c.server = Some(json_opt("server", x)?);
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.server != now.server {
                c.server = Some(want.server.clone());
            }
        }),
        ..NONE
    },
    Row {
        attr: "interface",
        cli: &[("interface", "interface")],
        json: Some("interface"),
        toml: Some("interface"),
        request: ByAttr::One(|c, v| c.interface = Some(opt(v))),
        site: ByAttr::One(|c, v| c.interface = Some(opt(v))),
        panel: ByJson::One(|c, x| {
            c.interface = Some(json_opt("interface", x)?);
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.interface != now.interface {
                c.interface = Some(want.interface.clone());
            }
        }),
        pushed: Pushed::When(|p| p.c.interface.is_some()),
        ..NONE
    },
    // (Not in the document: its stretched key, `psk`, is the document's, and fixed.)
    Row {
        attr: "passphrase",
        cli: &[("passphrase", "passphrase")],
        json: Some("passphrase"),
        gate: Gate::AdminWhileApproving,
        request: ByAttr::One(|c, v| c.passphrase = Some(opt(v))),
        panel: ByJson::One(|c, x| {
            c.passphrase = Some(json_opt("passphrase", x)?);
            Ok(())
        }),
        ..NONE
    },
    Row {
        attr: "require",
        cli: &[("require", "require")],
        json: Some("require"),
        toml: Some("require"),
        request: ByAttr::One(|c, v| c.require = Some(on_off(v))),
        site: ByAttr::One(|c, v| c.require = Some(on_off(v))),
        panel: ByJson::One(|c, x| {
            c.require = json_bool("require", x)?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| c.require = flag(now.require, want.require)),
        pushed: Pushed::When(|p| p.c.require.is_some()),
        ..NONE
    },
    // In clear from a request and the panel, as a hash from the Site Manager; the
    // document's is either (taken apart, before the rest of the document).
    Row {
        attr: "lan_password",
        cli: &[("lan-password", "lan_password")],
        json: Some("lan_password"),
        toml: Some("lan_password"),
        gate: Gate::AdminWhileApproving,
        request: ByAttr::One(|c, v| c.lan_password = Some(opt(v))),
        site: ByAttr::One(|c, v| c.lan_password_hash = Some(opt(v))),
        panel: ByJson::One(|c, x| {
            c.lan_password = Some(json_opt("lan_password", x)?);
            Ok(())
        }),
        pushed: Pushed::When(|p| p.lan_hash.is_some()),
        ..NONE
    },
    // As the LAN password; a request's empty PIN wipes it too (as `Prepared::new` reads it).
    Row {
        attr: "panel_pin",
        cli: &[("panel-pin", "panel_pin")],
        json: Some("panel_pin"),
        toml: Some("panel_pin"),
        request: ByAttr::One(|c, v| c.panel_pin = Some(Some(v.to_owned()))),
        site: ByAttr::One(|c, v| c.panel_pin_hash = Some(opt(v))),
        panel: ByJson::One(|c, x| {
            c.panel_pin = Some(json_opt("panel_pin", x)?);
            Ok(())
        }),
        pushed: Pushed::When(|p| p.pin_hash.is_some()),
        ..NONE
    },
    // The Site Manager's alone (the document's value is fixed).
    Row {
        attr: "panel_site_only",
        toml: Some("panel_site_only"),
        site: ByAttr::One(|c, v| c.panel_site_only = Some(on_off(v))),
        pushed: Pushed::When(|p| p.c.panel_site_only.is_some()),
        ..NONE
    },
    // The Site Manager's alone; a change made here never carries it.
    Row {
        attr: "site_lock",
        toml: Some("site_lock"),
        site: ByAttr::One(|c, v| c.site_lock = Some(on_off(v))),
        ..NONE
    },
    Row {
        attr: "services_off",
        toml: Some("services_off"),
        site: ByAttr::One(|c, v| c.services_off = Some(v.to_owned())),
        document: ByDocument::Diff(|now, want, c| {
            if want.services_off != now.services_off {
                c.services_off = Some(want.services_off.text());
            }
        }),
        pushed: Pushed::When(|p| p.c.services_off.is_some()),
        ..NONE
    },
    Row {
        attr: "auto_site",
        cli: &[("auto-site", "auto_site")],
        json: Some("auto_site"),
        toml: Some("auto_site"),
        request: ByAttr::One(|c, v| c.auto_site = Some(not_off(v))),
        panel: ByJson::One(|c, x| {
            c.auto_site = json_bool("auto_site", x)?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            c.auto_site = flag(now.auto_site, want.auto_site)
        }),
        ..NONE
    },
    Row {
        attr: "keep_awake",
        json: Some("keep_awake"),
        toml: Some("keep_awake"),
        panel: ByJson::One(|c, x| {
            c.keep_awake = json_bool("keep_awake", x)?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            c.keep_awake = flag(now.keep_awake, want.keep_awake)
        }),
        ..NONE
    },
    Row {
        attr: "approve_programs",
        cli: &[("approve-programs", "approve_programs")],
        json: Some("approve_programs"),
        toml: Some("approve_programs"),
        gate: Gate::Admin,
        request: ByAttr::One(|c, v| c.approve_programs = Some(on_off(v))),
        site: ByAttr::One(|c, v| c.approve_programs = Some(on_off(v))),
        panel: ByJson::One(|c, x| {
            c.approve_programs = json_bool("approve_programs", x)?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            c.approve_programs = flag(now.approve_programs, want.approve_programs)
        }),
        pushed: Pushed::When(|p| p.c.approve_programs.is_some()),
        ..NONE
    },
    Row {
        attr: "link_requests",
        cli: &[("link-requests", "link_requests")],
        json: Some("link_requests"),
        toml: Some("link_requests"),
        request: ByAttr::One(|c, v| c.link_requests = Some(on_off(v))),
        panel: ByJson::One(|c, x| {
            c.link_requests = json_bool("link_requests", x)?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            c.link_requests = flag(now.link_requests, want.link_requests)
        }),
        ..NONE
    },
    // A program rule. The panel's `"program": {"action", "path", "app"}` is one key for
    // all three actions; the document's `programs` is the whole list (each rule added,
    // changed or dropped a change of its own: `changes_from_document`).
    Row {
        attr: "program_allow",
        cli: &[("program-allow", "program_allow")],
        json: Some("program"),
        toml: Some("programs"),
        gate: Gate::Admin,
        request: ByAttr::One(|c, v| program(c, "allow", v)),
        panel: ByJson::One(|c, p| {
            if p.is_null() {
                return Ok(());
            }
            let t = |k: &str| match p.get(k) {
                None | Some(Value::Null) => Ok(String::new()),
                Some(Value::String(t)) => Ok(t.clone()),
                Some(_) => Err(format!("program.{k}: a text")),
            };
            let (action, path, app) = (t("action")?, t("path")?, t("app")?);
            if path.is_empty() {
                return Err("program: {\"action\", \"path\", \"app\"}, with a path".into());
            }
            c.program = Some((action, path, app));
            Ok(())
        }),
        ..NONE
    },
    Row {
        attr: "program_block",
        cli: &[("program-block", "program_block")],
        gate: Gate::Admin,
        request: ByAttr::One(|c, v| program(c, "block", v)),
        ..NONE
    },
    Row {
        attr: "program_forget",
        cli: &[("program-forget", "program_forget")],
        gate: Gate::Admin,
        request: ByAttr::One(|c, v| program(c, "forget", v)),
        ..NONE
    },
    // A service switched on or off, now and at start (§N.14.4). A site's are kept per
    // service, apart from its other pushed values (`pushed_service_key`).
    Row {
        attr: "service_on",
        cli: &[("service-on", "service_on")],
        request: ByAttr::One(|c, v| {
            if c.service.is_none() {
                c.service = Some((v.to_owned(), true));
            }
        }),
        site: ByAttr::One(|c, v| {
            if c.service.is_none() {
                c.service = Some((v.to_owned(), true));
            }
        }),
        ..NONE
    },
    Row {
        attr: "service_off",
        cli: &[("service-off", "service_off")],
        request: ByAttr::One(|c, v| {
            if c.service.is_none() {
                c.service = Some((v.to_owned(), false));
            }
        }),
        site: ByAttr::One(|c, v| {
            if c.service.is_none() {
                c.service = Some((v.to_owned(), false));
            }
        }),
        ..NONE
    },
    // A service on or off for now only (§N.14.4): a program's request alone.
    Row {
        attr: "service_run",
        request: ByAttr::One(|c, v| {
            if c.service_now.is_none() {
                c.service_now = Some((v.to_owned(), true));
            }
        }),
        ..NONE
    },
    Row {
        attr: "service_stop",
        request: ByAttr::One(|c, v| {
            if c.service_now.is_none() {
                c.service_now = Some((v.to_owned(), false));
            }
        }),
        ..NONE
    },
    Row {
        attr: "clock",
        cli: &[("clock", "clock")],
        json: Some("clock/on"),
        toml: Some("clock.on"),
        request: ByAttr::One(|c, v| c.clock = Some(not_off(v))),
        site: ByAttr::One(|c, v| c.clock = Some(not_off(v))),
        panel: ByJson::One(|c, x| {
            c.clock = json_bool("clock.on", x)?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| c.clock = flag(now.clock.on, want.clock.on)),
        pushed: Pushed::When(|p| p.c.clock.is_some()),
        ..NONE
    },
    // (A request's or message's value that isn't a number is left out.)
    Row {
        attr: "clock_domain",
        cli: &[("clock-domain", "clock_domain")],
        json: Some("clock/domain"),
        toml: Some("clock.domain"),
        request: ByAttr::One(|c, v| c.clock_domain = v.parse().ok()),
        site: ByAttr::One(|c, v| c.clock_domain = v.parse().ok()),
        // The panel's: 0 to 255 (a number or its text); empty or null: unchanged; else refused.
        panel: ByJson::One(|c, x| {
            c.clock_domain = clock_byte(x, "clock domain")?;
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.clock.domain != now.clock.domain {
                c.clock_domain = Some(want.clock.domain);
            }
        }),
        pushed: Pushed::When(|p| p.c.clock_domain.is_some()),
        ..NONE
    },
    Row {
        attr: "clock_protocol",
        cli: &[("clock-protocol", "clock_protocol")],
        json: Some("clock/protocol"),
        toml: Some("clock.protocol"),
        request: ByAttr::One(|c, v| c.clock_protocol = idn_open_protocol::ptp::Protocol::parse(v)),
        site: ByAttr::One(|c, v| c.clock_protocol = idn_open_protocol::ptp::Protocol::parse(v)),
        panel: ByJson::One(|c, x| {
            // (Empty or null: unchanged.)
            c.clock_protocol = match x {
                Value::Null => None,
                Value::String(t) if t.trim().is_empty() => None,
                x => Some(
                    x.as_str()
                        .and_then(idn_open_protocol::ptp::Protocol::parse)
                        .ok_or("clock protocol: auto, v2, v1 or both")?,
                ),
            };
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.clock.protocol != now.clock.protocol {
                c.clock_protocol = Some(want.clock.protocol);
            }
        }),
        refuse: Refuse::Unless(|v| match idn_open_protocol::ptp::Protocol::parse(v) {
            Some(_) => Ok(()),
            None => Err("clock_protocol: auto, v2, v1 or both"),
        }),
        pushed: Pushed::When(|p| p.c.clock_protocol.is_some()),
        ..NONE
    },
    // (A request's or message's value that isn't a number is "automatic".)
    Row {
        attr: "clock_priority",
        cli: &[("clock-priority", "clock_priority")],
        json: Some("clock/priority"),
        toml: Some("clock.priority"),
        request: ByAttr::One(|c, v| c.clock_priority = Some(v.parse().ok())),
        site: ByAttr::One(|c, v| c.clock_priority = Some(v.parse().ok())),
        // The panel's: 0 to 255 (a number or its text); empty or null: automatic; else
        // refused.
        panel: ByJson::One(|c, x| {
            c.clock_priority = Some(clock_byte(x, "clock priority")?);
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.clock.priority1 != now.clock.priority1 {
                c.clock_priority = Some(want.clock.priority1);
            }
        }),
        pushed: Pushed::When(|p| p.c.clock_priority.is_some()),
        ..NONE
    },
    // The clocks it may follow, by identity; empty: any.
    Row {
        attr: "clock_leader",
        cli: &[("clock-leader", "clock_leader")],
        json: Some("clock/leader"),
        toml: Some("clock.leader"),
        request: ByAttr::One(|c, v| c.clock_leader = parse_leaders(v).ok()),
        site: ByAttr::One(|c, v| c.clock_leader = parse_leaders(v).ok()),
        // The panel's: a text; empty or null: any; else refused.
        panel: ByJson::One(|c, x| {
            c.clock_leader = Some(match x {
                Value::Null => Vec::new(),
                Value::String(t) => parse_leaders(t).map_err(|e| format!("clock leader: {e}"))?,
                _ => return Err("clock leader: a text".into()),
            });
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if (&want.clock.leaders, &want.clock.leaders_unread)
                != (&now.clock.leaders, &now.clock.leaders_unread)
            {
                c.clock_leader = Some(want.clock.leaders.clone());
            }
        }),
        refuse: Refuse::Unless(|v| match parse_leaders(v) {
            Ok(_) => Ok(()),
            Err(_) => Err(
                "clock_leader: clock identities of 16 hex digits, separated by commas (empty: any)",
            ),
        }),
        pushed: Pushed::When(|p| p.c.clock_leader.is_some()),
        ..NONE
    },
    // The machine's own rate: 44100, 48000, 96000, or empty for the site's.
    Row {
        attr: "audio_rate",
        cli: &[("audio-rate", "audio_rate")],
        json: Some("audio_rate"),
        toml: Some("audio_rate"),
        request: ByAttr::One(|c, v| c.audio_rate = Some(idn_open_protocol::node::rate::parse(v))),
        site: ByAttr::One(|c, v| c.audio_rate = Some(idn_open_protocol::node::rate::parse(v))),
        // The panel's: a number or its text, "" or null for the site's; anything else
        // refused (it cleared the machine's own).
        panel: ByJson::One(|c, r| {
            c.audio_rate = match r {
                Value::Null => Some(None),
                Value::String(t) if t.trim().is_empty() => Some(None),
                r => {
                    let hz = match r {
                        Value::Number(n) => n
                            .as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|&n| idn_open_protocol::node::rate::valid(n)),
                        Value::String(t) => idn_open_protocol::node::rate::parse(t),
                        _ => None,
                    };
                    match hz {
                        Some(h) => Some(Some(h)),
                        None => {
                            return Err(
                                "audio_rate: 44100, 48000 or 96000 (empty: the site's)".into()
                            );
                        }
                    }
                }
            };
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.audio_rate != now.audio_rate {
                c.audio_rate = Some(want.audio_rate);
            }
        }),
        refuse: Refuse::Unless(|v| {
            if !v.is_empty() && idn_open_protocol::node::rate::parse(v).is_none() {
                Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)")
            } else {
                Ok(())
            }
        }),
        pushed: Pushed::When(|p| p.c.audio_rate.is_some()),
        ..NONE
    },
    // The tables of settings: each member by name (`VideoSettings::set` and the like).
    Row {
        attr: "video.",
        cli: &[
            ("video-threads", "video.threads"),
            ("video-parallel-decode", "video.parallel_decode"),
            ("video-encoding", "video.encoding"),
            ("video-decoding", "video.decoding"),
            ("video-ndi", "video.ndi"),
            ("video-precision", "video.precision"),
            ("video-processor", "video.processor"),
            ("video-format", "video.format"),
        ],
        json: Some("video"),
        toml: Some("video"),
        kind: Kind::Table {
            edits: |c| &c.video,
            edits_mut: |c| &mut c.video,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.video = table_edits(
                &now.video,
                &want.video,
                &idn_open_protocol::node::video::KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "audio.",
        cli: &[
            ("audio-mic", "audio.mic"),
            ("audio-mic-name", "audio.mic_name"),
            ("audio-mic-device", "audio.mic_device"),
            ("audio-apps", "audio.apps"),
            ("audio-speaker", "audio.speaker"),
            ("audio-speaker-name", "audio.speaker_name"),
            ("audio-x32", "audio.x32"),
            ("audio-x32-name", "audio.x32_name"),
        ],
        json: Some("audio"),
        toml: Some("audio"),
        kind: Kind::Table {
            edits: |c| &c.audio,
            edits_mut: |c| &mut c.audio,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.audio = table_edits(
                &now.audio,
                &want.audio,
                &idn_node_support::bridges::AUDIO_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "capture.",
        cli: &[
            ("capture-screens", "capture.screens"),
            ("capture-webcams", "capture.webcams"),
        ],
        json: Some("capture"),
        toml: Some("capture"),
        kind: Kind::Table {
            edits: |c| &c.capture,
            edits_mut: |c| &mut c.capture,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.capture = table_edits(
                &now.capture,
                &want.capture,
                &idn_node_support::bridges::CAPTURE_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "sitelink.",
        cli: &[
            ("sitelink-mode", "sitelink.mode"),
            ("sitelink-limit", "sitelink.limit"),
            ("sitelink-groups", "sitelink.groups"),
            ("sitelink-sound", "sitelink.sound"),
        ],
        json: Some("sitelink"),
        toml: Some("sitelink"),
        kind: Kind::Table {
            edits: |c| &c.sitelink,
            edits_mut: |c| &mut c.sitelink,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.sitelink = table_edits(
                &now.sitelink,
                &want.sitelink,
                &idn_node_support::bridges::SITELINK_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "aes67.",
        cli: &[
            ("aes67-sends", "aes67.sends"),
            ("aes67-recvs", "aes67.recvs"),
        ],
        json: Some("aes67"),
        toml: Some("aes67"),
        kind: Kind::Table {
            edits: |c| &c.aes67,
            edits_mut: |c| &mut c.aes67,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.aes67 = table_edits(
                &now.aes67,
                &want.aes67,
                &idn_node_support::bridges::AES67_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "listen.",
        cli: &[
            ("listen-channels", "listen.channels"),
            ("listen-port", "listen.port"),
            ("listen-title", "listen.title"),
            ("listen-kbps", "listen.kbps"),
        ],
        json: Some("listen"),
        toml: Some("listen"),
        kind: Kind::Table {
            edits: |c| &c.listen,
            edits_mut: |c| &mut c.listen,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.listen = table_edits(
                &now.listen,
                &want.listen,
                &idn_node_support::bridges::LISTEN_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "data.",
        json: Some("data"),
        toml: Some("data"),
        kind: Kind::Table {
            edits: |c| &c.data,
            edits_mut: |c| &mut c.data,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.data = table_edits(&now.data, &want.data, &idn_node_support::bridges::DATA_KEYS)
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "omt.",
        json: Some("omt"),
        toml: Some("omt"),
        kind: Kind::Table {
            edits: |c| &c.omt,
            edits_mut: |c| &mut c.omt,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.omt = table_edits(&now.omt, &want.omt, &idn_node_support::bridges::OMT_KEYS)
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "captions.",
        json: Some("captions"),
        toml: Some("captions"),
        kind: Kind::Table {
            edits: |c| &c.captions,
            edits_mut: |c| &mut c.captions,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.captions = table_edits(
                &now.captions,
                &want.captions,
                &idn_node_support::bridges::CAPTIONS_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "netaudio.",
        cli: &[
            ("netaudio-on", "netaudio.on"),
            ("netaudio-device", "netaudio.device"),
            ("netaudio-channels", "netaudio.channels"),
            ("netaudio-latency", "netaudio.latency"),
            ("netaudio-receivers-latency", "netaudio.receivers_latency"),
            ("netaudio-interface", "netaudio.interface"),
            ("netaudio-desk", "netaudio.desk"),
            ("netaudio-read-only", "netaudio.read_only"),
            ("netaudio-locked", "netaudio.locked"),
            ("netaudio-controllers", "netaudio.controllers"),
            ("netaudio-desk-name", "netaudio.desk_name"),
            ("netaudio-desk-block", "netaudio.desk_block"),
            ("netaudio-desk-outputs", "netaudio.desk_outputs"),
        ],
        json: Some("netaudio"),
        toml: Some("netaudio"),
        kind: Kind::Table {
            edits: |c| &c.netaudio,
            edits_mut: |c| &mut c.netaudio,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.netaudio = table_edits(
                &now.netaudio,
                &want.netaudio,
                &idn_node_support::bridges::NETAUDIO_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    Row {
        attr: "routers.",
        cli: &[("routers", "routers.list"), ("route", "routers.route")],
        json: Some("routers"),
        toml: Some("routers"),
        kind: Kind::Table {
            edits: |c| &c.routers,
            edits_mut: |c| &mut c.routers,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.routers = table_edits(
                &now.routers,
                &want.routers,
                &idn_node_support::bridges::ROUTERS_KEYS,
            )
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    // Running a Site Manager is this machine's own choice: never from a site. Its
    // password is the site administrator's.
    Row {
        attr: "sitemanager.",
        cli: &[
            ("sitemanager-on", "sitemanager.on"),
            ("sitemanager-port", "sitemanager.port"),
            ("sitemanager-http-port", "sitemanager.http_port"),
            ("sitemanager-quic-port", "sitemanager.quic_port"),
            ("sitemanager-password", "sitemanager.password"),
        ],
        json: Some("sitemanager"),
        toml: Some("sitemanager"),
        gate: Gate::Admin,
        kind: Kind::Table {
            edits: |c| &c.sitemanager,
            edits_mut: |c| &mut c.sitemanager,
        },
        request: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.sitemanager = table_edits(
                &now.sitemanager,
                &want.sitemanager,
                &idn_node_support::bridges::SITE_MANAGER_KEYS,
            )
        }),
        ..NONE
    },
    Row {
        attr: "apps.",
        cli: &[
            ("apps-switcher", "apps.switcher"),
            ("apps-mixer", "apps.mixer"),
            ("apps-display", "apps.display"),
            ("apps-display-boot", "apps.display_boot"),
            ("apps-restart-window", "apps.restart_window"),
        ],
        json: Some("apps"),
        toml: Some("apps"),
        kind: Kind::Table {
            edits: |c| &c.apps,
            edits_mut: |c| &mut c.apps,
        },
        request: ByAttr::Table,
        site: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            c.apps = table_edits(&now.apps, &want.apps, &idn_node_support::bridges::APPS_KEYS)
        }),
        pushed: Pushed::Table,
        ..NONE
    },
    // Remembered sites (§N.43): the machine's own, never from a site.
    Row {
        attr: "sites.",
        cli: &[
            ("sites-auto-switch", "sites.auto_switch"),
            ("sites-switch-after", "sites.switch_after"),
            ("sites-max", "sites.max"),
        ],
        json: Some("sites"),
        toml: Some("sites"),
        kind: Kind::Table {
            edits: |c| &c.sites,
            edits_mut: |c| &mut c.sites,
        },
        request: ByAttr::Table,
        panel: ByJson::Table,
        document: ByDocument::Diff(|now, want, c| {
            let on_off = |b: bool| if b { "on" } else { "off" }.to_owned();
            if want.sites.auto_switch != now.sites.auto_switch {
                c.sites
                    .push(("auto_switch".into(), on_off(want.sites.auto_switch)));
            }
            if want.sites.switch_after != now.sites.switch_after {
                c.sites
                    .push(("switch_after".into(), want.sites.switch_after.to_string()));
            }
            if want.sites.max != now.sites.max {
                c.sites.push(("max".into(), want.sites.max.to_string()));
            }
        }),
        ..NONE
    },
];

/// A panel body's clock value `x` (`what`): 0 to 255 as a number or its text; `None` for
/// null or empty text; anything else refused.
fn clock_byte(x: &Value, what: &str) -> Result<Option<u8>, String> {
    let n = match x {
        Value::Null => return Ok(None),
        Value::String(t) if t.trim().is_empty() => return Ok(None),
        Value::String(t) => t.trim().parse::<u64>().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    };
    n.and_then(|n| u8::try_from(n).ok())
        .map(Some)
        .ok_or_else(|| format!("{what}: a number from 0 to 255"))
}

/// The attribute `idn-node set NAME=…` sends for command-line name `name`; `None`: no
/// such setting.
pub fn cli_setting(name: &str) -> Option<&'static str> {
    ROWS.iter()
        .flat_map(|r| r.cli.iter())
        .find(|(n, _)| *n == name)
        .map(|(_, a)| *a)
}

/// Why a request's or a Site Manager message's value is refused, if one is (before
/// anything of it is done).
pub(crate) fn refused(m: &Element) -> Result<(), &'static str> {
    for r in ROWS {
        if let (Refuse::Unless(check), Some(v)) = (&r.refuse, m.attr(r.attr)) {
            check(v)?;
        }
    }
    Ok(())
}

/// Whether request `m` changes a setting only an administrator may (`approving`: whether
/// programs need approval now, asked only when it matters).
pub(crate) fn needs_admin(m: &Element, approving: impl FnOnce() -> bool) -> bool {
    let given = |g: Gate| ROWS.iter().any(|r| r.gate == g && r.given_in(m));
    given(Gate::Admin) || (given(Gate::AdminWhileApproving) && approving())
}

/// A body of a panel session `limited` (opened by a program while programs need
/// approval) may not change: a setting only an administrator may.
pub(crate) fn refused_to_limited(v: &Value) -> bool {
    ROWS.iter()
        .any(|r| r.gate != Gate::Anyone && r.in_json(v).is_some())
}

/// The attributes of `m` taken by `how` (a row's `request` or `site`) as a change.
fn change_from_attrs(m: &Element, how: fn(&Row) -> &ByAttr) -> Change {
    let mut c = Change::default();
    for r in ROWS {
        match how(r) {
            ByAttr::No => {}
            ByAttr::One(take) => {
                if let Some(v) = m.attr(r.attr) {
                    take(&mut c, v);
                }
            }
            ByAttr::Table => {
                if let Some(e) = r.edits_mut(&mut c) {
                    *e = prefixed(m, r.attr);
                }
            }
        }
    }
    c
}

/// A program's request to change settings (`idn-node set`, §N.4.2) as a change; a
/// program rule's name is the caller's to fill.
pub(crate) fn change_from_request(m: &Element) -> Change {
    change_from_attrs(m, |r| &r.request)
}

/// A Site Manager's settings message (§N.11.2) as a change of settings (`from_site`).
pub(crate) fn change_from_message(m: &Element) -> Change {
    Change {
        from_site: true,
        ..change_from_attrs(m, |r| &r.site)
    }
}

/// The panel's settings body (`POST settings`) as a change. `limited`: a session from a
/// token a program asked for while programs need approval: who may use the Node,
/// its LAN password, site and passphrase are refused. A key that is present changes the
/// setting; "" or null clears an optional one, and null leaves any other. A body that isn't
/// an object, or a value of another type than its setting's, is refused, nothing changed.
pub(crate) fn change_from_panel(v: &Value, limited: bool) -> Result<Change, Refusal> {
    if limited && refused_to_limited(v) {
        return Err(Code::NotAllowed.why("this session was opened by a program: approvals, the LAN password, the site and its Site Manager are changed by an administrator's session, or while programs need no approval"));
    }
    if !v.is_object() {
        return Err(Code::BadRequest.why("the settings are an object, a key for each to change"));
    }
    if v.get("clock")
        .is_some_and(|c| !c.is_object() && !c.is_null())
    {
        return Err(Code::BadRequest.why("clock: an object of its settings"));
    }
    let mut c = Change::default();
    for r in ROWS {
        let Some(x) = r.in_json(v) else { continue };
        match &r.panel {
            ByJson::No => {}
            ByJson::One(take) => take(&mut c, x)?,
            ByJson::Table => {
                if let Some(e) = r.edits_mut(&mut c) {
                    *e = json_edits(r.json.unwrap_or_default(), x)?;
                }
            }
        }
    }
    Ok(c)
}

/// The changes from settings `now` to `want` (a settings document read over them), into
/// `c`: every setting the document sets but the LAN password, the PIN and the program
/// rules (taken apart).
pub(crate) fn document_diff(now: &Settings, want: &Settings, c: &mut Change) {
    for r in ROWS {
        if let ByDocument::Diff(diff) = r.document {
            diff(now, want, c);
        }
    }
}

/// The change that puts the settings a site's message names (`named`, by their attributes)
/// from `now` back to those in `to`; the LAN password and the PIN apart (kept as hashes).
pub(crate) fn back_to(now: &Settings, to: &Settings, named: impl Fn(&str) -> bool) -> Change {
    let mut c = Change {
        from_site: true,
        ..Default::default()
    };
    for r in ROWS {
        let ByDocument::Diff(diff) = r.document else {
            continue;
        };
        if matches!(r.kind, Kind::One) {
            if named(r.attr) {
                diff(now, to, &mut c);
            }
            continue;
        }
        diff(now, to, &mut c);
        if let Some(edits) = r.edits_mut(&mut c) {
            edits.retain(|(k, _)| named(&format!("{}{k}", r.attr)));
        }
    }
    c
}

/// The site message's attributes prepared change `p` sets (the active site's pushed
/// values for them give way), but the services switched (kept per service).
pub(crate) fn pushed_keys(p: &Prepared) -> Vec<String> {
    let mut k = Vec::new();
    for r in ROWS {
        match &r.pushed {
            Pushed::No => {}
            Pushed::When(set) => {
                if set(p) {
                    k.push(r.attr.to_owned());
                }
            }
            Pushed::Table => {
                if let Kind::Table { edits, .. } = r.kind {
                    k.extend(edits(&p.c).iter().map(|(x, _)| format!("{}{x}", r.attr)));
                }
            }
        }
    }
    k
}

#[cfg(test)]
mod tests;
