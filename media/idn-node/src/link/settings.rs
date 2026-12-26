//! The machine's settings as JSON (idn-node.md §N.45): each settings file as JSON, written back as
//! TOML; a backup of every file of the machine's own as one JSON document, and its
//! restore; the secrets' names (never their values). Used by the Node's local
//! API and, for the conversion, by the Site Manager's module settings (`PUT
//! /api/modules/…` with JSON).
//!
//! Files: `node` is `node.toml`, any other name `modules/<name>.toml` (letters, digits,
//! `-` and `_`). The active site's pushed files (`pushed/*.toml`) are listed read-only,
//! named `site/<name>`.
//! A file written as JSON loses the comments it had.
//!
//! `node.toml` is the one settings document: the Node's own settings (the keys of
//! [`crate::server::NODE_KEYS`]) beside the modules'. The Node's keys written here go
//! through the Node (the [`SiteStore`] given: its core), which checks them, puts them in
//! force as `idn-node set` does and saves them; the rest of the document is written
//! here. Its secrets (the passphrase key, the password and PIN hashes) are never shown,
//! never in an answer, nor put in a backup. One that doesn't read as TOML is never given
//! as text (its error says where, not what), and nothing is written over it.

use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::link::config::unreadable;
use crate::link::sites::SiteStore;
use crate::server::{
    DOCUMENT, NODE_FIXED_KEYS, NODE_SECRET_KEYS, OWN_SETTINGS_FILE, SETTINGS_FILE, is_node_key,
};
use idn_common::err::invalid_input as invalid;
use idn_common::sync::LockOk as _;

/// Held through every change of the machine's own files and its secrets in this process: two
/// API calls at once lost one's change, as did a file set while it was switched on or off.
/// ([`put`] and [`remove_file`] are called with it held.)
static CHANGING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A settings file's name made a path, if the name is allowed.
pub fn file_path(state: &Path, name: &str) -> Option<PathBuf> {
    if name == "node" {
        return Some(state.join("node.toml"));
    }
    (!name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)))
    .then(|| state.join("modules").join(format!("{name}.toml")))
}

/// A file as the API gives it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileView {
    /// `node`, a module file's name, or `site/<name>` (pushed, read-only).
    pub name: String,
    pub local: bool,
    pub json: Json,
    pub toml: String,
    pub error: Option<String>,
}

/// The file at `path` as the API gives it; `None` when it isn't there. One that can't be
/// read is given with why. (It was left out, and a backup said nothing of it.)
fn view(name: String, local: bool, path: &Path) -> Option<FileView> {
    let mut toml = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(FileView {
                name,
                local,
                json: Json::Null,
                toml: String::new(),
                error: Some(format!("can't be read: {e}")),
            });
        }
    };
    let (json, error) = match toml::from_str::<toml::Table>(&toml) {
        Ok(mut t) => {
            // The settings document's secrets: never shown (left out, they stay as they
            // are when it is written back).
            if name == "node" && without_secrets(&mut t) {
                toml = toml::to_string(&t).unwrap_or_default();
            }
            (serde_json::to_value(t).unwrap_or(Json::Null), None)
        }
        // The settings document that doesn't read: neither its text nor the parser's
        // error, which quotes the line it stops at (the passphrase key's, perhaps).
        Err(e) if name == "node" => {
            let why = unreadable(SETTINGS_FILE, &toml, &e);
            toml = String::new();
            (Json::Null, Some(why))
        }
        Err(e) => (Json::Null, Some(e.to_string())),
    };
    Some(FileView {
        name,
        local,
        json,
        toml,
        error,
    })
}

fn toml_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.strip_suffix(".toml").map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Every settings file: the machine's own, then the pushed ones.
pub fn list(state: &Path) -> Vec<FileView> {
    let mut out = Vec::new();
    out.extend(view("node".into(), true, &state.join("node.toml")));
    for n in toml_names(&state.join("modules")) {
        if file_path(state, &n).is_some() {
            out.extend(view(
                n.clone(),
                true,
                &state.join("modules").join(format!("{n}.toml")),
            ));
        }
    }
    let pushed = state.join(crate::link::modules::PUSHED);
    for n in toml_names(&pushed) {
        out.extend(view(
            format!("site/{n}"),
            false,
            &pushed.join(format!("{n}.toml")),
        ));
    }
    out
}

/// What a write over a settings file that doesn't read is told.
const FIX_FIRST: &str = "fix the file or put a good copy back first (the Node sets a damaged \
     one aside when it next starts)";

/// The TOML file at `path` (`file` its name, for the error) as a table: none, empty; one
/// that doesn't read is an error that says where, not what, and asks for it to be fixed.
fn read_table(path: &Path, file: &str) -> io::Result<toml::Table> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| invalid(format!("{file} isn't UTF-8: {FIX_FIRST}")))?;
    toml::from_str(&text)
        .map_err(|e| invalid(format!("{}: {FIX_FIRST}", unreadable(file, &text, &e))))
}

/// The settings document as a table (none: empty). One that doesn't read is refused, never
/// taken as empty: a write over it would drop the Node's keys. It is left as it is: the
/// Node, running on the settings it read at its start, sets it aside when it next starts.
fn read_node_document(state: &Path) -> io::Result<toml::Table> {
    read_table(&state.join(SETTINGS_FILE), SETTINGS_FILE)
}

/// The settings document's secrets taken out of `doc` (never shown: left out, they stay
/// as they are when it is written back); whether it had any.
fn without_secrets(doc: &mut toml::Table) -> bool {
    let had = NODE_SECRET_KEYS.iter().any(|k| doc.contains_key(*k));
    doc.retain(|k, _| !NODE_SECRET_KEYS.contains(&k));
    had
}

/// The settings document as an answer gives it: without its secrets.
fn shown(mut doc: toml::Table) -> io::Result<String> {
    without_secrets(&mut doc);
    toml::to_string(&doc).map_err(|e| invalid(e.to_string()))
}

/// The Node's keys of the settings document as JSON, without its secrets (as `GET
/// /settings` shows them in the document, `node`); `{}` when it has none. The shape
/// [`set_node`] takes back. A document that doesn't read is an error that says where.
pub fn node_settings(state: &Path) -> io::Result<Json> {
    let mut doc = read_node_document(state)?;
    doc.retain(|k, _| is_node_key(k));
    without_secrets(&mut doc);
    serde_json::to_value(doc).map_err(|e| invalid(e.to_string()))
}

/// JSON from a form as TOML (shared with the Site Manager's module settings).
pub use idn_link::config::to_toml;

/// Checks a file's text as settings (the same reading the Node does): the modules'
/// settings, and the Node's in the settings document. An `[mqtt] loopback` that isn't this
/// machine's alone is refused here, not only as the endpoint starts.
pub fn check(text: &str) -> io::Result<crate::link::modules::Settings> {
    let t: toml::Table = toml::from_str(text).map_err(|e| invalid(format!("not valid: {e}")))?;
    crate::server::Settings::check_document(&t).map_err(|e| invalid(format!("not valid: {e}")))?;
    let s: crate::link::modules::Settings =
        toml::from_str(text).map_err(|e| invalid(format!("not valid: {e}")))?;
    if let Some(at) = s.mqtt.as_ref().and_then(|m| m.loopback.as_deref()) {
        crate::link::bridge::check_loopback(at)?;
    }
    Ok(s)
}

/// Checks file `name`'s keys: as [`check`], and a module file holds no Node setting (they
/// are the settings document's, `node`) but the machine's name.
fn check_file(name: &str, t: &toml::Table) -> io::Result<()> {
    let text = toml::to_string(t).map_err(|e| invalid(e.to_string()))?;
    check(&text)?;
    if name != "node"
        && let Some(k) = t.keys().find(|k| is_node_key(k) && k.as_str() != "name")
    {
        return Err(invalid(format!(
            "{k} is one of the Node's settings: it goes in the settings document (node)"
        )));
    }
    Ok(())
}

/// JSON for the Node's keys as TOML: as [`to_toml`], except that null and an empty text
/// are kept as an empty text (a setting cleared, where [`to_toml`] would leave the key
/// out, which leaves a Node setting as it is).
fn node_json(v: &Json) -> Option<toml::Value> {
    Some(match v {
        Json::Null => toml::Value::String(String::new()),
        Json::Bool(b) => toml::Value::Boolean(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => toml::Value::Integer(i),
            None => toml::Value::Float(n.as_f64()?),
        },
        Json::String(s) => toml::Value::String(s.clone()),
        Json::Array(a) => toml::Value::Array(a.iter().filter_map(node_json).collect()),
        Json::Object(o) => toml::Value::Table(
            o.iter()
                .filter_map(|(k, v)| node_json(v).map(|v| (k.clone(), v)))
                .collect(),
        ),
    })
}

/// A form's JSON as file `name`'s table: the Node's keys of the settings document by
/// [`node_json`], the rest by [`to_toml`].
fn json_table(name: &str, json: &Json) -> io::Result<toml::Table> {
    let Some(o) = json.as_object().filter(|_| name == "node") else {
        return toml::from_str(&to_toml(json)?).map_err(|e| invalid(e.to_string()));
    };
    let rest: Map<String, Json> = o
        .iter()
        .filter(|(k, _)| !is_node_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut t: toml::Table =
        toml::from_str(&to_toml(&Json::Object(rest))?).map_err(|e| invalid(e.to_string()))?;
    for (k, v) in o.iter().filter(|(k, _)| is_node_key(k)) {
        if let Some(v) = node_json(v) {
            t.insert(k.clone(), v);
        }
    }
    Ok(t)
}

/// Writes file `name` of the machine's own from table `t` (a module file: `text`, when
/// given, as it is, comments kept). The settings document: the Node's keys given go
/// through `node` (its core) when one holds them, which saves them, else into the file
/// as given; its other keys are written as `t` has them, or, `keep_rest`, kept as the
/// file has them; a document there that doesn't read is refused before the Node takes
/// anything. Everything checked before anything is written. Returns the text written
/// (the settings document's without its secrets). Called with [`CHANGING`] held.
fn put(
    state: &Path,
    name: &str,
    mut t: toml::Table,
    text: Option<&str>,
    node: Option<&dyn SiteStore>,
    keep_rest: bool,
) -> io::Result<String> {
    let path =
        file_path(state, name).ok_or_else(|| invalid("a file name: letters, digits, - and _"))?;
    check_file(name, &t)?;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    if name != "node" {
        let text = match text {
            Some(x) => x.to_owned(),
            None => toml::to_string(&t).map_err(|e| invalid(e.to_string()))?,
        };
        // (Private: it may hold a password, `[mqtt]`'s for one.)
        idn_common::fsutil::write_private(&path, text.as_bytes())?;
        return Ok(text);
    }
    read_node_document(state)?;
    let part: toml::Table = t
        .iter()
        .filter(|(k, _)| is_node_key(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let taken = match node {
        Some(n) if !part.is_empty() => n.set_node_settings(&part)?,
        _ => false,
    };
    if taken {
        t.retain(|k, _| !is_node_key(k));
    }
    let _one_at_a_time = DOCUMENT.lock_ok();
    let mut doc = read_node_document(state)?;
    doc.retain(|k, _| (is_node_key(k) || keep_rest) && !t.contains_key(k));
    doc.extend(t);
    let text = toml::to_string(&doc).map_err(|e| invalid(e.to_string()))?;
    // (Private: it holds the site's passphrase key and the password hashes.)
    idn_common::fsutil::write_private(&path, text.as_bytes())?;
    shown(doc)
}

/// Writes a file of the machine's own from a form's JSON. Returns the TOML written (the
/// settings document's without its secrets). The settings document (`node`): its Node
/// keys given through `node` (the Node's core), each set, those left out as they are; its
/// other keys written as given.
pub fn write(
    state: &Path,
    name: &str,
    json: &Json,
    node: Option<&dyn SiteStore>,
) -> io::Result<String> {
    let t = json_table(name, json)?;
    let _one_at_a_time = CHANGING.lock_ok();
    put(state, name, t, None, node, false)
}

/// Writes a file of the machine's own from its TOML, as given (comments kept), once it
/// reads as settings. Returns the text written. The settings document is written as
/// [`write`] writes it (its Node keys through `node`; comments not kept; its text
/// returned without its secrets).
pub fn write_text(
    state: &Path,
    name: &str,
    text: &str,
    node: Option<&dyn SiteStore>,
) -> io::Result<String> {
    let t: toml::Table = toml::from_str(text).map_err(|e| invalid(format!("not valid: {e}")))?;
    let _one_at_a_time = CHANGING.lock_ok();
    put(state, name, t, Some(text), node, false)
}

/// Sets the Node's settings given in `json` (one table, a few keys, or all of them) in
/// the settings document, through `node` (the Node's core); the rest of the document is
/// kept. A key not the Node's is refused. Returns the document's text, without its
/// secrets.
pub fn set_node(state: &Path, json: &Json, node: Option<&dyn SiteStore>) -> io::Result<String> {
    let o = json
        .as_object()
        .ok_or_else(|| invalid("the Node's settings are a table"))?;
    if let Some(k) = o.keys().find(|k| !is_node_key(k)) {
        return Err(invalid(format!(
            "{k} isn't one of the Node's settings here: tables such as [files], [streams], \
             [[service]] and [[forward]] are set with the whole document (the settings file `node`)"
        )));
    }
    let t = json_table("node", json)?;
    let _one_at_a_time = CHANGING.lock_ok();
    put(state, "node", t, None, node, true)
}

/// The modules a settings file holds that have `enabled` (§N.47): its `[health]`,
/// `[mqtt]`, `[remote]` and `[sql]` tables and each `[[modbus]]`, `[[http]]` and
/// `[[webhook]]`. Actions have none: they are what a command may run.
const SWITCHED_TABLES: [&str; 4] = ["health", "mqtt", "remote", "sql"];
const SWITCHED_LISTS: [&str; 3] = ["modbus", "http", "webhook"];

/// Turns every module in a file of the machine's own on or off (`idn-node module on|off
/// NAME`): `enabled` set on each of them, the file written back (as TOML from its
/// table: comments are not kept). Returns how many modules it switched; a file with
/// none is refused.
pub fn set_enabled(state: &Path, name: &str, on: bool) -> io::Result<usize> {
    let _one_at_a_time = CHANGING.lock_ok();
    let path = file_path(state, name).ok_or_else(|| invalid("no such file"))?;
    // (The settings document: not while the Node saves its part.)
    let _document = (name == "node").then(|| DOCUMENT.lock_ok());
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(invalid(format!("no settings file {name}")));
        }
        Err(e) => return Err(e),
    };
    let mut t: toml::Table = toml::from_str(&text).map_err(|e| {
        invalid(if name == "node" {
            format!("{}: {FIX_FIRST}", unreadable(SETTINGS_FILE, &text, &e))
        } else {
            format!("not valid: {e}")
        })
    })?;
    let mut n = 0;
    for k in SWITCHED_TABLES {
        if let Some(toml::Value::Table(m)) = t.get_mut(k) {
            m.insert("enabled".into(), toml::Value::Boolean(on));
            n += 1;
        }
    }
    for k in SWITCHED_LISTS {
        if let Some(toml::Value::Array(a)) = t.get_mut(k) {
            for v in a.iter_mut() {
                if let toml::Value::Table(m) = v {
                    m.insert("enabled".into(), toml::Value::Boolean(on));
                    n += 1;
                }
            }
        }
    }
    if n == 0 {
        return Err(invalid(format!(
            "{name} has no module to switch (health, mqtt, remote, sql, modbus, http, webhook)"
        )));
    }
    let text = toml::to_string(&t).map_err(|e| invalid(e.to_string()))?;
    let _: crate::link::modules::Settings =
        toml::from_str(&text).map_err(|e| invalid(format!("not valid: {e}")))?;
    idn_common::fsutil::write_private(&path, text.as_bytes())?;
    Ok(n)
}

/// Removes a file of the machine's own. `false` if it wasn't there. The settings
/// document keeps the Node's settings: only its other keys go (refused while it doesn't
/// read).
pub fn remove(state: &Path, name: &str) -> io::Result<bool> {
    let _one_at_a_time = CHANGING.lock_ok();
    remove_file(state, name)
}

/// [`remove`], with [`CHANGING`] held.
fn remove_file(state: &Path, name: &str) -> io::Result<bool> {
    let path = file_path(state, name).ok_or_else(|| invalid("no such file"))?;
    if name == "node" {
        let _one_at_a_time = DOCUMENT.lock_ok();
        let mut doc = read_node_document(state)?;
        let before = doc.len();
        doc.retain(|k, _| is_node_key(k));
        if doc.len() == before {
            return Ok(false);
        }
        let text = toml::to_string(&doc).map_err(|e| invalid(e.to_string()))?;
        idn_common::fsutil::write_private(&path, text.as_bytes())?;
        return Ok(true);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Every file of the machine's own, as one document (no secrets: those are typed again
/// on the machine they go to). The settings document's Node keys are the machine's own
/// values (`own.toml`, §N.43.1; a state folder without one: the document's), not the
/// settings in effect, which hold the active site's pushed values; without what a restore
/// can't set (the site, its passphrase key, the lock, the panels' ports, the server: a
/// site is joined, not restored) nor the password and PIN hashes. A file that can't be read,
/// or that a restore would refuse, is left out, and `left_out` says why (its name → why):
/// [`restore`] leaves that file alone.
pub fn backup(state: &Path) -> Json {
    let mut files = Map::new();
    let mut left_out = Map::new();
    if state.join(SETTINGS_FILE).exists() {
        match node_backup(state) {
            Ok(text) => {
                files.insert("node".into(), Json::String(text));
            }
            Err(e) => {
                left_out.insert("node".into(), Json::String(e.to_string()));
            }
        }
    }
    for f in list(state)
        .into_iter()
        .filter(|f| f.local && f.name != "node")
    {
        match why_left_out(&f) {
            None => files.insert(f.name, Json::String(f.toml)),
            Some(why) => left_out.insert(f.name, Json::String(why)),
        };
    }
    serde_json::json!({
        "idn_settings": 1,
        "files": files,
        "left_out": left_out,
        "secrets_needed": secret_names(state),
    })
}

/// Why module file `f` can't be in a backup, if it can't: it can't be read, or a restore
/// would refuse it, and the whole backup with it. Says where, never what: a parser's error
/// quotes the line, perhaps a password's.
fn why_left_out(f: &FileView) -> Option<String> {
    let file = format!("{}.toml", f.name);
    let t = match toml::from_str::<toml::Table>(&f.toml) {
        // (No text: it wasn't read.)
        Ok(_) if f.error.is_some() => return f.error.clone(),
        Ok(t) => t,
        Err(e) => return Some(unreadable(&file, &f.toml, &e)),
    };
    let refused = check_file(&f.name, &t).is_err();
    refused.then(|| format!("{file} isn't a module's settings"))
}

/// The settings document as a backup holds it: its modules' keys, and the Node's from the
/// machine's own values, less what a restore can't set and the secrets.
fn node_backup(state: &Path) -> io::Result<String> {
    let doc = read_node_document(state)?;
    let own_path = state.join(OWN_SETTINGS_FILE);
    let own = if own_path.exists() {
        read_table(&own_path, OWN_SETTINGS_FILE)?
    } else {
        doc.clone()
    };
    let mut t: toml::Table = doc.into_iter().filter(|(k, _)| !is_node_key(k)).collect();
    t.extend(own.into_iter().filter(|(k, _)| {
        let k = k.as_str();
        is_node_key(k)
            && !NODE_SECRET_KEYS.contains(&k)
            && !NODE_FIXED_KEYS.contains(&k)
            && k != "server"
    }));
    toml::to_string(&t).map_err(|e| invalid(e.to_string()))
}

/// Restores a backup: each file checked first (nothing is written if one is wrong);
/// `replace` then removes the machine's own files the backup doesn't have, but those it
/// says it left out. The settings
/// document's Node keys go through `node` (the Node's core), first: one it refuses stops
/// the restore before any file is written. Returns the secrets the backup's files name
/// that this machine lacks.
pub fn restore(
    state: &Path,
    doc: &Json,
    replace: bool,
    node: Option<&dyn SiteStore>,
) -> io::Result<Vec<String>> {
    let _one_at_a_time = CHANGING.lock_ok();
    if doc.get("idn_settings").and_then(|v| v.as_u64()) != Some(1) {
        return Err(invalid("not an IDN Node settings backup"));
    }
    let files = doc
        .get("files")
        .and_then(|f| f.as_object())
        .ok_or_else(|| invalid("the backup has no files"))?;
    let mut checked = Vec::new();
    for (name, text) in files {
        file_path(state, name).ok_or_else(|| invalid(format!("a bad file name: {name}")))?;
        let text = text.as_str().unwrap_or("");
        let t: toml::Table =
            toml::from_str(text).map_err(|e| invalid(format!("{name}: not valid: {e}")))?;
        check_file(name, &t).map_err(|e| invalid(format!("{name}: {e}")))?;
        checked.push((name.clone(), t, text.to_owned()));
    }
    // The settings document first: the Node may refuse its part (a machine its site
    // locked), and then nothing is written.
    checked.sort_by_key(|(name, _, _)| name != "node");
    let mut checked = checked.into_iter().peekable();
    if let Some((name, t, text)) = checked.next_if(|(name, _, _)| name == "node") {
        put(state, &name, t, Some(&text), node, false)?;
    }
    for (name, t, text) in checked {
        put(state, &name, t, Some(&text), node, false)?;
    }
    // (Last: removed first, a write that then failed left the machine with neither.)
    if replace {
        let left_out = doc.get("left_out").and_then(|v| v.as_object());
        remove_others(state, |name| {
            files.contains_key(name) || left_out.is_some_and(|l| l.contains_key(name))
        })?;
    }
    let have = secret_names(state);
    let mut missing: Vec<String> = files
        .values()
        .filter_map(|t| t.as_str())
        .flat_map(secret_refs)
        .filter(|n| !have.contains(n))
        .collect();
    missing.sort();
    missing.dedup();
    Ok(missing)
}

/// The machine's own files a backup restored with `replace` doesn't name (`named`): removed
/// (the settings document's Node keys stay).
fn remove_others(state: &Path, named: impl Fn(&str) -> bool) -> io::Result<()> {
    for f in list(state).into_iter().filter(|f| f.local) {
        if !named(&f.name) {
            remove_file(state, &f.name)?;
        }
    }
    Ok(())
}

/// The `${secret:NAME}` names a text uses.
pub fn secret_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("${secret:") {
        let after = &rest[i + 9..];
        match after.find('}') {
            Some(end) => {
                out.push(after[..end].to_owned());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out
}

fn secrets_path(state: &Path) -> PathBuf {
    state.join("secrets.toml")
}

/// The secrets (`secrets.toml`; none yet: empty). A file that is there but damaged is set
/// aside as `secrets.toml.bad-SECS-PID-N` and `Err` says so: a secret set next can't write over
/// the others (it was read as none, and the next one set saved over all of them). One that
/// can't be read now is an `Err` too, and stays where it is.
pub(crate) fn read_secrets(state: &Path) -> io::Result<BTreeMap<String, String>> {
    idn_common::fsutil::load_saved_in_place(&secrets_path(state), |b| {
        toml::from_str(std::str::from_utf8(b).ok()?).ok()
    })
    .map(Option::unwrap_or_default)
    .map_err(idn_common::err::invalid_data)
}

/// The secrets' names (their values are never shown); none if the file is damaged or can't be
/// read, said once until it reads again.
pub fn secret_names(state: &Path) -> Vec<String> {
    let file = secrets_path(state);
    match read_secrets(state) {
        Ok(s) => {
            idn_common::log::file_trouble(&file, None);
            s.into_keys().collect()
        }
        Err(e) => {
            if idn_common::log::file_trouble(&file, Some(&e.to_string())) {
                idn_open_protocol::log::log(&format!("node: {e}"));
            }
            Vec::new()
        }
    }
}

/// Whether `name` is a secret's name: 1 to 64 letters, digits, `-`, `_` and `.` (`sql.password`),
/// not starting with `.` and without `..`.
pub fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Sets (`Some`) or removes (`None`) a secret; the file readable by the service only (its
/// set-aside copies too: a hard link or rename keeps the file's own mode). A removed one
/// takes the file's set-aside copies with it: a damaged copy kept from before mustn't keep
/// the secret on the disk. One at a time in the process (the file read, changed and
/// written whole).
pub fn set_secret(state: &Path, name: &str, value: Option<&str>) -> io::Result<()> {
    if !valid_secret_name(name) {
        return Err(invalid(
            "a secret's name: letters, digits, -, _ and . (not first, not two together)",
        ));
    }
    let _one_at_a_time = CHANGING.lock_ok();
    let mut s = read_secrets(state)?;
    match value {
        Some(v) => {
            s.insert(name.to_owned(), v.to_owned());
        }
        None => {
            s.remove(name);
        }
    }
    let text = toml::to_string(&s).map_err(|e| invalid(e.to_string()))?;
    idn_common::fsutil::write_private(&secrets_path(state), text.as_bytes())?;
    if value.is_none() {
        idn_common::fsutil::remove_set_asides(&secrets_path(state));
    }
    Ok(())
}

/// What changed that only a restart of the Node takes up: the local MQTT endpoint, the
/// outbox's limit, and, for a link with no Node around it, the machine's name:
/// `running_name`, the one it runs with (`None`: a Node holds the name, and a change of it
/// counts at once). The name only when the one the settings give now differs from that one
/// (a `name` written with the value it already has, or first written where the link ran on
/// its default, is no change); `default_name`: the one it falls back to with none set (the
/// computer's).
pub fn restart_needed(
    started: &crate::link::modules::Settings,
    now: &crate::link::modules::Settings,
    running_name: Option<&str>,
    default_name: &str,
) -> Vec<&'static str> {
    let named = |s: &crate::link::modules::Settings| {
        s.name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
    };
    let mut v = Vec::new();
    let renamed = running_name.is_some_and(|running| match named(now) {
        Some(n) => n != running,
        // Taken out: the default at the next start (none set before either: as it runs).
        None => named(started).is_some() && default_name != running,
    });
    if renamed {
        v.push("the machine's name");
    }
    if started.mqtt != now.mqtt {
        v.push("the local MQTT endpoint");
    }
    if started.outbox != now.outbox {
        v.push("the outbox's limit");
    }
    v
}

#[cfg(test)]
mod tests;
