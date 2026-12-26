//! The named API keys' file, what a restore keeps or switches off, and the keys' methods.

use super::*;

/// The named API keys in the folder `dir`: `[{id, name, aud, scope, created, by,
/// revoked}]`; none when there is no file yet, an error when it can't be read (left in
/// place: its revoked keys must stay revoked, so nothing is written over it and no "not
/// before" of a revoked key is dropped meanwhile).
pub(super) const API_KEYS_FILE: &str = "api_keys.json";

pub(super) fn api_keys_in(dir: &std::path::Path) -> Result<Vec<Value>, SiteError> {
    let path = dir.join(API_KEYS_FILE);
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b)
            .map_err(|e| unread(format!("{}: can't be read: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        // (There, and not readable now: tried again later.)
        Err(e) => Err(Code::Busy.why(format!("{}: {e}", path.display()))),
    }
}

/// Our own fault: the keys' file is damaged, or can't be written.
fn unread(why: String) -> SiteError {
    Code::Internal.why(why)
}

/// No named API key has that id.
fn no_key(id: &str) -> SiteError {
    Code::NotFound.why(format!("no API key {id:?}"))
}

/// A named API key's `name` in `v`, at its making and at a rename: trimmed, 1 to
/// [`MAX_KEY_NAME`] characters.
pub(super) fn key_name(v: &Value) -> Result<&str, SiteError> {
    let name = v["name"].as_str().map(str::trim).unwrap_or("");
    if name.is_empty() || name.chars().count() > MAX_KEY_NAME {
        return Err(format!("name: 1 to {MAX_KEY_NAME} characters").into());
    }
    Ok(name)
}

/// The named API keys' last uses are written into their file at most this often, and at the
/// stop: what a Site Manager that ends without a stop loses of them.
pub(crate) const KEY_USE_SAVE: std::time::Duration = std::time::Duration::from_secs(600);

/// The named API keys' last uses not in their file yet. (Each use wrote the whole file, and
/// had the state folder looked through for its store.)
#[derive(Default)]
pub(crate) struct KeyUses {
    /// By key id: when (seconds since 1970), and the machine.
    unsaved: std::collections::BTreeMap<String, (u64, String)>,
    /// When the first of them came, or their last write failed.
    since: Option<std::time::Instant>,
}

impl KeyUses {
    /// Key `id` used on `machine` at `at`.
    fn note(&mut self, id: &str, machine: &str, at: u64) {
        self.unsaved.insert(id.to_owned(), (at, machine.to_owned()));
        self.since.get_or_insert_with(std::time::Instant::now);
    }

    /// The keys in `list` with these uses.
    fn put_in(&self, list: &mut [Value]) {
        for k in list {
            let Some((at, machine)) = k["id"].as_str().and_then(|id| self.unsaved.get(id)) else {
                continue;
            };
            if k["last_used"].as_u64().is_none_or(|t| t <= *at) {
                k["last_used"] = json!(at);
                k["last_machine"] = json!(machine);
            }
        }
    }

    /// `list` was written: the uses in it (and those of keys not in it) are done with; one
    /// that came meanwhile waits for the next write.
    fn written(&mut self, list: &[Value]) {
        self.unsaved.retain(|id, (at, machine)| {
            list.iter().any(|k| {
                let used = k["last_used"].as_u64();
                k["id"] == id.as_str()
                    && (used.is_none_or(|t| t < *at)
                        || (used == Some(*at) && k["last_machine"] != machine.as_str()))
            })
        });
        self.since = (!self.unsaved.is_empty()).then(std::time::Instant::now);
    }
}

/// The "not before" options of the revoked keys still within their life (kept).
pub(super) fn revoked_key_options(
    dir: &std::path::Path,
) -> Result<std::collections::BTreeSet<String>, SiteError> {
    let now = idn_common::epoch::secs();
    Ok(api_keys_in(dir)?
        .iter()
        .filter(|k| k["revoked"] == true && key_holds(k, now))
        .filter_map(|k| k["id"].as_str())
        .map(|id| token::not_before_key(&format!("key:{id}")))
        .collect())
}

/// Whether API key `id` is stopped on `authority`: its "not before" is set there. The
/// list's `revoked` alone stops nothing ([`verify_site_token`] reads only the option).
pub(super) fn key_stopped(authority: &idn_authority::Authority, id: &str) -> bool {
    token::not_before(&authority.options(), "", &format!("key:{id}")).is_some()
}

/// Every key the list in `dir` calls revoked (and still within its life) stopped on
/// `authority`: one whose "not before" is missing gets it now. The two are written one
/// after the other and kept in two places (the list a file, the option in the store), so
/// a backup taken between the two writes, or a store put back from before the revoke,
/// holds a key listed as revoked that still works. Done at each
/// start. Returns how many were stopped.
pub(super) fn mend_revoked_keys(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
) -> Result<usize, String> {
    let now = idn_common::epoch::secs();
    let mut mended = 0;
    for k in api_keys_in(dir)? {
        let Some(id) = k["id"].as_str() else { continue };
        if k["revoked"] != true || !key_holds(&k, now) || key_stopped(authority, id) {
            continue;
        }
        authority
            .set_option(
                &OptionScope::Site,
                &token::not_before_key(&format!("key:{id}")),
                &(now + 1).to_string(),
            )
            .map_err(|e| e.to_string())?;
        mended += 1;
    }
    Ok(mended)
}

/// The start's step for [`mend_revoked_keys`] (every way a Site Manager starts), what was
/// done said with `say`.
pub(crate) fn stop_revoked_keys_at_start(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    say: &(dyn Fn(String) + Send + Sync),
) {
    match mend_revoked_keys(authority, dir) {
        Ok(0) => {}
        Ok(n) => say(format!(
            "{n} revoked API key(s) were not stopped in the store: stopped now"
        )),
        Err(e) => say(format!("the revoked API keys could not be checked: {e}")),
    }
}

/// A restore's note ([`idn_open_protocol::backup::mark_renew`]) that says the backup's API
/// keys are kept.
pub const KEEP_API_KEYS: &str = "keep-api-keys";

/// After a restore into the stopped Site Manager's folder `dir`: every named API key the
/// backup lists as working is listed as revoked (the next start stops each,
/// [`mend_revoked_keys`]). A backup knows nothing of the keys revoked after it was made,
/// and those came back working, a leaked administrator key among them;
/// which those were can't be told from the backup, so all go unless the person restoring
/// keeps them ([`KEEP_API_KEYS`]). Paired devices and users aren't keys: nothing is paired
/// again. Returns how many were switched off.
pub fn switch_off_api_keys(dir: &std::path::Path) -> std::io::Result<usize> {
    let mut list = api_keys_in(dir).map_err(std::io::Error::other)?;
    let now = idn_common::epoch::secs();
    let mut off = 0;
    for k in list.iter_mut().filter(|k| k["revoked"] != true) {
        k["revoked"] = json!(true);
        k["revoked_at"] = json!(now);
        k["revoked_by"] = json!("restore");
        off += 1;
    }
    if off > 0 {
        let data = serde_json::to_vec_pretty(&list).map_err(std::io::Error::other)?;
        idn_common::fsutil::write_private(&dir.join(API_KEYS_FILE), &data)?;
        crate::files::changed(dir);
    }
    Ok(off)
}

/// Whether a restore from the command line keeps the backup's API keys: with `keep` (its
/// `--keep-api-keys`) yes; else the person at a terminal is asked, and switching them off
/// is the answer when they just press Enter, or when nobody can be asked.
pub fn keep_api_keys_asked(keep: bool) -> bool {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};
    if keep {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!(
        "Switch off the API keys in this backup? Any revoked since it was made would work \
         again. Paired devices and users stay as they are. [Y/n] "
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    matches!(line.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

/// A restore's note that says the backup's login tokens are kept (beside
/// [`KEEP_API_KEYS`]: a note holds either, both or neither, as words).
pub const KEEP_LOGIN_TOKENS: &str = "keep-login-tokens";

/// Whether a restore's `note` has `word` ([`KEEP_API_KEYS`], [`KEEP_LOGIN_TOKENS`]).
pub(crate) fn note_has(note: &str, word: &str) -> bool {
    note.split_whitespace().any(|w| w == word)
}

/// A restore's note for what the person restoring keeps.
pub fn restore_note(keep_api_keys: bool, keep_login_tokens: bool) -> String {
    let mut words = Vec::new();
    if keep_api_keys {
        words.push(KEEP_API_KEYS);
    }
    if keep_login_tokens {
        words.push(KEEP_LOGIN_TOKENS);
    }
    words.join(" ")
}

/// In the Site Manager's folder while every person's tokens are still to be switched off
/// after a restore ([`mark_logins_off`]).
pub(super) const LOGINS_OFF_FILE: &str = "logins-off.pending";

/// After a restore into the folder `dir`: every person's tokens issued until the next
/// start are to be switched off then ([`switch_off_logins`]; it needs the site authority,
/// which a stopped Site Manager's folder doesn't have open). A backup knows nothing of the
/// tokens withdrawn after it was made (a user removed, a password changed), and those
/// came back working; which those were can't be told from the backup, so all go unless
/// the person restoring keeps them ([`KEEP_LOGIN_TOKENS`]). People sign in again;
/// machines and API keys are not touched.
pub fn mark_logins_off(dir: &std::path::Path) -> std::io::Result<()> {
    let path = dir.join(LOGINS_OFF_FILE);
    // (Not empty: an empty one is done, [`crate::files::says`].)
    idn_common::fsutil::write_private(&path, b"pending\n")?;
    // (Written as root: the service's, so it can take it away.)
    crate::give_dir_owner(dir, &path)?;
    crate::files::changed(dir);
    Ok(())
}

/// At each start, before anything is served: when a restore asked for it
/// ([`mark_logins_off`]), every person's tokens issued until now are withdrawn on
/// `authority` (the site option [`token::NOT_BEFORE_USERS`], which every machine gets),
/// and the mark goes. `Ok(true)`: withdrawn. `Err`: not written, the mark stays and the
/// next start tries again.
pub(crate) fn switch_off_logins(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
) -> Result<bool, String> {
    if !crate::files::says(dir, LOGINS_OFF_FILE) {
        return Ok(false);
    }
    authority
        .set_option(
            &OptionScope::Site,
            token::NOT_BEFORE_USERS,
            &(idn_common::epoch::secs() + 1).to_string(),
        )
        .map_err(|e| e.to_string())?;
    crate::files::end(dir, LOGINS_OFF_FILE).map_err(|e| format!("{LOGINS_OFF_FILE}: {e}"))?;
    Ok(true)
}

/// The start's step for [`switch_off_logins`] (every way a Site Manager starts: with the
/// LAN's side, `host::start`, or link-only, a sidecar or tenant), what was done said with
/// `say`.
pub(crate) fn switch_off_logins_at_start(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    say: &(dyn Fn(String) + Send + Sync),
) {
    match switch_off_logins(authority, dir) {
        Ok(false) => {}
        Ok(true) => {
            say("restored: the backup's login tokens switched off (people sign in again)".into())
        }
        Err(e) => say(format!(
            "restored: the backup's login tokens not switched off (tried again at the next \
             start): {e}"
        )),
    }
}

/// Whether a restore from the command line keeps the backup's login tokens: with `keep`
/// (its `--keep-login-tokens`) yes; else the person at a terminal is asked, and switching
/// them off is the answer when they just press Enter, or when nobody can be asked.
pub fn keep_login_tokens_asked(keep: bool) -> bool {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};
    if keep {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!(
        "Switch off the login tokens in this backup? Any withdrawn since it was made would \
         work again. People sign in again; machines stay as they are. [Y/n] "
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    matches!(line.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

// --- Login tokens revoked one by one (§SM.3.5) --------------------------------------------
//
// Every login token the Site Manager signs is recorded in the site's store (its id, user,
// engine, machine, scope and times; never the token), so a person at the command line can
// list the live ones and revoke chosen ones by their ids: each a site option
// `tokens.revoked.<jti>` every machine gets, which every check of a token reads
// (`token::verify`). The command line only marks them, in a private file in the folder
// (the built-in database), or as notes in the database (the state in Postgres); the next
// start sets the options before anything is served (it opens the site authority, which
// the command line doesn't), and with Postgres a running one within 5 seconds (its panel's
// look, else `host::CommandLineFollow`: a sidecar, a tenant, one without its panel).

/// The named API keys' file (beside the users): their ids, names, audiences and scopes,
/// never the keys themselves (shown once, when made).
impl State {
    pub(super) fn api_keys_path(&self) -> std::path::PathBuf {
        self.dir.join(API_KEYS_FILE)
    }

    /// The named API keys ([`api_keys_in`]), with their last uses not written yet.
    pub(super) fn api_keys_checked(&self) -> Result<Vec<Value>, SiteError> {
        // (The file read under the uses' lock: not between their write and their going.)
        let uses = self.key_uses.lock_ok();
        let mut list = api_keys_in(&self.dir)?;
        uses.put_in(&mut list);
        Ok(list)
    }

    /// The application's link API key (`IDN_API_KEY`, else `<dir>/api.key`, [`crate::link::api_key`])
    /// as the key list shows it beside the named keys, when there is one: `{id: "link",
    /// name: "IDN_API_KEY", kind: "link", aud: {engine: "*"}, scope: "admin", revoked:
    /// false, revocable: false}`. Never the key; it ends when the variable or the file is
    /// changed, not here. Its callers are audited as `key:link`.
    pub(crate) fn link_key_entry(&self) -> Option<Value> {
        let from_env =
            idn_common::switches::value("IDN_API_KEY").is_some_and(|k| !k.trim().is_empty());
        let file = self.dir.join("api.key");
        if !from_env && !file.is_file() {
            return None;
        }
        let created = (!from_env)
            .then(|| std::fs::metadata(&file).and_then(|m| m.modified()).ok())
            .flatten()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        Some(json!({
            "id": "link", "name": "IDN_API_KEY", "kind": "link",
            "aud": {"engine": "*", "machine": null}, "scope": "admin",
            "created": created, "expires": null, "by": if from_env { "environment" } else { "api.key" },
            "revoked": false, "revocable": false, "last_used": null,
        }))
    }

    /// [`api_keys_checked`](Self::api_keys_checked) for showing: none when it can't be
    /// read (said in the log).
    pub(crate) fn api_keys(&self) -> Vec<Value> {
        self.api_keys_checked().unwrap_or_else(|e| {
            self.log(&format!("panel: the API keys: {e}"));
            Vec::new()
        })
    }

    pub(super) fn store_api_keys(&self, list: &[Value]) -> Result<(), SiteError> {
        self.write_api_keys(list)?;
        crate::files::changed(&self.dir);
        Ok(())
    }

    /// The keys' file written; the site's store isn't told ([`crate::files::changed`]).
    fn write_api_keys(&self, list: &[Value]) -> Result<(), SiteError> {
        let data = serde_json::to_vec_pretty(list).map_err(|e| unread(e.to_string()))?;
        idn_common::fsutil::write_private(&self.api_keys_path(), &data)
            .map_err(|e| unread(format!("saving the API keys: {e}")))?;
        self.key_uses.lock_ok().written(list);
        Ok(())
    }

    /// `POST /api/v1/api_key {name, aud: {engine, machine?}, scope}` (admin): a named,
    /// long-lived key (Stream Deck, Companion); the key in the answer
    /// only.
    pub(crate) fn api_key_new(&self, v: &Value, by: &str) -> Result<Value, SiteError> {
        let name = key_name(v)?;
        let ask = Ask::parse(&json!({"aud": v["aud"], "scope": v["scope"]}))?;
        let life = match &v["days"] {
            Value::Null => token::MAX_KEY_LIFE,
            d => {
                d.as_u64()
                    .filter(|d| (1..=3650).contains(d))
                    .ok_or("days: 1 to 3650")?
                    * 86_400
            }
        };
        let now = idn_common::epoch::secs();
        let _one = self.keys_lock.lock_ok();
        let mut list = self.api_keys_checked()?;
        // Keys past their life are gone for good (revoked or not): dropped from the list.
        list.retain(|k| key_holds(k, now));
        if list.iter().filter(|k| k["revoked"] != true).count() >= MAX_API_KEYS {
            return Err(Code::TooMany.why(format!("at most {MAX_API_KEYS} API keys")));
        }
        let id = idn_open_protocol::random::token_hex(6);
        let (tok, c) = self.authority.issue_key(
            &id,
            name,
            &ask.engine,
            &ask.machine,
            ask.scope.clone(),
            life,
        )?;
        list.push(json!({
            "id": id, "name": name,
            "aud": {"engine": c.engine, "machine": c.machine},
            "scope": c.scope.as_string(), "created": c.iat, "expires": c.exp, "by": by,
            "revoked": false, "last_used": null,
        }));
        self.store_api_keys(&list)?;
        Ok(
            json!({"ok": true, "id": id, "key": tok, "scope": c.scope.as_string(),
                  "aud": {"engine": c.engine, "machine": c.machine}}),
        )
    }

    /// `POST /api/v1/api_key_revoke {id}` (admin): the key stops at once on every machine.
    pub(crate) fn api_key_revoke(&self, v: &Value) -> Result<(), SiteError> {
        let id = v["id"].as_str().unwrap_or("");
        let _one = self.keys_lock.lock_ok();
        let mut list = self.api_keys_checked()?;
        // (One listed as revoked that isn't stopped can be revoked again: it answered
        // "no API key" while the key went on working.)
        let i = list
            .iter()
            .position(|k| {
                k["id"] == id && (k["revoked"] != true || !key_stopped(&self.authority, id))
            })
            .ok_or_else(|| no_key(id))?;
        let before = list[i].clone();
        list[i]["revoked"] = json!(true);
        list[i]["revoked_at"] = json!(idn_common::epoch::secs());
        // The list saved first: its "not before" is kept from pruning only while the list
        // says revoked (`revoked_key_options`), so one set with the list unsaved would be
        // dropped later and the key work again.
        self.store_api_keys(&list)?;
        // (Its "not before" a second on: a key made in the same second, its `iat` that
        // second, stopped too. A key is never issued again under its id.)
        if let Err(e) = self.authority.set_option(
            &OptionScope::Site,
            &token::not_before_key(&format!("key:{id}")),
            &(idn_common::epoch::secs() + 1).to_string(),
        ) {
            // Not stopped: listed as not revoked again, so a retry finds it.
            list[i] = before;
            return Err(match self.store_api_keys(&list) {
                Ok(()) => unread(format!("the key isn't stopped ({e}): revoke it again")),
                Err(u) => unread(format!(
                    "the key isn't stopped ({e}), though listed as revoked ({u})"
                )),
            });
        }
        Ok(())
    }

    /// `POST /api/v1/api_key_rename {id, name}` (admin): the name the list shows, taken as
    /// at the key's making ([`key_name`]). Refused for a key not listed, revoked or past
    /// its life. The key itself is unchanged: its tokens go on working and still carry
    /// the name it was made with.
    pub(crate) fn api_key_rename(&self, v: &Value) -> Result<(), SiteError> {
        let id = v["id"].as_str().unwrap_or("");
        let name = key_name(v)?;
        let _one = self.keys_lock.lock_ok();
        let mut list = self.api_keys_checked()?;
        let k = list
            .iter_mut()
            .find(|k| k["id"] == id)
            .ok_or_else(|| no_key(id))?;
        if k["revoked"] == true {
            return Err(Code::Conflict.why(format!("API key {id:?} is revoked")));
        }
        if !key_holds(k, idn_common::epoch::secs()) {
            return Err(Code::Conflict.why(format!("API key {id:?} has ended")));
        }
        k["name"] = json!(name);
        self.store_api_keys(&list)
    }

    /// A machine asked for its newest release (idn-node.md §N.42): answered through its
    /// settings, `update_available` (empty: none for its product and track).
    pub(crate) fn answer_update_check(&self, fp: &str, product: &str) {
        let track = crate::updates::machine_track(&self.authority, fp);
        let v = self.updates.newest_for(product, &track).unwrap_or_default();
        let _ = self.authority.set_node(
            fp,
            &[("update_available", v.as_str())],
            std::time::Duration::from_secs(5),
        );
    }

    /// A named API key used on `machine` (idn-node.md §N.42): its `last_used` (seconds
    /// since 1970) and `last_machine`. Kept in memory, written by
    /// [`save_key_uses`](Self::save_key_uses) or with the next change of the keys.
    pub(crate) fn key_used(&self, id: &str, machine: &str) {
        self.key_uses
            .lock_ok()
            .note(id, machine, idn_common::epoch::secs());
    }

    /// The keys' last uses written into their file: those waiting [`KEY_USE_SAVE`], or with
    /// `stopping` all of them (what is changed in the folder is sent to the site's store
    /// after everything has stopped). Not written: said, and tried again as long after.
    pub(crate) fn save_key_uses(&self, stopping: bool) {
        let due = |since: std::time::Instant| stopping || since.elapsed() >= KEY_USE_SAVE;
        if !self.key_uses.lock_ok().since.is_some_and(due) {
            return;
        }
        let _one = self.keys_lock.lock_ok();
        let saved = self.api_keys_checked().and_then(|list| match stopping {
            // (No key: nothing to write, no file made for it.)
            _ if list.is_empty() => {
                self.key_uses.lock_ok().written(&list);
                Ok(())
            }
            true => self.write_api_keys(&list),
            false => self.store_api_keys(&list),
        });
        if let Err(e) = saved {
            self.key_uses.lock_ok().since = Some(std::time::Instant::now());
            self.log_named(&format!(
                "site manager: the API keys' last uses not saved: {e}"
            ));
        }
    }
}
