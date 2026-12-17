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

use crate::link::sites::SiteStore;
use crate::server::{
    DOCUMENT, NODE_FIXED_KEYS, NODE_SECRET_KEYS, OWN_SETTINGS_FILE, SETTINGS_FILE, is_node_key,
};
use idn_common::err::invalid_input as invalid;
use idn_common::sync::LockOk as _;

/// Held through each read-modify-write of the machine's own files and its secrets in this
/// process (two API calls at once lost one's change).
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

fn view(name: String, local: bool, path: &Path) -> Option<FileView> {
    let mut toml = std::fs::read_to_string(path).ok()?;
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

/// Where a settings file stops reading as TOML, without its text: the parser's own error
/// quotes the line, which in the settings document may be the passphrase key's.
pub(crate) fn unreadable(file: &str, text: &str, e: &toml::de::Error) -> String {
    match e.span().and_then(|s| text.get(..s.start)) {
        Some(before) => {
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            format!("{file} doesn't read as TOML (line {line}, column {column})")
        }
        None => format!("{file} doesn't read as TOML"),
    }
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
/// settings, and the Node's in the settings document.
pub fn check(text: &str) -> io::Result<crate::link::modules::Settings> {
    let t: toml::Table = toml::from_str(text).map_err(|e| invalid(format!("not valid: {e}")))?;
    crate::server::Settings::check_document(&t).map_err(|e| invalid(format!("not valid: {e}")))?;
    toml::from_str(text).map_err(|e| invalid(format!("not valid: {e}")))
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
/// (the settings document's without its secrets).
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
        idn_common::fsutil::write_atomic(&path, text.as_bytes())?;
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
    put(state, name, json_table(name, json)?, None, node, false)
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
             [[service]] and [[forward]] are set with PUT /settings/files/node (the whole document)"
        )));
    }
    put(state, "node", json_table("node", json)?, None, node, true)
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
/// site is joined, not restored) nor the password and PIN hashes. A settings document
/// that doesn't read is left out, and `left_out` says why.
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
        files.insert(f.name, Json::String(f.toml));
    }
    serde_json::json!({
        "idn_settings": 1,
        "files": files,
        "left_out": left_out,
        "secrets_needed": secret_names(state),
    })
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
/// `replace` also removes the machine's own files the backup doesn't have. The settings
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
    if replace {
        remove_others(state, files)?;
    }
    for (name, t, text) in checked {
        put(state, &name, t, Some(&text), node, false)?;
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

/// The machine's own files a backup restored with `replace` doesn't have: removed (the
/// settings document's Node keys stay).
fn remove_others(state: &Path, files: &Map<String, Json>) -> io::Result<()> {
    for f in list(state).into_iter().filter(|f| f.local) {
        if !files.contains_key(&f.name) {
            remove(state, &f.name)?;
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
/// the others (it was read as none, and the next one set saved over all of them).
pub(crate) fn read_secrets(state: &Path) -> io::Result<BTreeMap<String, String>> {
    idn_common::fsutil::load_saved(&secrets_path(state), |b| {
        toml::from_str(std::str::from_utf8(b).ok()?).ok()
    })
    .map(Option::unwrap_or_default)
    .map_err(idn_common::err::invalid_data)
}

/// The secrets' names (their values are never shown); none, logged, if the file is
/// damaged.
pub fn secret_names(state: &Path) -> Vec<String> {
    read_secrets(state)
        .unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("node: {e}"));
            BTreeMap::new()
        })
        .into_keys()
        .collect()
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

/// What changed that only a restart of the Node takes up: its name, the local MQTT
/// endpoint, the outbox's limit. The name only when the one the settings give now differs
/// from `running_name`, the one the Node runs with (a `name` written with the value it
/// already has, or first written where the Node ran on its default, is no change);
/// `default_name`: the one it falls back to with none set (the computer's).
pub fn restart_needed(
    started: &crate::link::modules::Settings,
    now: &crate::link::modules::Settings,
    running_name: &str,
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
    let renamed = match named(now) {
        Some(n) => n != running_name,
        // Taken out: the default at the next start (none set before either: as it runs).
        None => named(started).is_some() && default_name != running_name,
    };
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
mod tests {
    use super::*;
    use crate::server::read_document;
    use serde_json::json;

    fn tmp(n: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("settings-{n}"))
    }

    #[test]
    fn a_form_becomes_a_file_the_node_reads() {
        let d = tmp("form");
        let form = json!({
            "name": "Plant 1 batch",
            "outbox": {"max_mb": 512},
            "mqtt": {"enabled": null, "listen": "", "up": []},
            "health": {"processes": ["batching.exe"], "services": [], "every_s": 60},
            "modbus": [{"name": "plc", "address": "192.168.1.50:502", "unit": 1, "points": [
                {"name": "silo/3/level", "address": 100, "scale": 0.1, "type": "u16"}]}],
            "sql": {"zone": "America/New_York",
                "connection": [{"name": "batch", "driver": "SQL Server", "as": "user", "password": ""}],
                "query": [{"name": "silos", "connection": "batch", "kind": "snapshot",
                    "type": "scada.silos", "sql": "SELECT a FROM t", "every_s": 30}]}
        });
        let text = write(&d, "node", &form, None).unwrap();
        assert!(
            !text.contains("mqtt"),
            "an empty table is left out:\n{text}"
        );
        let l = crate::link::modules::load(&d);
        assert!(l.warnings.is_empty(), "{:?}", l.warnings);
        let s = l.settings;
        assert_eq!(s.name.as_deref(), Some("Plant 1 batch"));
        assert_eq!(s.outbox.unwrap().max_mb, Some(512));
        assert_eq!(s.modbus[0].points[0].scale, Some(0.1));
        let q = s.sql.unwrap();
        assert_eq!(q.query[0].every_s, Some(30));
        assert!(q.connection[0].password.is_none());
        // And back as the form saw it.
        let v = list(&d).into_iter().find(|f| f.name == "node").unwrap();
        assert_eq!(v.json["modbus"][0]["points"][0]["address"], 100);
        // A bad name, a bad file.
        assert!(write(&d, "../x", &form, None).is_err());
        assert!(write(&d, "m", &json!({"modbus": [{"name": "x"}]}), None).is_err());
        assert!(file_path(&d, "m").map(|p| !p.exists()).unwrap());
    }

    #[test]
    fn a_module_file_turns_on_and_off() {
        let d = tmp("switch");
        write_text(
            &d,
            "plc",
            "# the plant's PLC\n[[modbus]]\nname = \"plc\"\naddress = \"127.0.0.1:502\"\n[health]\nprocesses = [\"a.exe\"]\n",
            None,
        )
        .unwrap();
        let s = crate::link::modules::load(&d).settings;
        assert!(
            !s.modbus[0].enabled && !s.health.unwrap().enabled,
            "off by default"
        );
        assert_eq!(set_enabled(&d, "plc", true).unwrap(), 2);
        let s = crate::link::modules::load(&d).settings;
        assert!(s.modbus[0].enabled && s.health.unwrap().enabled);
        set_enabled(&d, "plc", false).unwrap();
        assert!(!crate::link::modules::load(&d).settings.modbus[0].enabled);
        // A file that isn't settings is refused; one with no module to switch too.
        assert!(write_text(&d, "bad", "[[modbus]]\nname = 1", None).is_err());
        write_text(&d, "named", "name = \"x\"", None).unwrap();
        assert!(set_enabled(&d, "named", true).is_err());
        assert!(set_enabled(&d, "missing", true).is_err());
    }

    #[test]
    fn a_backup_restores_and_names_the_missing_secrets() {
        let d = tmp("backup");
        write(&d, "node", &json!({"name": "a"}), None).unwrap();
        write(
            &d,
            "sql",
            &json!({"sql": {"connection": [{"name": "b", "as": "account", "login": "r",
                "password": "${secret:batch}"}]}}),
            None,
        )
        .unwrap();
        set_secret(&d, "batch", Some("pw")).unwrap();
        let b = backup(&d);
        assert!(
            !b.to_string().contains("\"pw\""),
            "no secret values in a backup"
        );
        assert_eq!(b["secrets_needed"], json!(["batch"]));
        let e = tmp("restore");
        write(&e, "old", &json!({"name": "x"}), None).unwrap();
        let missing = restore(&e, &b, true, None).unwrap();
        assert_eq!(missing, ["batch"]);
        let names: Vec<String> = list(&e).into_iter().map(|f| f.name).collect();
        assert_eq!(names, ["node", "sql"], "replace removed the old file");
        // A wrong file in a backup writes nothing.
        let bad = json!({"idn_settings": 1, "files": {"node": "name = \"z\"", "m": "[[modbus]]\nname = 1"}});
        assert!(restore(&e, &bad, false, None).is_err());
        assert_eq!(
            crate::link::modules::load(&e).settings.name.as_deref(),
            Some("a")
        );
        // Secrets: names only, removable.
        assert_eq!(secret_names(&d), ["batch"]);
        set_secret(&d, "batch", None).unwrap();
        assert!(secret_names(&d).is_empty());
        assert!(set_secret(&d, "a b", Some("x")).is_err());
    }

    /// A damaged secrets file is set aside and said, not read as none and then saved
    /// over by the next secret set (it lost every other secret).
    #[test]
    fn a_damaged_secrets_file_is_kept() {
        let d = tmp("secrets");
        std::fs::write(d.join("secrets.toml"), "batch = \"pw\"\nnot toml [").unwrap();
        assert!(set_secret(&d, "other", Some("x")).is_err());
        let aside: Vec<_> = std::fs::read_dir(&*d)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("secrets.toml.bad-")
            })
            .collect();
        assert_eq!(aside.len(), 1);
        assert!(
            std::fs::read_to_string(aside[0].path())
                .unwrap()
                .contains("pw")
        );
        // Then a fresh file.
        set_secret(&d, "other", Some("x")).unwrap();
        assert_eq!(secret_names(&d), ["other"]);
        // The copy is the service's alone, as the file was.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                d.join("secrets.toml"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            std::fs::write(d.join("secrets.toml"), "broken [").unwrap();
            assert!(secret_names(&d).is_empty());
            let copies = idn_common::fsutil::set_aside_copies(&d.join("secrets.toml"));
            assert_eq!(copies.len(), 2);
            let mode = std::fs::metadata(copies.last().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            set_secret(&d, "other", Some("x")).unwrap();
        }
        // A secret removed: the copies that may hold it go too.
        set_secret(&d, "other", None).unwrap();
        assert!(idn_common::fsutil::set_aside_copies(&d.join("secrets.toml")).is_empty());
    }

    /// Names with a dot (`sql.password`, as the docs say) are taken and found again by
    /// `${secret:…}`; a leading dot, `..` and other characters are not.
    #[test]
    fn secret_names_may_have_dots() {
        let d = tmp("secret-dots");
        set_secret(&d, "sql.password", Some("pw")).unwrap();
        assert_eq!(secret_names(&d), ["sql.password"]);
        let s = read_secrets(&d).unwrap();
        assert_eq!(
            crate::link::poll::with_secrets("PWD=${secret:sql.password};", &s).unwrap(),
            "PWD=pw;"
        );
        assert_eq!(secret_refs("x ${secret:sql.password} y"), ["sql.password"]);
        for bad in [".x", "a..b", "a/b", "a b", "", "a\\b"] {
            assert!(!valid_secret_name(bad), "{bad:?}");
            assert!(set_secret(&d, bad, Some("x")).is_err(), "{bad:?}");
        }
        assert!(valid_secret_name("a.b-c_d.e1"));
    }

    /// Secrets set at once from many threads: none lost (each call reads, changes and
    /// writes the whole file).
    #[test]
    fn secrets_set_at_once_are_all_kept() {
        let d = tmp("secret-race");
        let dir = d.to_path_buf();
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    set_secret(&dir, &format!("s{i}"), Some("v")).unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(secret_names(&d).len(), 16);
    }

    /// The settings document (§N.45): the Node's keys and the modules' in one `node.toml`;
    /// each part written keeps the other, and keys nobody knows; its secrets never shown
    /// nor backed up; a module file can't hold the Node's settings.
    #[test]
    fn the_settings_document_holds_both_parts() {
        let d = tmp("document");
        let psk = idn_common::text::base64([7u8; 32]);
        write_text(
            &d,
            "node",
            &format!(
                "name = \"BOOTH\"\npsk = \"{psk}\"\nkeep_awake = false\nfuture = 1\n\
                 [video]\nthreads = 4\n[health]\nprocesses = [\"a.exe\"]\n"
            ),
            None,
        )
        .unwrap();
        let path = d.join("node.toml");
        let doc = read_document(&path);
        assert_eq!(doc["video"]["threads"].as_integer(), Some(4));
        assert_eq!(doc["future"].as_integer(), Some(1));
        // The modules' part as JSON: the Node's keys not given stay as they are; a key
        // given as null is cleared (here: no Node to take it, so written as given).
        write(
            &d,
            "node",
            &json!({"health": {"processes": ["b.exe"]}, "interface": null}),
            None,
        )
        .unwrap();
        let doc = read_document(&path);
        assert_eq!(doc["health"]["processes"][0].as_str(), Some("b.exe"));
        assert_eq!(
            doc["keep_awake"].as_bool(),
            Some(false),
            "the Node's part kept"
        );
        assert_eq!(doc["psk"].as_str(), Some(psk.as_str()));
        assert!(
            doc.get("future").is_none(),
            "a whole write writes the rest as given"
        );
        // One Node table: the rest of the document kept.
        set_node(&d, &json!({"video": {"threads": 6}}), None).unwrap();
        let doc = read_document(&path);
        assert_eq!(doc["video"]["threads"].as_integer(), Some(6));
        assert_eq!(doc["health"]["processes"][0].as_str(), Some("b.exe"));
        assert!(set_node(&d, &json!({"health": {}}), None).is_err());
        assert!(set_node(&d, &json!({"video": {"threads": 0}}), None).is_err());
        // Modules on and off, and the modules' part removed: the Node's part stays.
        assert_eq!(set_enabled(&d, "node", true).unwrap(), 1);
        assert_eq!(
            read_document(&path)["video"]["threads"].as_integer(),
            Some(6)
        );
        assert!(remove(&d, "node").unwrap());
        let doc = read_document(&path);
        assert!(doc.get("health").is_none());
        assert_eq!(doc["name"].as_str(), Some("BOOTH"));
        // Never shown, never backed up.
        let v = list(&d).into_iter().find(|f| f.name == "node").unwrap();
        assert!(v.json.get("psk").is_none() && !v.toml.contains(&psk));
        assert_eq!(v.json["video"]["threads"], 6);
        let b = backup(&d);
        assert!(!b.to_string().contains(&psk));
        // A module file holds no Node setting but the name.
        assert!(write_text(&d, "m", "[video]\nthreads = 4\n", None).is_err());
        write_text(&d, "m", "name = \"x\"\n[health]\n", None).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "the document is the service's alone");
        }
    }

    /// A write's answer gives the settings document without its secrets.
    #[test]
    fn a_write_answers_without_the_secrets() {
        let d = tmp("answer");
        let psk = idn_common::text::base64([9u8; 32]);
        let text = write_text(
            &d,
            "node",
            &format!(
                "name = \"BOOTH\"\npsk = \"{psk}\"\nlan_password = \"$argon2id$v=19$lan\"\n\
                 panel_pin = \"$argon2id$v=19$pin\"\n[health]\nprocesses = [\"a.exe\"]\n"
            ),
            None,
        )
        .unwrap();
        let answers = [
            text,
            write(
                &d,
                "node",
                &json!({"health": {"processes": ["b.exe"]}}),
                None,
            )
            .unwrap(),
            set_node(&d, &json!({"keep_awake": false}), None).unwrap(),
        ];
        for a in answers {
            assert!(!a.contains(&psk) && !a.contains("$argon2"), "{a}");
            assert!(
                !a.contains("lan_password") && !a.contains("panel_pin"),
                "{a}"
            );
            assert!(a.contains("BOOTH"), "{a}");
        }
        // Kept in the file all the same.
        let doc = read_document(&d.join("node.toml"));
        assert_eq!(doc["psk"].as_str(), Some(psk.as_str()));
        assert_eq!(doc["panel_pin"].as_str(), Some("$argon2id$v=19$pin"));
    }

    /// A settings document that doesn't read: never given as text, its error says where
    /// and not what (the parser's quotes the line, here the passphrase key's), nothing is
    /// written over it (a write read it as empty and dropped the Node's keys), and a
    /// backup leaves it out and says so.
    #[test]
    fn a_bad_settings_document_is_neither_shown_nor_written_over() {
        let d = tmp("bad-document");
        let psk = idn_common::text::base64([5u8; 32]);
        // (Stops at the passphrase key's line: its string isn't closed.)
        let bad = format!(
            "name = \"BOOTH\"\nkeep_awake = true\nlan_port = 29207\npsk = \"{psk}\n\
             [health]\nprocesses = []\n"
        );
        let path = d.join("node.toml");
        std::fs::write(&path, &bad).unwrap();
        let v = list(&d).into_iter().find(|f| f.name == "node").unwrap();
        assert!(v.toml.is_empty() && v.json.is_null());
        let why = v.error.unwrap();
        assert!(why.contains("(line ") && !why.contains(&psk), "{why}");
        let b = backup(&d);
        assert!(!b.to_string().contains(&psk), "{b}");
        assert!(b["files"].get("node").is_none());
        assert!(
            b["left_out"]["node"]
                .as_str()
                .unwrap()
                .contains("node.toml")
        );
        let refused = [
            write(
                &d,
                "node",
                &json!({"health": {"processes": ["b.exe"]}}),
                None,
            )
            .unwrap_err(),
            write_text(&d, "node", "[health]\nprocesses = []\n", None).unwrap_err(),
            set_node(&d, &json!({"keep_awake": false}), None).unwrap_err(),
            remove(&d, "node").unwrap_err(),
            set_enabled(&d, "node", true).unwrap_err(),
        ];
        for e in refused {
            let e = e.to_string();
            assert!(e.contains("fix the file") && !e.contains(&psk), "{e}");
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            bad,
            "left as it was"
        );
        // The modules' warnings say where only, too.
        let l = crate::link::modules::load(&d);
        assert!(!l.warnings.is_empty());
        assert!(
            l.warnings.iter().all(|w| !w.contains(&psk)),
            "{:?}",
            l.warnings
        );
        // Module files are still written.
        write_text(&d, "m", "[health]\nprocesses = []\n", None).unwrap();
    }

    /// A backup's Node part is the machine's own values (`own.toml`), not the settings in
    /// effect: a value the active site pushed isn't taken as the machine's own.
    #[test]
    fn a_backup_takes_the_machines_own_values() {
        let d = tmp("backup-own");
        // In effect: keep_awake off and four threads, pushed by the site.
        std::fs::write(
            d.join("node.toml"),
            "name = \"BOOTH\"\nkeep_awake = false\nsite = \"site-1\"\nserver = \"10.0.0.5\"\n\
             [video]\nthreads = 4\n[health]\nprocesses = [\"a.exe\"]\n",
        )
        .unwrap();
        std::fs::write(d.join("own.toml"), "name = \"BOOTH\"\nkeep_awake = true\n").unwrap();
        let b = backup(&d);
        let t: toml::Table = toml::from_str(b["files"]["node"].as_str().unwrap()).unwrap();
        assert_eq!(
            t["keep_awake"].as_bool(),
            Some(true),
            "the machine's own value"
        );
        assert!(
            t.get("video").is_none(),
            "a pushed table isn't the machine's"
        );
        assert_eq!(t["name"].as_str(), Some("BOOTH"));
        assert_eq!(
            t["health"]["processes"][0].as_str(),
            Some("a.exe"),
            "the modules' part"
        );
        assert!(t.get("site").is_none() && t.get("server").is_none());
        assert!(b["left_out"].as_object().unwrap().is_empty());
        // An own.toml that doesn't read: the Node's part left out and said.
        std::fs::write(d.join("own.toml"), "keep_awake = [\n").unwrap();
        let b = backup(&d);
        assert!(b["files"].get("node").is_none());
        assert!(b["left_out"]["node"].as_str().unwrap().contains("own.toml"));
    }

    #[test]
    fn what_needs_a_restart() {
        let a: crate::link::modules::Settings =
            toml::from_str("name = \"a\"\n[outbox]\nmax_mb = 10").unwrap();
        let mut b = a.clone();
        assert!(restart_needed(&a, &b, "a", "HOST").is_empty());
        b.outbox = None;
        b.name = Some("b".into());
        assert_eq!(
            restart_needed(&a, &b, "a", "HOST"),
            ["the machine's name", "the outbox's limit"]
        );
    }

    /// N12 (Beta36): the name is listed only when it differs from the one the Node runs
    /// with, not whenever the file's `name` differs from the file at the start.
    #[test]
    fn the_name_needs_a_restart_only_when_it_differs_from_the_running_one() {
        let none: crate::link::modules::Settings = toml::from_str("").unwrap();
        let node2: crate::link::modules::Settings = toml::from_str("name = \"NODE2\"").unwrap();
        let other: crate::link::modules::Settings = toml::from_str("name = \"Desk\"").unwrap();
        // Running on the computer's name; the file now names it the same (a `module set
        // node`, `module on node`, the Node saving its document): nothing to restart for.
        assert!(restart_needed(&none, &node2, "NODE2", "NODE2").is_empty());
        // Unchanged.
        assert!(restart_needed(&node2, &node2, "NODE2", "NODE2").is_empty());
        assert!(restart_needed(&none, &none, "NODE2", "NODE2").is_empty());
        // Set to the same with spaces round it: the same name.
        let spaced: crate::link::modules::Settings = toml::from_str("name = \" NODE2 \"").unwrap();
        assert!(restart_needed(&none, &spaced, "NODE2", "NODE2").is_empty());
        // Really another.
        assert_eq!(
            restart_needed(&node2, &other, "NODE2", "NODE2"),
            ["the machine's name"]
        );
        // Changed and changed back.
        assert!(restart_needed(&other, &node2, "NODE2", "NODE2").is_empty());
        // Taken out while running on a set name: the computer's at the next start.
        assert_eq!(
            restart_needed(&other, &none, "Desk", "NODE2"),
            ["the machine's name"]
        );
        assert!(restart_needed(&node2, &none, "NODE2", "NODE2").is_empty());
    }
}
