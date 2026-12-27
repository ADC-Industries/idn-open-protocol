//! Each program's web guard (`web::guard`), checked
//! across the workspace's sources: what is still written out (in tests mostly) must be
//! its program's row: the token audience a `TokenCheck` is made for (one of [`ENGINES`]),
//! the header a change must carry and the session cookie. A new `X-IDN-…` header that
//! isn't listed fails here too.

use super::{ENGINES, engine_ok};
use crate::access::guard::{self, Guard};
use std::path::{Path, PathBuf};

/// Each program's guard and its sources (from the workspace's root): what is made there
/// must be this row's.
const GUARDS: &[(Guard, &[&str])] = &[
    (guard::DESK, &["media/idn-mixer/src"]),
    (guard::SWITCHER, &["media/idn-switcher/src"]),
    (
        guard::DISPLAY,
        &["core/idn-display-service/src", "media/idn-display/src"],
    ),
    (guard::DATA, &["media/idn-data/src"]),
    (guard::NODE, &["media/idn-node/src"]),
    (guard::SITE, &["media/idn-site-manager/src"]),
    (guard::VIEW, &["core/idn-ffmpeg/src"]),
    (guard::VOICE, &["core/idn-voice/src"]),
    (guard::OBS, &["media/idn-obs/src"]),
];

/// `X-IDN-…` headers that aren't a change guard: a client's name, a host's session,
/// control and sequence number (the Node's host API), a display's token on the link, the
/// switcher's audio rate.
const OTHER_HEADERS: &[&str] = &[
    "X-IDN-Age-Ms",
    "X-IDN-Client",
    "X-IDN-Control",
    "X-IDN-Display-Token",
    "X-IDN-Rate",
    "X-IDN-Seq",
    "X-IDN-Session",
    "X-IDN-Taken-Ms",
];

/// This file (its patterns are not guards): left out of the scan.
const THIS_FILE: &str = "core/idn-open-protocol/src/trust/token/guards.rs";

/// The workspace's Rust sources (`core`, `media`, `tools`; no build output, not this
/// file), with their text.
fn sources(root: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = ["core", "media", "tools"]
        .iter()
        .map(|d| root.join(d))
        .collect();
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name()
                    .is_some_and(|n| n != "target" && n != "node_modules")
                {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with(THIS_FILE) {
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                out.push((p, text));
            }
        }
    }
    out
}

/// The arguments of each call that `open` (ending in `(`) starts: up to its closing
/// parenthesis, strings skipped.
fn calls<'a>(text: &'a str, open: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    for (at, _) in text.match_indices(open) {
        let args = &text[at + open.len()..];
        let (mut depth, mut quoted, mut escaped) = (1usize, false, false);
        for (i, c) in args.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '(' if !quoted => depth += 1,
                ')' if !quoted => {
                    depth -= 1;
                    if depth == 0 {
                        out.push(&args[..i]);
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// The string literals in `s` (no escapes in the names looked for).
fn literals(s: &str) -> Vec<&str> {
    s.split('"').skip(1).step_by(2).collect()
}

/// The string literal right after each `pat` (spaces and new lines between), if one is.
fn literal_after<'a>(text: &'a str, pat: &str) -> Vec<&'a str> {
    text.match_indices(pat)
        .filter_map(|(at, _)| {
            let rest = text[at + pat.len()..].trim_start().strip_prefix('"')?;
            rest.split('"').next()
        })
        .collect()
}

/// The `"X-IDN-…"` header names quoted in `text` (a whole literal of letters, digits and
/// dashes: not a raw request's `X-IDN-Mixer: 1` line).
fn idn_headers(text: &str) -> Vec<&str> {
    text.match_indices("\"X-IDN-")
        .filter_map(|(at, _)| text[at + 1..].split('"').next())
        .filter(|h| {
            h.len() > "X-IDN-".len() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        .collect()
}

/// The engine names `TokenCheck`s are made for in `text` (a literal first argument).
fn token_engines(text: &str) -> Vec<&str> {
    ["TokenCheck::builder("]
        .iter()
        .flat_map(|open| calls(text, open))
        .filter_map(|args| {
            let rest = args.trim_start().strip_prefix('"')?;
            rest.split('"').next()
        })
        .collect()
}

/// The (cookie, header) of each `PasswordGate` made in `text` (its last two literals).
fn gates(text: &str) -> Vec<(&str, &str)> {
    ["PasswordGate::new(", "PasswordGate::tokens_only("]
        .iter()
        .flat_map(|open| calls(text, open))
        .filter_map(|args| {
            let l = literals(args);
            (l.len() >= 2).then(|| (l[l.len() - 2], l[l.len() - 1]))
        })
        .collect()
}

#[test]
fn the_guard_table_names_every_engine_once() {
    assert_eq!(
        GUARDS.len(),
        guard::ALL.len(),
        "a row for each of guard::ALL"
    );
    assert!(
        guard::ALL
            .iter()
            .all(|g| GUARDS.iter().any(|(r, _)| r == g))
    );
    let mut named: Vec<&str> = guard::ALL.iter().filter_map(|g| g.engine).collect();
    named.sort_unstable();
    let mut engines = ENGINES.to_vec();
    engines.sort_unstable();
    assert_eq!(named, engines, "GUARDS' engines against token::ENGINES");
    let mut cookies: Vec<&str> = guard::ALL.iter().filter_map(|g| g.cookie).collect();
    let n = cookies.len();
    cookies.sort_unstable();
    cookies.dedup();
    assert_eq!(cookies.len(), n, "a cookie is one program's");
}

#[test]
fn every_program_guards_itself_as_its_row_says() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let headers: Vec<&str> = guard::ALL
        .iter()
        .map(|g| g.header)
        .chain(OTHER_HEADERS.iter().copied())
        .collect();
    let mut wrong = Vec::new();
    let mut tokens = 0;
    let all = sources(&root);
    // Every folder of the table is read: one that moved would otherwise go unlooked at.
    for dir in GUARDS.iter().flat_map(|(_, dirs)| *dirs) {
        assert!(
            all.iter()
                .any(|(p, text)| p.starts_with(root.join(dir)) && !text.is_empty()),
            "no sources in {dir}"
        );
    }
    for (path, text) in all {
        let at = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .display()
            .to_string();
        // Anywhere: a header named as one of the table's, a token for an engine there is.
        for h in idn_headers(&text) {
            if !headers.contains(&h) {
                wrong.push(format!(
                    "{at}: header {h:?} isn't in web::guard or OTHER_HEADERS"
                ));
            }
        }
        for e in token_engines(&text) {
            tokens += 1;
            if !engine_ok(e) {
                wrong.push(format!("{at}: a TokenCheck for {e:?}, not one of ENGINES"));
            }
        }
        // In a program's own sources: its row's names.
        let Some((g, _)) = GUARDS
            .iter()
            .find(|(_, dirs)| dirs.iter().any(|d| path.starts_with(root.join(d))))
        else {
            continue;
        };
        for e in token_engines(&text) {
            if g.engine != Some(e) {
                wrong.push(format!(
                    "{at}: a TokenCheck for {e:?}, the row says {:?}",
                    g.engine
                ));
            }
        }
        for (cookie, header) in gates(&text) {
            if (Some(cookie), header) != (g.cookie, g.header) {
                wrong.push(format!("{at}: a gate with {cookie:?} / {header:?}"));
            }
        }
        let own = literal_after(&text, "fn change_header(&self) -> &'static str {")
            .into_iter()
            .chain(literal_after(&text, "header: "));
        for h in own {
            if h != g.header {
                wrong.push(format!(
                    "{at}: change header {h:?}, the row says {:?}",
                    g.header
                ));
            }
        }
        for c in literal_after(&text, ".cookie(") {
            if Some(c) != g.cookie {
                wrong.push(format!("{at}: cookie {c:?}, the row says {:?}", g.cookie));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // (Tests still write the names out: the scan still reads the code.)
    assert!(tokens >= 5, "{tokens} TokenChecks found");
}
