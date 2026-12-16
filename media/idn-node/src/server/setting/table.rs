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

/// The panel's optional text: empty, or not a text, clears it.
fn json_opt(x: &Value) -> Option<String> {
    x.as_str().map(str::to_owned).filter(|x| !x.is_empty())
}

/// A panel switch: only `true` or `false` changes it.
fn json_bool(x: &Value) -> Option<bool> {
    x.as_bool()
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

/// The panel's object of a table's members, each as text (`true`/`false` as on/off, null
/// as empty); not an object: none.
fn json_edits(x: &Value) -> Vec<(String, String)> {
    x.as_object()
        .map(|o| {
            o.iter()
                .map(|(k, x)| {
                    let x = match x {
                        Value::String(t) => t.clone(),
                        Value::Null => String::new(),
                        Value::Bool(b) => if *b { "on" } else { "off" }.to_owned(),
                        other => other.to_string(),
                    };
                    (k.clone(), x)
                })
                .collect()
        })
        .unwrap_or_default()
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
            c.name = x.as_str().map(str::to_owned);
            Ok(())
        }),
        document: ByDocument::Diff(|now, want, c| {
            if want.name != now.name {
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
            c.server = Some(json_opt(x));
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
            c.interface = Some(json_opt(x));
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
            c.passphrase = Some(json_opt(x));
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
            c.require = json_bool(x);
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
            c.lan_password = Some(json_opt(x));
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
            c.panel_pin = x
                .as_str()
                .map(|p| Some(p.to_owned()).filter(|p| !p.is_empty()));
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
            c.auto_site = json_bool(x);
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
            c.keep_awake = json_bool(x);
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
            c.approve_programs = json_bool(x);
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
            c.link_requests = json_bool(x);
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
            let t = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
            let path = t("path");
            c.program = (!path.is_empty()).then(|| (t("action"), path, t("app")));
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
            c.clock = json_bool(x);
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
            c.clock_protocol = x.as_str().and_then(idn_open_protocol::ptp::Protocol::parse);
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
/// setting; "" clears an optional one.
pub(crate) fn change_from_panel(v: &Value, limited: bool) -> Result<Change, String> {
    if limited && refused_to_limited(v) {
        return Err("this session was opened by a program: approvals, the LAN password, the site and its Site Manager are changed by an administrator's session, or while programs need no approval".into());
    }
    let mut c = Change::default();
    for r in ROWS {
        let Some(x) = r.in_json(v) else { continue };
        match &r.panel {
            ByJson::No => {}
            ByJson::One(take) => take(&mut c, x)?,
            ByJson::Table => {
                if let Some(e) = r.edits_mut(&mut c) {
                    *e = json_edits(x);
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
mod tests {
    use super::*;
    use serde_json::json;

    /// Who may change it, as the test writes it.
    fn gate_name(g: Gate) -> &'static str {
        match g {
            Gate::Anyone => "anyone",
            Gate::Admin => "admin",
            Gate::AdminWhileApproving => "admin while approving",
        }
    }

    /// The panel's clock domain and priority: 0 to 255, as a number or its text; empty
    /// leaves the domain and makes the priority automatic; over 255 or not a number refused.
    #[test]
    fn the_panels_clock_numbers_are_0_to_255() {
        let c =
            change_from_panel(&json!({"clock": {"domain": 7, "priority": "200"}}), false).unwrap();
        assert_eq!(
            (c.clock_domain, c.clock_priority),
            (Some(7), Some(Some(200)))
        );
        let c =
            change_from_panel(&json!({"clock": {"domain": "", "priority": null}}), false).unwrap();
        assert_eq!((c.clock_domain, c.clock_priority), (None, Some(None)));
        for bad in [
            json!({"clock": {"domain": 256}}),
            json!({"clock": {"priority": 300}}),
            json!({"clock": {"domain": "x"}}),
        ] {
            assert!(change_from_panel(&bad, false).is_err(), "{bad}");
        }
    }

    /// Every row's names in each notation and who may change it, pinned: a rename or a
    /// gate changed shows up here.
    #[test]
    fn every_setting_keeps_its_names_and_gate() {
        // (attribute, command-line names, JSON, TOML, gate)
        let want: &[(&str, &[&str], Option<&str>, Option<&str>, &str)] = &[
            ("name", &["name"], Some("name"), Some("name"), "anyone"),
            (
                "server",
                &["server"],
                Some("server"),
                Some("server"),
                "admin while approving",
            ),
            (
                "interface",
                &["interface"],
                Some("interface"),
                Some("interface"),
                "anyone",
            ),
            (
                "passphrase",
                &["passphrase"],
                Some("passphrase"),
                None,
                "admin while approving",
            ),
            (
                "require",
                &["require"],
                Some("require"),
                Some("require"),
                "anyone",
            ),
            (
                "lan_password",
                &["lan-password"],
                Some("lan_password"),
                Some("lan_password"),
                "admin while approving",
            ),
            (
                "panel_pin",
                &["panel-pin"],
                Some("panel_pin"),
                Some("panel_pin"),
                "anyone",
            ),
            (
                "panel_site_only",
                &[],
                None,
                Some("panel_site_only"),
                "anyone",
            ),
            ("site_lock", &[], None, Some("site_lock"), "anyone"),
            ("services_off", &[], None, Some("services_off"), "anyone"),
            (
                "auto_site",
                &["auto-site"],
                Some("auto_site"),
                Some("auto_site"),
                "anyone",
            ),
            (
                "keep_awake",
                &[],
                Some("keep_awake"),
                Some("keep_awake"),
                "anyone",
            ),
            (
                "approve_programs",
                &["approve-programs"],
                Some("approve_programs"),
                Some("approve_programs"),
                "admin",
            ),
            (
                "link_requests",
                &["link-requests"],
                Some("link_requests"),
                Some("link_requests"),
                "anyone",
            ),
            (
                "program_allow",
                &["program-allow"],
                Some("program"),
                Some("programs"),
                "admin",
            ),
            ("program_block", &["program-block"], None, None, "admin"),
            ("program_forget", &["program-forget"], None, None, "admin"),
            ("service_on", &["service-on"], None, None, "anyone"),
            ("service_off", &["service-off"], None, None, "anyone"),
            ("service_run", &[], None, None, "anyone"),
            ("service_stop", &[], None, None, "anyone"),
            (
                "clock",
                &["clock"],
                Some("clock/on"),
                Some("clock.on"),
                "anyone",
            ),
            (
                "clock_domain",
                &["clock-domain"],
                Some("clock/domain"),
                Some("clock.domain"),
                "anyone",
            ),
            (
                "clock_protocol",
                &["clock-protocol"],
                Some("clock/protocol"),
                Some("clock.protocol"),
                "anyone",
            ),
            (
                "clock_priority",
                &["clock-priority"],
                Some("clock/priority"),
                Some("clock.priority"),
                "anyone",
            ),
            (
                "audio_rate",
                &["audio-rate"],
                Some("audio_rate"),
                Some("audio_rate"),
                "anyone",
            ),
            (
                "video.",
                &[
                    "video-threads",
                    "video-parallel-decode",
                    "video-encoding",
                    "video-decoding",
                    "video-ndi",
                    "video-precision",
                    "video-processor",
                    "video-format",
                ],
                Some("video"),
                Some("video"),
                "anyone",
            ),
            (
                "audio.",
                &[
                    "audio-mic",
                    "audio-mic-name",
                    "audio-mic-device",
                    "audio-apps",
                    "audio-speaker",
                    "audio-speaker-name",
                    "audio-x32",
                    "audio-x32-name",
                ],
                Some("audio"),
                Some("audio"),
                "anyone",
            ),
            (
                "capture.",
                &["capture-screens", "capture-webcams"],
                Some("capture"),
                Some("capture"),
                "anyone",
            ),
            (
                "sitelink.",
                &[
                    "sitelink-mode",
                    "sitelink-limit",
                    "sitelink-groups",
                    "sitelink-sound",
                ],
                Some("sitelink"),
                Some("sitelink"),
                "anyone",
            ),
            (
                "aes67.",
                &["aes67-sends", "aes67-recvs"],
                Some("aes67"),
                Some("aes67"),
                "anyone",
            ),
            (
                "listen.",
                &[
                    "listen-channels",
                    "listen-port",
                    "listen-title",
                    "listen-kbps",
                ],
                Some("listen"),
                Some("listen"),
                "anyone",
            ),
            ("data.", &[], Some("data"), Some("data"), "anyone"),
            ("omt.", &[], Some("omt"), Some("omt"), "anyone"),
            (
                "captions.",
                &[],
                Some("captions"),
                Some("captions"),
                "anyone",
            ),
            (
                "netaudio.",
                &[
                    "netaudio-on",
                    "netaudio-device",
                    "netaudio-channels",
                    "netaudio-latency",
                    "netaudio-receivers-latency",
                    "netaudio-interface",
                    "netaudio-desk",
                    "netaudio-read-only",
                    "netaudio-desk-name",
                    "netaudio-desk-block",
                    "netaudio-desk-outputs",
                ],
                Some("netaudio"),
                Some("netaudio"),
                "anyone",
            ),
            (
                "routers.",
                &["routers", "route"],
                Some("routers"),
                Some("routers"),
                "anyone",
            ),
            (
                "sitemanager.",
                &[
                    "sitemanager-on",
                    "sitemanager-port",
                    "sitemanager-http-port",
                    "sitemanager-quic-port",
                    "sitemanager-password",
                ],
                Some("sitemanager"),
                Some("sitemanager"),
                "admin",
            ),
            (
                "apps.",
                &[
                    "apps-switcher",
                    "apps-mixer",
                    "apps-display",
                    "apps-display-boot",
                ],
                Some("apps"),
                Some("apps"),
                "anyone",
            ),
            (
                "sites.",
                &["sites-auto-switch", "sites-switch-after", "sites-max"],
                Some("sites"),
                Some("sites"),
                "anyone",
            ),
        ];
        let have: Vec<(&str, Vec<&str>, Option<&str>, Option<&str>, &str)> = ROWS
            .iter()
            .map(|r| {
                (
                    r.attr,
                    r.cli.iter().map(|(n, _)| *n).collect(),
                    r.json,
                    r.toml,
                    gate_name(r.gate),
                )
            })
            .collect();
        let want: Vec<(&str, Vec<&str>, Option<&str>, Option<&str>, &str)> = want
            .iter()
            .map(|(a, c, j, t, g)| (*a, c.to_vec(), *j, *t, *g))
            .collect();
        assert_eq!(have, want);
        // A single setting's command-line name sends its attribute; a table's, a member.
        for r in ROWS {
            for (_, a) in r.cli {
                match r.kind {
                    Kind::One => assert_eq!(*a, r.attr),
                    Kind::Table { .. } => assert!(a.starts_with(r.attr), "{a}"),
                }
            }
        }
    }

    /// No name is used twice in one notation.
    #[test]
    fn no_name_twice() {
        let mut seen = std::collections::BTreeSet::new();
        for (n, _) in ROWS.iter().flat_map(|r| r.cli.iter()) {
            assert!(seen.insert(format!("cli {n}")), "cli {n}");
        }
        for r in ROWS {
            assert!(seen.insert(format!("attr {}", r.attr)), "attr {}", r.attr);
            if let Some(j) = r.json {
                assert!(seen.insert(format!("json {j}")), "json {j}");
            }
            if let Some(t) = r.toml {
                assert!(seen.insert(format!("toml {t}")), "toml {t}");
            }
        }
    }

    /// Every name the command line took before the table still sends the same attribute,
    /// and no other is taken.
    #[test]
    fn the_command_line_names_are_the_old_ones() {
        let old: &[(&str, &str)] = &[
            ("name", "name"),
            ("server", "server"),
            ("interface", "interface"),
            ("require", "require"),
            ("passphrase", "passphrase"),
            ("clock", "clock"),
            ("lan-password", "lan_password"),
            ("auto-site", "auto_site"),
            ("video-threads", "video.threads"),
            ("video-parallel-decode", "video.parallel_decode"),
            ("video-encoding", "video.encoding"),
            ("video-decoding", "video.decoding"),
            ("video-ndi", "video.ndi"),
            ("video-precision", "video.precision"),
            ("video-processor", "video.processor"),
            ("video-format", "video.format"),
            ("audio-mic", "audio.mic"),
            ("audio-mic-name", "audio.mic_name"),
            ("audio-mic-device", "audio.mic_device"),
            ("audio-apps", "audio.apps"),
            ("audio-speaker", "audio.speaker"),
            ("audio-speaker-name", "audio.speaker_name"),
            ("audio-x32", "audio.x32"),
            ("audio-x32-name", "audio.x32_name"),
            ("approve-programs", "approve_programs"),
            ("link-requests", "link_requests"),
            ("program-allow", "program_allow"),
            ("program-block", "program_block"),
            ("program-forget", "program_forget"),
            ("capture-screens", "capture.screens"),
            ("capture-webcams", "capture.webcams"),
            ("sitelink-mode", "sitelink.mode"),
            ("sitelink-limit", "sitelink.limit"),
            ("sitelink-groups", "sitelink.groups"),
            ("sitelink-sound", "sitelink.sound"),
            ("aes67-sends", "aes67.sends"),
            ("aes67-recvs", "aes67.recvs"),
            ("listen-channels", "listen.channels"),
            ("listen-port", "listen.port"),
            ("listen-title", "listen.title"),
            ("listen-kbps", "listen.kbps"),
            ("routers", "routers.list"),
            ("route", "routers.route"),
            ("sitemanager-on", "sitemanager.on"),
            ("sitemanager-port", "sitemanager.port"),
            ("sitemanager-http-port", "sitemanager.http_port"),
            ("sitemanager-quic-port", "sitemanager.quic_port"),
            ("sitemanager-password", "sitemanager.password"),
            ("netaudio-on", "netaudio.on"),
            ("netaudio-device", "netaudio.device"),
            ("netaudio-channels", "netaudio.channels"),
            ("netaudio-latency", "netaudio.latency"),
            ("netaudio-receivers-latency", "netaudio.receivers_latency"),
            ("netaudio-interface", "netaudio.interface"),
            ("netaudio-desk", "netaudio.desk"),
            ("netaudio-read-only", "netaudio.read_only"),
            ("netaudio-desk-name", "netaudio.desk_name"),
            ("netaudio-desk-block", "netaudio.desk_block"),
            ("netaudio-desk-outputs", "netaudio.desk_outputs"),
            ("apps-switcher", "apps.switcher"),
            ("apps-mixer", "apps.mixer"),
            ("apps-display", "apps.display"),
            ("apps-display-boot", "apps.display_boot"),
            ("panel-pin", "panel_pin"),
            ("service-on", "service_on"),
            ("service-off", "service_off"),
            ("clock-domain", "clock_domain"),
            ("clock-protocol", "clock_protocol"),
            ("audio-rate", "audio_rate"),
            ("clock-priority", "clock_priority"),
            ("sites-auto-switch", "sites.auto_switch"),
            ("sites-switch-after", "sites.switch_after"),
            ("sites-max", "sites.max"),
        ];
        for (cli, attr) in old {
            assert_eq!(cli_setting(cli), Some(*attr), "{cli}");
        }
        assert_eq!(ROWS.iter().map(|r| r.cli.len()).sum::<usize>(), old.len());
        assert_eq!(cli_setting("video.threads"), None);
        assert_eq!(cli_setting("confirm"), None);
    }

    /// The settings only an administrator may change are those both old lists named: a
    /// program's request (setting.rs `req_set`) and a panel session a program opened
    /// (panel/changes.rs).
    #[test]
    fn the_administrators_settings_are_the_old_ones() {
        let admin: Vec<&str> = ROWS
            .iter()
            .filter(|r| r.gate == Gate::Admin)
            .map(|r| r.attr)
            .collect();
        assert_eq!(
            admin,
            [
                "approve_programs",
                "program_allow",
                "program_block",
                "program_forget",
                "sitemanager."
            ]
        );
        let approving: Vec<&str> = ROWS
            .iter()
            .filter(|r| r.gate == Gate::AdminWhileApproving)
            .map(|r| r.attr)
            .collect();
        assert_eq!(approving, ["server", "passphrase", "lan_password"]);
        let panel: std::collections::BTreeSet<&str> = ROWS
            .iter()
            .filter(|r| r.gate != Gate::Anyone)
            .filter_map(|r| r.json)
            .collect();
        assert_eq!(
            panel,
            std::collections::BTreeSet::from([
                "approve_programs",
                "program",
                "lan_password",
                "passphrase",
                "server",
                "sitemanager",
            ])
        );
        // A request: as the old check read it.
        let m = |k: &str| Element::new("set").with_attr(k, "x");
        for k in [
            "approve_programs",
            "program_allow",
            "program_block",
            "program_forget",
        ] {
            assert!(needs_admin(&m(k), || false), "{k}");
        }
        assert!(needs_admin(&m("sitemanager.password"), || false));
        assert!(needs_admin(&m("sitemanager.on"), || false));
        for k in ["lan_password", "passphrase", "server"] {
            assert!(!needs_admin(&m(k), || false), "{k}");
            assert!(needs_admin(&m(k), || true), "{k}");
        }
        for k in [
            "name",
            "panel_pin",
            "require",
            "video.threads",
            "sites.max",
            "service_on",
        ] {
            assert!(!needs_admin(&m(k), || true), "{k}");
        }
        // A limited panel session: each of the six refused, the rest taken.
        for k in [
            "approve_programs",
            "program",
            "lan_password",
            "passphrase",
            "server",
            "sitemanager",
        ] {
            let mut v = json!({});
            v[k] = json!(null);
            assert!(change_from_panel(&v, true).is_err(), "{k}");
        }
        assert!(change_from_panel(&json!({"name": "A", "clock": {"on": true}}), true).is_ok());
    }

    /// Every field of a change is reached by the table or named here as set elsewhere: a
    /// field added to `Change` fails to build this test until it is placed.
    #[test]
    fn every_field_of_a_change_has_its_place() {
        let Change {
            name: _,              // name
            approve_programs: _,  // approve_programs
            link_requests: _,     // link_requests
            program: _,           // program_allow, program_block, program_forget
            server: _,            // server
            interface: _,         // interface
            passphrase: _,        // passphrase
            require: _,           // require
            lan_password: _,      // lan_password (in clear)
            lan_password_hash: _, // lan_password (the Site Manager's)
            panel_pin: _,         // panel_pin (in clear)
            panel_pin_hash: _,    // panel_pin (the Site Manager's)
            panel_site_only: _,   // panel_site_only
            from_site: _,         // not a setting: who made the change
            site_lock: _,         // site_lock
            services_off: _,      // services_off
            auto_site: _,         // auto_site
            video: _,
            audio: _,
            capture: _,
            sitelink: _,
            aes67: _,
            listen: _,
            data: _,
            omt: _,
            captions: _,
            netaudio: _,
            routers: _,
            sitemanager: _,
            apps: _,
            sites: _,          // the tables, by prefix
            service: _,        // service_on, service_off
            service_now: _,    // service_run, service_stop
            service_auto: _,   // the panel's service command (panel/commands.rs), not a setting
            keep_awake: _,     // keep_awake
            clock: _,          // clock
            clock_domain: _,   // clock_domain
            clock_protocol: _, // clock_protocol
            clock_priority: _, // clock_priority
            audio_rate: _,     // audio_rate
        } = Change::default();
    }

    /// Every setting a site's message takes is dropped from its pushed values by a change
    /// made here, but the lock (a change here never carries it) and the services (kept
    /// per service).
    #[test]
    fn what_a_site_pushes_a_change_here_takes_over() {
        for r in ROWS {
            let from_site = !matches!(r.site, ByAttr::No);
            let pushed = !matches!(r.pushed, Pushed::No);
            let apart = ["site_lock", "service_on", "service_off"].contains(&r.attr);
            assert_eq!(from_site && !apart, pushed, "{}", r.attr);
        }
    }

    /// Every key of the settings document the Node owns is a row's, or one the document
    /// can't change.
    #[test]
    fn every_document_key_has_a_row() {
        let tops: std::collections::BTreeSet<&str> = ROWS
            .iter()
            .filter_map(|r| r.toml)
            .map(|t| t.split('.').next().unwrap_or(t))
            .chain(NODE_FIXED_KEYS)
            .collect();
        let keys: std::collections::BTreeSet<&str> = NODE_KEYS.into_iter().collect();
        assert_eq!(tops, keys);
        // A row with a document key and no difference of its own is fixed or taken apart.
        for r in ROWS {
            if let (Some(t), ByDocument::No) = (r.toml, &r.document) {
                assert!(
                    NODE_FIXED_KEYS.contains(&t)
                        || ["lan_password", "panel_pin", "programs"].contains(&t),
                    "{t}"
                );
            }
        }
    }

    // The five places as they were before the table (2026-12-09), kept to compare with.

    fn old_prefixed(m: &Element, prefix: &str) -> Vec<(String, String)> {
        m.attrs
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(prefix)?.to_owned(), v.clone())))
            .collect()
    }

    fn old_service(m: &Element, on: &str, off: &str) -> Option<(String, bool)> {
        m.attr(on)
            .map(|id| (id.to_owned(), true))
            .or_else(|| m.attr(off).map(|id| (id.to_owned(), false)))
    }

    fn old_from_message(m: &Element) -> Change {
        Change {
            name: m.attr("name").map(str::to_owned),
            interface: m
                .attr("interface")
                .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
            require: m
                .attr("require")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            lan_password_hash: m
                .attr("lan_password")
                .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
            panel_pin_hash: m
                .attr("panel_pin")
                .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty())),
            panel_site_only: m
                .attr("panel_site_only")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            from_site: true,
            site_lock: m
                .attr("site_lock")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            services_off: m.attr("services_off").map(str::to_owned),
            approve_programs: m
                .attr("approve_programs")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            video: old_prefixed(m, "video."),
            audio: old_prefixed(m, "audio."),
            capture: old_prefixed(m, "capture."),
            sitelink: old_prefixed(m, "sitelink."),
            aes67: old_prefixed(m, "aes67."),
            listen: old_prefixed(m, "listen."),
            data: old_prefixed(m, "data."),
            omt: old_prefixed(m, "omt."),
            captions: old_prefixed(m, "captions."),
            netaudio: old_prefixed(m, "netaudio."),
            routers: old_prefixed(m, "routers."),
            sitemanager: Vec::new(),
            apps: old_prefixed(m, "apps."),
            service: old_service(m, "service_on", "service_off"),
            clock: m.attr("clock").map(|v| !idn_common::switches::says_off(v)),
            clock_domain: m.attr("clock_domain").and_then(|v| v.parse().ok()),
            clock_protocol: m
                .attr("clock_protocol")
                .and_then(idn_open_protocol::ptp::Protocol::parse),
            clock_priority: m.attr("clock_priority").map(|v| v.parse().ok()),
            audio_rate: m
                .attr("audio_rate")
                .map(idn_open_protocol::node::rate::parse),
            ..Default::default()
        }
    }

    fn old_from_request(m: &Element) -> Change {
        let opt = |k: &str| {
            m.attr(k)
                .map(|v| Some(v.to_owned()).filter(|v| !v.is_empty()))
        };
        Change {
            name: m.attr("name").map(str::to_owned),
            server: opt("server"),
            interface: opt("interface"),
            passphrase: opt("passphrase"),
            require: m
                .attr("require")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            lan_password: opt("lan_password"),
            lan_password_hash: None,
            panel_pin: m.attr("panel_pin").map(|v| Some(v.to_owned())),
            panel_pin_hash: None,
            panel_site_only: None,
            from_site: false,
            site_lock: None,
            services_off: None,
            auto_site: m
                .attr("auto_site")
                .map(|v| !idn_common::switches::says_off(v)),
            video: old_prefixed(m, "video."),
            audio: old_prefixed(m, "audio."),
            capture: old_prefixed(m, "capture."),
            sitelink: old_prefixed(m, "sitelink."),
            aes67: old_prefixed(m, "aes67."),
            listen: old_prefixed(m, "listen."),
            data: old_prefixed(m, "data."),
            omt: old_prefixed(m, "omt."),
            captions: old_prefixed(m, "captions."),
            netaudio: old_prefixed(m, "netaudio."),
            routers: old_prefixed(m, "routers."),
            sitemanager: old_prefixed(m, "sitemanager."),
            apps: old_prefixed(m, "apps."),
            sites: old_prefixed(m, "sites."),
            service: old_service(m, "service_on", "service_off"),
            service_now: old_service(m, "service_run", "service_stop"),
            service_auto: None,
            keep_awake: None,
            clock: m.attr("clock").map(|v| !idn_common::switches::says_off(v)),
            clock_domain: m.attr("clock_domain").and_then(|v| v.parse().ok()),
            clock_protocol: m
                .attr("clock_protocol")
                .and_then(idn_open_protocol::ptp::Protocol::parse),
            clock_priority: m.attr("clock_priority").map(|v| v.parse().ok()),
            audio_rate: m
                .attr("audio_rate")
                .map(idn_open_protocol::node::rate::parse),
            approve_programs: m
                .attr("approve_programs")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            link_requests: m
                .attr("link_requests")
                .map(|v| idn_common::text::parse_on_off(v) == Some(true)),
            // (The program's name is filled by the caller in both.)
            program: ["allow", "block", "forget"].iter().find_map(|a| {
                let path = m.attr(&format!("program_{a}"))?;
                Some((a.to_string(), path.to_owned(), String::new()))
            }),
        }
    }

    fn old_from_panel(v: &Value) -> Result<Change, String> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let opt = |k: &str| {
            v.get(k)
                .map(|x| x.as_str().map(str::to_owned).filter(|x| !x.is_empty()))
        };
        let edits = |k: &str| -> Vec<(String, String)> {
            v.get(k)
                .and_then(Value::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, x)| {
                            let x = match x {
                                Value::String(t) => t.clone(),
                                Value::Null => String::new(),
                                Value::Bool(b) => if *b { "on" } else { "off" }.to_owned(),
                                other => other.to_string(),
                            };
                            (k.clone(), x)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        // The clock's numbers: 0 to 255 (or its text), null or empty none, else refused
        // (before the rate, as the table's rows come).
        let byte = |p: &str, what: &str| -> Result<Option<Option<u8>>, String> {
            let Some(x) = v.pointer(p) else {
                return Ok(None);
            };
            let n = match x {
                Value::Null => return Ok(Some(None)),
                Value::String(t) if t.trim().is_empty() => return Ok(Some(None)),
                Value::String(t) => t.trim().parse::<u64>().ok(),
                Value::Number(n) => n.as_u64(),
                _ => None,
            };
            match n.and_then(|n| u8::try_from(n).ok()) {
                Some(b) => Ok(Some(Some(b))),
                None => Err(format!("{what}: a number from 0 to 255")),
            }
        };
        let clock_domain = byte("/clock/domain", "clock domain")?.flatten();
        let clock_protocol = v
            .pointer("/clock/protocol")
            .and_then(Value::as_str)
            .and_then(idn_open_protocol::ptp::Protocol::parse);
        let clock_priority = byte("/clock/priority", "clock priority")?;
        let audio_rate = match v.get("audio_rate") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(t)) if t.trim().is_empty() => Some(None),
            Some(r) => {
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
                        return Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)".into());
                    }
                }
            }
        };
        Ok(Change {
            name: s("name"),
            server: opt("server"),
            interface: opt("interface"),
            passphrase: opt("passphrase"),
            require: v.get("require").and_then(Value::as_bool),
            lan_password: opt("lan_password"),
            panel_pin: v
                .get("panel_pin")
                .and_then(Value::as_str)
                .map(|p| Some(p.to_owned()).filter(|p| !p.is_empty())),
            auto_site: v.get("auto_site").and_then(Value::as_bool),
            video: edits("video"),
            audio: edits("audio"),
            capture: edits("capture"),
            sitelink: edits("sitelink"),
            aes67: edits("aes67"),
            listen: edits("listen"),
            data: edits("data"),
            omt: edits("omt"),
            captions: edits("captions"),
            netaudio: edits("netaudio"),
            routers: edits("routers"),
            sitemanager: edits("sitemanager"),
            apps: edits("apps"),
            sites: edits("sites"),
            keep_awake: v.get("keep_awake").and_then(Value::as_bool),
            clock: v.pointer("/clock/on").and_then(Value::as_bool),
            clock_domain,
            clock_protocol,
            clock_priority,
            audio_rate,
            approve_programs: v.get("approve_programs").and_then(Value::as_bool),
            link_requests: v.get("link_requests").and_then(Value::as_bool),
            program: v.get("program").and_then(|p| {
                let t = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
                let path = t("path");
                (!path.is_empty()).then(|| (t("action"), path, t("app")))
            }),
            ..Default::default()
        })
    }

    fn old_document_diff(now: &Settings, want: &Settings) -> Change {
        let mut c = Change::default();
        if want.name != now.name {
            c.name = Some(want.name.clone());
        }
        if want.server != now.server {
            c.server = Some(want.server.clone());
        }
        if want.interface != now.interface {
            c.interface = Some(want.interface.clone());
        }
        c.require = flag(now.require, want.require);
        c.auto_site = flag(now.auto_site, want.auto_site);
        c.keep_awake = flag(now.keep_awake, want.keep_awake);
        c.approve_programs = flag(now.approve_programs, want.approve_programs);
        c.link_requests = flag(now.link_requests, want.link_requests);
        if want.audio_rate != now.audio_rate {
            c.audio_rate = Some(want.audio_rate);
        }
        if want.services_off != now.services_off {
            c.services_off = Some(want.services_off.text());
        }
        c.clock = flag(now.clock.on, want.clock.on);
        if want.clock.domain != now.clock.domain {
            c.clock_domain = Some(want.clock.domain);
        }
        if want.clock.protocol != now.clock.protocol {
            c.clock_protocol = Some(want.clock.protocol);
        }
        if want.clock.priority1 != now.clock.priority1 {
            c.clock_priority = Some(want.clock.priority1);
        }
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
        use idn_node_support::bridges as br;
        c.video = table_edits(
            &now.video,
            &want.video,
            &idn_open_protocol::node::video::KEYS,
        );
        c.audio = table_edits(&now.audio, &want.audio, &br::AUDIO_KEYS);
        c.capture = table_edits(&now.capture, &want.capture, &["screens", "webcams"]);
        c.sitelink = table_edits(&now.sitelink, &want.sitelink, &br::SITELINK_KEYS);
        c.aes67 = table_edits(&now.aes67, &want.aes67, &br::AES67_KEYS);
        c.listen = table_edits(&now.listen, &want.listen, &br::LISTEN_KEYS);
        c.data = table_edits(&now.data, &want.data, &br::DATA_KEYS);
        c.omt = table_edits(&now.omt, &want.omt, &br::OMT_KEYS);
        c.captions = table_edits(&now.captions, &want.captions, &br::CAPTIONS_KEYS);
        c.netaudio = table_edits(&now.netaudio, &want.netaudio, &br::NETAUDIO_KEYS);
        c.routers = table_edits(&now.routers, &want.routers, &br::ROUTERS_KEYS);
        c.sitemanager = table_edits(&now.sitemanager, &want.sitemanager, &br::SITE_MANAGER_KEYS);
        c.apps = table_edits(&now.apps, &want.apps, &br::APPS_KEYS);
        c
    }

    fn old_keys(p: &Prepared) -> Vec<String> {
        let c = &p.c;
        let mut k: Vec<String> = Vec::new();
        let mut one = |on: bool, name: &str| {
            if on {
                k.push(name.to_owned());
            }
        };
        one(c.name.is_some(), "name");
        one(c.interface.is_some(), "interface");
        one(c.require.is_some(), "require");
        one(p.lan_hash.is_some(), "lan_password");
        one(p.pin_hash.is_some(), "panel_pin");
        one(c.panel_site_only.is_some(), "panel_site_only");
        one(c.services_off.is_some(), "services_off");
        one(c.approve_programs.is_some(), "approve_programs");
        one(c.clock.is_some(), "clock");
        one(c.clock_domain.is_some(), "clock_domain");
        one(c.clock_protocol.is_some(), "clock_protocol");
        one(c.clock_priority.is_some(), "clock_priority");
        one(c.audio_rate.is_some(), "audio_rate");
        for (prefix, edits) in [
            ("video.", &c.video),
            ("audio.", &c.audio),
            ("capture.", &c.capture),
            ("sitelink.", &c.sitelink),
            ("aes67.", &c.aes67),
            ("listen.", &c.listen),
            ("data.", &c.data),
            ("omt.", &c.omt),
            ("captions.", &c.captions),
            ("netaudio.", &c.netaudio),
            ("routers.", &c.routers),
            ("apps.", &c.apps),
        ] {
            k.extend(edits.iter().map(|(x, _)| format!("{prefix}{x}")));
        }
        k
    }

    /// Every attribute any notation knows, with a value, in a mixed order.
    fn every_attr(values: &[&str]) -> Vec<Element> {
        let mut names: Vec<String> = Vec::new();
        for r in ROWS {
            match r.kind {
                Kind::One => names.push(r.attr.to_owned()),
                Kind::Table { .. } => {
                    names.extend(r.cli.iter().map(|(_, a)| (*a).to_owned()));
                    names.push(format!("{}unknown", r.attr));
                }
            }
        }
        for extra in [
            "data.on",
            "omt.sends",
            "captions.on",
            "id",
            "confirm",
            "nonsense",
        ] {
            names.push(extra.to_owned());
        }
        values
            .iter()
            .map(|v| {
                names
                    .iter()
                    .fold(Element::new("set"), |e, k| e.with_attr(k, v))
            })
            .collect()
    }

    /// Values to try each attribute with: empty, switches either way, numbers, rates,
    /// protocols and words that are none of them.
    const VALUES: [&str; 12] = [
        "", "true", "false", "on", "off", "4", "300", "48000", "v1", "both", "maybe", "-",
    ];

    /// A request and a site's message, every attribute given with each value, and with
    /// each attribute alone: the same change as before the table.
    #[test]
    fn requests_and_messages_make_the_old_changes() {
        let mut ms = every_attr(&VALUES);
        for r in ROWS {
            for v in VALUES {
                let k = match r.kind {
                    Kind::One => r.attr.to_owned(),
                    Kind::Table { .. } => format!("{}x", r.attr),
                };
                ms.push(Element::new("set").with_attr(&k, v));
            }
        }
        // Two program actions, two service switches: the first in the old order wins.
        ms.push(
            Element::new("set")
                .with_attr("program_forget", "/a")
                .with_attr("program_block", "/b"),
        );
        ms.push(
            Element::new("set")
                .with_attr("service_off", "mic")
                .with_attr("service_on", "speaker")
                .with_attr("service_stop", "x")
                .with_attr("service_run", "y"),
        );
        for m in &ms {
            assert_eq!(
                format!("{:?}", change_from_request(m)),
                format!("{:?}", old_from_request(m)),
                "request {}",
                m.to_xml()
            );
            assert_eq!(
                format!("{:?}", change_from_message(m)),
                format!("{:?}", old_from_message(m)),
                "message {}",
                m.to_xml()
            );
        }
    }

    /// The panel's bodies: each key with each kind of value, all of them at once, and the
    /// refused rate: the same change (or error) as before the table.
    #[test]
    fn panel_bodies_make_the_old_changes() {
        let values = [
            json!(null),
            json!(""),
            json!("text"),
            json!(true),
            json!(false),
            json!(7),
            json!(48000),
            json!(300),
            json!("96000"),
            json!("v1"),
            json!({"threads": 4, "mic": true, "x": null, "y": "t"}),
            json!({"action": "block", "path": "/p", "app": "A"}),
            json!({"path": ""}),
            json!([1, 2]),
        ];
        let keys = [
            "name",
            "server",
            "interface",
            "passphrase",
            "require",
            "lan_password",
            "panel_pin",
            "panel_site_only",
            "site_lock",
            "auto_site",
            "keep_awake",
            "video",
            "audio",
            "capture",
            "sitelink",
            "aes67",
            "listen",
            "data",
            "omt",
            "captions",
            "netaudio",
            "routers",
            "sitemanager",
            "apps",
            "sites",
            "audio_rate",
            "approve_programs",
            "link_requests",
            "program",
            "service",
        ];
        let clock_keys = ["on", "domain", "protocol", "priority"];
        let mut bodies = vec![json!({}), json!([]), json!("x"), json!({"clock": 3})];
        for x in &values {
            let mut all = json!({});
            let mut clock = json!({});
            for k in keys {
                let mut one = json!({});
                one[k] = x.clone();
                bodies.push(one);
                all[k] = x.clone();
            }
            for k in clock_keys {
                let mut one = json!({"clock": {}});
                one["clock"][k] = x.clone();
                bodies.push(one);
                clock[k] = x.clone();
            }
            all["clock"] = clock;
            bodies.push(all);
        }
        for b in &bodies {
            let new = change_from_panel(b, false).map(|c| format!("{c:?}"));
            let old = old_from_panel(b).map(|c| format!("{c:?}"));
            assert_eq!(new, old, "{b}");
        }
    }

    /// A settings document's difference: every setting changed, and none.
    #[test]
    fn a_documents_difference_is_the_old_one() {
        let now = Settings::defaults();
        let mut want = now.clone();
        want.name = "OTHER".into();
        want.server = Some("10.0.0.5:29202".into());
        want.interface = Some("10.0.0.9".into());
        want.require = !now.require;
        want.auto_site = !now.auto_site;
        want.keep_awake = !now.keep_awake;
        want.approve_programs = !now.approve_programs;
        want.link_requests = !now.link_requests;
        want.audio_rate = Some(96_000);
        want.services_off = ServicesOff::parse("mic");
        want.clock.on = !now.clock.on;
        want.clock.domain = 9;
        want.clock.protocol = idn_open_protocol::ptp::Protocol::V1;
        want.clock.priority1 = Some(3);
        want.sites.auto_switch = !now.sites.auto_switch;
        want.sites.switch_after = 600;
        want.sites.max = 3;
        want.video.threads = Some(4);
        want.audio.mic = true;
        want.data.on = true;
        want.apps.mixer = true;
        want.sitemanager.on = true;
        for (a, b) in [(&now, &want), (&want, &now), (&now, &now)] {
            let mut c = Change::default();
            document_diff(a, b, &mut c);
            assert_eq!(format!("{c:?}"), format!("{:?}", old_document_diff(a, b)));
        }
    }

    /// The pushed values a change made here drops: the same keys as before the table.
    #[test]
    fn a_change_here_drops_the_old_keys() {
        let now = Settings::defaults();
        let hash = idn_web::hash_password("eight888").unwrap();
        let c = Change {
            lan_password_hash: Some(Some(hash.clone())),
            panel_pin_hash: Some(Some(hash)),
            from_site: true,
            ..change_from_message(&every_attr(&["4"])[0])
        };
        let p = Prepared::new(c, &now).unwrap();
        assert_eq!(pushed_keys(&p), old_keys(&p));
        assert!(pushed_keys(&p).contains(&"video.threads".to_owned()));
        let none = Prepared::new(Change::default(), &now).unwrap();
        assert_eq!(pushed_keys(&none), old_keys(&none));
        assert!(pushed_keys(&none).is_empty());
    }

    /// The values refused before anything is done: as the two old checks said.
    #[test]
    fn the_old_values_are_refused() {
        let m = |k: &str, v: &str| Element::new("set").with_attr(k, v);
        assert_eq!(
            refused(&m("clock_protocol", "v3")),
            Err("clock_protocol: auto, v2, v1 or both")
        );
        assert_eq!(refused(&m("clock_protocol", "both")), Ok(()));
        assert_eq!(
            refused(&m("audio_rate", "22050")),
            Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)")
        );
        assert_eq!(refused(&m("audio_rate", "")), Ok(()));
        assert_eq!(refused(&m("audio_rate", "48000")), Ok(()));
        // Both wrong: the protocol's answer first.
        let both = m("audio_rate", "1").with_attr("clock_protocol", "x");
        assert_eq!(refused(&both), Err("clock_protocol: auto, v2, v1 or both"));
    }
}
