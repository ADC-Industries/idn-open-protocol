//! IDN's MQTT topics (idn-site-manager.md §SM.6): every `idn/…` path is made and read
//! here. A machine's own are `idn/<machine>/…` ([`status`], [`value`], [`message`], …;
//! `machine` is its topic level), the Site Manager's `idn/site/…`; what a client publishes
//! for the Site Manager to act on is read by [`act`].
//!
//! And how a name is written as one level of a topic. Two rules, for two kinds of name:
//!
//! - [`level`]: a name kept as it is written (a Voice channel's, a service's or file's a
//!   Node reports the health of, a value's): only what can't be in a level is escaped.
//! - [`machine_level`]: a machine's own level (`idn/<machine>/…`):
//!   short, lower-case ASCII, the same however the machine's name is typed.
//! - [`unique_machine_level`]: the same, told apart from the machines a site already has,
//!   so no two of them share a topic.
//!
//! Neither is ever the first level of a topic (IDN's start `idn/`, `messages/`, `health/`),
//! so a name starting with `$` needs nothing.

use std::borrow::Cow;

/// The site's event topic (idn-site-manager.md §SM.6.2): one JSON object per event in
/// one schema (the audit, enrolments, dead letters…), written by the Site Manager alone.
pub const SITE_EVENTS: &str = "idn/site/events";
/// The site's machines, retained: `[{"name", "topic", "fingerprint", "kind", "online"}]`.
pub const SITE_MACHINES: &str = "idn/site/machines";
/// How many items the site's applications refused, retained: `{"open", "dropped"}`.
pub const SITE_DEAD_LETTERS: &str = "idn/site/dead-letters";
/// On a Node's own broker: a file the Site Manager sent has come.
pub const LOCAL_FILE: &str = "idn/local/file";
/// The filter for every machine's [`report`].
pub const REPORTS: &str = "idn/+/report";
/// The value a Node sends of where its update is (`{"state", "version", "error", …}`;
/// idn-site-manager.md §SM.9.3), as a machine's topic `idn/<machine>/v/node/update`.
pub const NODE_UPDATE: &str = "node/update";
/// The value naming the product a machine runs, its carrier (`{"product"}`, empty: none;
/// idn-site-manager.md §SM.9.3, idn-node.md), sent whenever it changes.
pub const NODE_CARRIER: &str = "node/carrier";

/// Voice's topic `rest` (`presence`, `cmd/message`, …): `idn/site/voice/<rest>`.
pub fn site_voice(rest: &str) -> String {
    format!("idn/site/voice/{rest}")
}

/// Whether a machine is connected, and its details (retained): `idn/<machine>/status`.
pub fn status(machine: &str) -> String {
    format!("idn/{machine}/status")
}

/// A machine as the machine list shows it (retained): `idn/<machine>/report`.
pub fn report(machine: &str) -> String {
    format!("idn/{machine}/report")
}

/// The machine whose [`report`] `topic` is; `None` for any other topic (the Site
/// Manager's own level is no machine).
pub fn report_of(topic: &str) -> Option<&str> {
    topic
        .strip_prefix("idn/")?
        .strip_suffix("/report")
        .filter(|m| !m.is_empty() && *m != "site")
}

/// A machine's newest value `point` (its name as topic levels; retained):
/// `idn/<machine>/v/<point>`. With the start of a name, the start of those values' topics.
pub fn value(machine: &str, point: &str) -> String {
    format!("idn/{machine}/v/{point}")
}

/// The filter for all of a machine's values.
pub fn values(machine: &str) -> String {
    value(machine, "#")
}

/// The machine and the value's name of a [`value`]'s topic; `None` for any other topic.
pub fn value_of(topic: &str) -> Option<(&str, &str)> {
    let (machine, rest) = topic.strip_prefix("idn/")?.split_once('/')?;
    Some((machine, rest.strip_prefix("v/")?))
}

/// A message a machine sent: `idn/<machine>/m/<type>`.
pub fn message(machine: &str, kind: &str) -> String {
    format!("idn/{machine}/m/{kind}")
}

/// A file a machine sent: `idn/<machine>/f/<type>`.
pub fn file(machine: &str, kind: &str) -> String {
    format!("idn/{machine}/f/{kind}")
}

/// A message of a machine's own broker, bridged up: `idn/<machine>/local/<topic>`.
pub fn local(machine: &str, topic: &str) -> String {
    format!("idn/{machine}/local/{topic}")
}

/// A machine's request to the application: `idn/<machine>/req/<type>`.
pub fn request(machine: &str, kind: &str) -> String {
    format!("idn/{machine}/req/{kind}")
}

/// Where a machine's request `id` is answered: `idn/<machine>/res/<id>` (read by [`act`]).
pub fn response(machine: &str, id: &str) -> String {
    format!("idn/{machine}/res/{id}")
}

/// Whether only the Site Manager writes `topic`: its own, what machines sent, their status
/// and reports.
pub fn reserved(topic: &str) -> bool {
    let mut l = topic.split('/');
    if l.next() != Some("idn") {
        return false;
    }
    l.next() == Some("site")
        || matches!(
            l.next(),
            Some("status" | "report" | "v" | "m" | "f" | "req" | "chat-in" | "local")
        )
}

/// What a client asks of the Site Manager by publishing to a machine's topic ([`act`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act<'a> {
    /// `idn/<machine>/cmd/<type>`: a command to the machine, its type's further levels
    /// joined by dots (`cmd/plant/scan` is `plant.scan`).
    Command { machine: &'a str, kind: String },
    /// `idn/<machine>/res/<id>`: the answer to the machine's request.
    Answer { machine: &'a str, id: &'a str },
    /// `idn/<machine>/nack/<id>`: an item of the machine's refused.
    Nack { machine: &'a str, id: &'a str },
    /// `idn/<machine>/to/<topic>`: to be published as `topic` on the machine's own broker.
    Down { machine: &'a str, topic: &'a str },
}

/// Reads a topic the Site Manager acts on; `None` for any other.
pub fn act(topic: &str) -> Option<Act<'_>> {
    let (machine, rest) = topic.strip_prefix("idn/")?.split_once('/')?;
    let (what, rest) = rest.split_once('/')?;
    // (An id is one level: what follows it is passed over.)
    let id = rest.split('/').next().unwrap_or(rest);
    match what {
        "cmd" => Some(Act::Command {
            machine,
            kind: rest.replace('/', "."),
        }),
        "res" => Some(Act::Answer { machine, id }),
        "nack" => Some(Act::Nack { machine, id }),
        "to" => Some(Act::Down {
            machine,
            topic: rest,
        }),
        _ => None,
    }
}

/// Characters a level can't have, or shouldn't: the level separator `/`, the wildcards `+`
/// and `#`, NUL, and the control characters MQTT says not to send (U+0001–U+001F,
/// U+007F–U+009F).
fn escaped(c: char) -> bool {
    matches!(c, '/' | '+' | '#') || c.is_control()
}

/// A name as one topic level, as it is written: a name with `/`, `+`, `#`, NUL or a
/// control character has those (and then `%` too) written `%XX`, each byte of their UTF-8;
/// any other name as it is, spaces, case, `%` and non-ASCII kept. An empty name is `_`,
/// never an empty level.
///
/// ```
/// use idn_mqtt::topic::level;
/// assert_eq!(level("Gate 2"), "Gate 2");
/// assert_eq!(level("a/b+#%"), "a%2Fb%2B%23%25");
/// ```
pub fn level(name: &str) -> Cow<'_, str> {
    if name.is_empty() {
        return "_".into();
    }
    if !name.contains(escaped) {
        return name.into();
    }
    let mut out = String::with_capacity(name.len() + 8);
    for c in name.chars() {
        if c == '%' || escaped(c) {
            let mut b = [0; 4];
            for byte in c.encode_utf8(&mut b).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out.into()
}

/// A machine's name as its topic level: each character on its own, an ASCII letter in
/// lower case, a digit, `-`, `_` and `.` kept, anything else `-` (one for one); at most
/// 64 characters, with `-` trimmed from both ends of what is left (a name cut at 64 never
/// ends in one). `None` when nothing is left: the caller names the machine some other way
/// (`machine`, or one from its fingerprint).
///
/// Two machines whose names agree for their first 64 characters, or differ only in what
/// is not kept, get the same level: [`unique_machine_level`] tells them apart.
///
/// Lower-casing character by character keeps `İ` one character and the Kelvin sign from
/// becoming an ASCII `k`.
///
/// ```
/// use idn_mqtt::topic::machine_level;
/// assert_eq!(machine_level("Sanctuary PC").as_deref(), Some("sanctuary-pc"));
/// assert_eq!(machine_level(" / "), None);
/// ```
pub fn machine_level(name: &str) -> Option<String> {
    let kept: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    // Every character kept is one ASCII byte, so 64 characters is 64 bytes and the cut
    // never falls inside one.
    let t = kept.trim_matches('-');
    let t = t[..t.len().min(64)].trim_matches('-').to_owned();
    (!t.is_empty()).then_some(t)
}

/// A machine's own topic level, told apart from every machine `taken` says already has
/// one: [`machine_level`] of its name, or `machine-` and the start of its fingerprint
/// when the name leaves nothing (or is `site`, the Site Manager's own level in
/// `idn/site/…`, or `.`/`..`, which some readers take for a path); the start of its
/// fingerprint added when another machine has that level, lengthened until no machine
/// has it or the fingerprint runs out (a machine already named `booth-2-ff99ee` doesn't
/// take another's).
///
/// `taken` is asked about the level only, and never about the machine itself, so a
/// machine keeps the same level each time it is asked for. Ask about the machines in an
/// order of their own (by fingerprint, say), not in the order they were enrolled, and the
/// same machines give the same answers whatever order the caller holds them in.
///
/// A level with the fingerprint's start on it can be past [`machine_level`]'s 64
/// characters (nothing in MQTT minds; the 64 is IDN's own tidiness).
///
/// ```
/// use idn_mqtt::topic::unique_machine_level;
/// let a = "ab12cd34ef56";
/// let b = "ff99aa88bb77";
/// assert_eq!(unique_machine_level("Booth 2", a, |_| false), "booth-2");
/// // Another machine already has `booth-2`.
/// assert_eq!(unique_machine_level("Booth/2", b, |t| t == "booth-2"), "booth-2-ff99aa");
/// // Nothing of the name is left.
/// assert_eq!(unique_machine_level(" / ", a, |_| false), "machine-ab12cd34");
/// ```
pub fn unique_machine_level(name: &str, fingerprint: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = machine_level(name)
        .filter(|t| !matches!(t.as_str(), "site" | "." | ".."))
        .unwrap_or_else(|| format!("machine-{}", start_of(fingerprint, 8)));
    if !taken(&base) {
        return base;
    }
    // More of the fingerprint until nobody has it: a machine whose own name gives
    // `booth-2-ff99ee` must not be handed another machine's level.
    let mut n = 6;
    loop {
        let t = format!("{base}-{}", start_of(fingerprint, n));
        if !taken(&t) || n >= fingerprint.len() {
            return t;
        }
        n += 6;
    }
}

/// The first `n` characters of a fingerprint, written as a machine's level can hold them
/// (a fingerprint is hexadecimal, but a short or oddly written one is never a panic and
/// never a character a level can't have).
fn start_of(fingerprint: &str, n: usize) -> String {
    let t: String = fingerprint
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(n)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if t.is_empty() { "0".into() } else { t }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every topic, letter for letter: programs outside this code subscribe to them.
    #[test]
    fn the_topics_are_these() {
        let m = unique_machine_level("Booth/2", "ff99aa88bb77", |t| t == "booth-2");
        for (made, is) in [
            (SITE_EVENTS.to_owned(), "idn/site/events"),
            (SITE_MACHINES.to_owned(), "idn/site/machines"),
            (SITE_DEAD_LETTERS.to_owned(), "idn/site/dead-letters"),
            (LOCAL_FILE.to_owned(), "idn/local/file"),
            (REPORTS.to_owned(), "idn/+/report"),
            (site_voice("presence"), "idn/site/voice/presence"),
            (site_voice("cmd/message"), "idn/site/voice/cmd/message"),
            (status(&m), "idn/booth-2-ff99aa/status"),
            (report(&m), "idn/booth-2-ff99aa/report"),
            (value(&m, NODE_UPDATE), "idn/booth-2-ff99aa/v/node/update"),
            (value(&m, NODE_CARRIER), "idn/booth-2-ff99aa/v/node/carrier"),
            (value(&m, "health/"), "idn/booth-2-ff99aa/v/health/"),
            (values(&m), "idn/booth-2-ff99aa/v/#"),
            (
                message(&m, "batch.ticket"),
                "idn/booth-2-ff99aa/m/batch.ticket",
            ),
            (file(&m, "scan.pdf"), "idn/booth-2-ff99aa/f/scan.pdf"),
            (
                local(&m, "plc/temp 1"),
                "idn/booth-2-ff99aa/local/plc/temp 1",
            ),
            (
                request(&m, "customers.lookup"),
                "idn/booth-2-ff99aa/req/customers.lookup",
            ),
            (response(&m, "0a1b"), "idn/booth-2-ff99aa/res/0a1b"),
        ] {
            assert_eq!(made, is);
        }
    }

    /// What is read from a topic, and what isn't one of that kind.
    #[test]
    fn topics_are_read_back() {
        assert_eq!(report_of("idn/booth-2/report"), Some("booth-2"));
        for t in [
            "idn/site/report",
            "idn//report",
            "idn/a/status",
            "x/a/report",
            "idn/report",
        ] {
            assert_eq!(report_of(t), None, "{t}");
        }
        assert_eq!(value_of("idn/a/v/silo/3/v/x"), Some(("a", "silo/3/v/x")));
        for t in ["idn/a/m/v/x", "idn/a/v", "idn/a", "plc/a/v/x"] {
            assert_eq!(value_of(t), None, "{t}");
        }
        let command = |kind: &str| {
            Some(Act::Command {
                machine: "a",
                kind: kind.into(),
            })
        };
        assert_eq!(act("idn/a/cmd/plant/scan"), command("plant.scan"));
        assert_eq!(act("idn/a/cmd/plant.scan"), command("plant.scan"));
        assert_eq!(act("idn/a/cmd/"), command(""));
        let (machine, id) = ("a", "7f");
        assert_eq!(act(&response("a", "7f")), Some(Act::Answer { machine, id }));
        assert_eq!(act("idn/a/res/7f/more"), Some(Act::Answer { machine, id }));
        assert_eq!(act("idn/a/nack/7f"), Some(Act::Nack { machine, id }));
        let topic = "setpoint/silo3";
        assert_eq!(
            act("idn/a/to/setpoint/silo3"),
            Some(Act::Down { machine, topic })
        );
        for t in ["idn/a/cmd", "idn/a/v/x", "x/a/cmd/y", "idn/cmd/y"] {
            assert_eq!(act(t), None, "{t}");
        }
    }

    /// Names kept as written: Voice's channels, a Node's services and files, values.
    #[test]
    fn a_level_keeps_the_name_and_escapes_what_cant_be_in_one() {
        assert_eq!(level("Gate 2"), "Gate 2");
        assert_eq!(level("50% off"), "50% off");
        assert_eq!(level("a/b+#%"), "a%2Fb%2B%23%25");
        assert_eq!(level("x\0"), "x%00");
        assert_eq!(level("batching.exe"), "batching.exe");
        assert_eq!(level("MSSQLSERVER"), "MSSQLSERVER");
        assert_eq!(level("Café"), "Café");
        assert_eq!(level("a\tb"), "a%09b");
        assert_eq!(level("a\u{85}"), "a%C2%85");
        assert_eq!(level(""), "_");
        assert!(matches!(level("plain"), Cow::Borrowed(_)));
    }

    /// Machines: `idn/<machine>/…`, one level for every machine of the site.
    #[test]
    fn a_machines_level_is_short_lower_case_ascii() {
        let m = machine_level;
        assert_eq!(m("Sanctuary PC").as_deref(), Some("sanctuary-pc"));
        assert_eq!(m("Booth/2").as_deref(), Some("booth-2"));
        assert_eq!(m("a/b+c#").as_deref(), Some("a-b-c"));
        assert_eq!(m("Plant 1 Batch").as_deref(), Some("plant-1-batch"));
        assert_eq!(m("PLC_3.local").as_deref(), Some("plc_3.local"));
        // The Kelvin sign is not a `k`; `İ` stays one character.
        assert_eq!(m("\u{212A}iosk").as_deref(), Some("iosk"));
        assert_eq!(m("A\u{130}B").as_deref(), Some("a-b"));
        assert_eq!(m("x".repeat(80).as_str()).map(|t| t.len()), Some(64));
        // A name cut at 64 never ends in `-`.
        let cut = m(&format!("{} b", "a".repeat(63))).unwrap();
        assert_eq!(cut, "a".repeat(63));
        for n in ["", "  ", " -/ ", "#"] {
            assert_eq!(m(n), None, "{n:?}");
        }
    }

    /// Two machines whose names give one level: the one asked about first keeps it, the
    /// other takes its fingerprint's start. Asked again in the same order, each gets the
    /// same level back.
    #[test]
    fn two_machines_with_one_level_are_told_apart() {
        let (a, b) = ("ab12cd34ef5678", "ff99aa88bb7766");
        let mut taken: Vec<String> = Vec::new();
        for fp in [a, b] {
            let t = unique_machine_level("Booth 2", fp, |t| taken.iter().any(|x| x == t));
            taken.push(t);
        }
        assert_eq!(taken, ["booth-2", "booth-2-ff99aa"]);
        // The same answer each time, so a restart doesn't move a machine's topic.
        assert_eq!(unique_machine_level("Booth 2", a, |_| false), "booth-2");
        assert_eq!(
            unique_machine_level("Booth 2", b, |t| t == "booth-2"),
            "booth-2-ff99aa"
        );
        // Nothing of the name left, and the Site Manager's own level: never a machine's.
        assert_eq!(unique_machine_level("  ", a, |_| false), "machine-ab12cd34");
        assert_eq!(
            unique_machine_level("site", a, |_| false),
            "machine-ab12cd34"
        );
        // Two machines with nothing of a name are still apart.
        assert_ne!(
            unique_machine_level("#", a, |_| false),
            unique_machine_level("#", b, |_| false)
        );
    }

    /// A fingerprint shorter than the start asked for, or with characters a level can't
    /// hold, is never a panic and never puts one in a topic; nor does a level `taken`
    /// never lets go of.
    #[test]
    fn a_short_or_odd_fingerprint_still_gives_a_level() {
        assert_eq!(
            unique_machine_level("  ", "AB:CD", |_| false),
            "machine-abcd"
        );
        assert_eq!(unique_machine_level("  ", "", |_| false), "machine-0");
        assert_eq!(unique_machine_level("pc", "", |_| true), "pc-0");
        assert_eq!(
            unique_machine_level("pc", "abcdef0123", |_| true),
            "pc-abcdef0123"
        );
    }

    /// A machine whose own name gives the level another machine's suffix would: the
    /// second takes more of its fingerprint rather than the first's topic.
    #[test]
    fn a_name_that_looks_like_a_suffix_doesnt_take_another_machines_level() {
        let fp = "ff99eeaabbccdd";
        let taken = ["booth-2", "booth-2-ff99ee"];
        assert_eq!(
            unique_machine_level("Booth 2", fp, |t| taken.contains(&t)),
            "booth-2-ff99eeaabbcc"
        );
        // Levels a machine can't have.
        for n in ["site", ".", ".."] {
            assert_eq!(
                unique_machine_level(n, "ab12cd34ef", |_| false),
                "machine-ab12cd34",
                "{n:?}"
            );
        }
    }
}
