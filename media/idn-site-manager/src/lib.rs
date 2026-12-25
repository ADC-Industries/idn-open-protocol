//! The IDN Site Manager's panel (idn-site-manager.md §SM.3.8): the central page
//! for every machine of the site, served by the Discovery Server that runs the site
//! authority, over HTTPS, opened with one site password.

use idn_common::sync::LockOk as _;
pub mod updates;

use idn_authority::Authority;
pub use idn_common::code::Code;
/// Why a call of the Site Manager was refused: its code for a program, its text for a
/// person.
pub use idn_common::code::Refusal as SiteError;
use idn_open_protocol::trust::OptionScope;
use idn_web::{self as web, Logins, PasswordChecks, Request, Response, Sessions};
use std::collections::VecDeque;
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod attention;
mod backups;
mod cloud;
#[cfg(test)]
mod dts;
mod machine_ops;
pub mod machines;
mod matrix;
pub mod mqtt_site;
mod netaudio;
mod netaudio_pool;
mod reach;
mod requests;
mod saved;
mod settings;
mod site_api;
pub mod site_lists;
pub mod site_settings;
mod site_state;
mod status;
mod storage;
mod sync;
mod tokens;
mod topics;
mod voice;
/// The audiences of the Site Manager's own `/api/…` API for named keys and access tokens
/// (§SM.3.5, §SM.11), and of Voice's sign-in with a site token (§SM.12); a site token
/// checked, with its holder's role (`host::Handle::verify_token`); the live login tokens
/// listed and revoked one by one from the command line (§SM.3.5).
pub use tokens::{
    IssuedToken, KEEP_API_KEYS, KEEP_LOGIN_TOKENS, MAX_ISSUED, SITE_API, SiteToken, VOICE_APP,
    chosen_tokens, is_token_id, keep_api_keys_asked, keep_login_tokens_asked, live_tokens_stopped,
    mark_logins_off, restore_note, revoke_pending, revoke_tokens_stopped, switch_off_api_keys,
    token_lines, utc_text,
};
pub use voice::{VoiceFeatures, VoiceSession};

mod commands;
pub mod config;
pub mod discovery_server;
mod events;
mod files;
mod front;
pub mod host;
pub mod host_api;
pub mod journal;
pub mod link;
mod ops;
pub mod presets;
pub mod typed;
pub mod users;
mod waiting;
pub mod watch;
/// The `/metrics` token's SHA-256 (hex) in the Site Manager's folder (N5).
const METRICS_TOKEN: &str = "metrics-token";

/// The settings a machine may be sent from the panel's forms, copies and templates
/// (idn-site-manager.md §SM.5.1), checked: known keys only (the Node checks their values). A PIN in clear
/// (`pin`) becomes its hash (`panel_pin`; "none": no PIN; empty: unchanged, left out, as a
/// form posted with its PIN field blank); a hash passes as it is.
fn machine_settings(
    v: &serde_json::Value,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let Some(o) = v.as_object() else {
        return Err("settings: an object of names and values".into());
    };
    let groups = [
        "audio.",
        "capture.",
        "sitelink.",
        "aes67.",
        "listen.",
        "data.",
        "omt.",
        "captions.",
        "netaudio.",
        "apps.",
        "video.",
        // Routers (§N.29): the list and switching one (operators may switch, idn-site-manager.md §SM.3).
        "routers.",
    ];
    let single = [
        "require",
        "approve_programs",
        "clock",
        "clock_domain",
        "clock_protocol",
        // The machine's own sample rate; empty: the site's (§N.40).
        "audio_rate",
        "services_off",
        "panel_site_only",
    ];
    let mut out = serde_json::Map::new();
    for (k, v) in o {
        let v = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => return Err(format!("{k}: text, a number or true/false")),
        };
        match k.as_str() {
            "pin" => {
                let p = v.trim();
                // Empty: unchanged (a UI posting its whole form with the PIN field blank
                // cleared every machine's PIN).
                if p.is_empty() {
                    continue;
                }
                // "none": no PIN (just the button), as the page's forms had it.
                let h = if p.eq_ignore_ascii_case("none") {
                    String::new()
                } else if (4..=32).contains(&p.chars().count()) {
                    web::hash_password(p).map_err(|e| e.to_string())?
                } else {
                    return Err("the PIN: 4 to 32 characters".into());
                };
                out.insert("panel_pin".into(), h.into());
            }
            "panel_pin" if v.is_empty() || v.starts_with("$argon2") => {
                out.insert(k.clone(), v.into());
            }
            // Empty (a template's form with no value): left out, not sent to every Node
            // (which refused the whole message).
            "clock_protocol" if v.is_empty() => {}
            "clock_protocol" if idn_open_protocol::ptp::Protocol::parse(&v).is_none() => {
                return Err("clock_protocol: auto, v2, v1 or both".into());
            }
            "audio_rate" if !v.is_empty() && idn_open_protocol::node::rate::parse(&v).is_none() => {
                return Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)".into());
            }
            _ if single.contains(&k.as_str()) => {
                out.insert(k.clone(), v.into());
            }
            _ if groups.iter().any(|g| {
                k.strip_prefix(g).is_some_and(|r| {
                    !r.is_empty() && r.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                })
            }) =>
            {
                out.insert(k.clone(), v.into());
            }
            _ => return Err(format!("{k}: not a setting the Site Manager sends")),
        }
    }
    Ok(out)
}

/// A Node report's settings for the panel's forms (§N.11.3): each group's attributes —
/// `audio`, `capture`, `sitelink`, `aes67`, `listen`, `data`, `apps`, `panel` (the simple-mode PIN:
/// set or not, the site's or not; never the hash), `services` (`off`) — and `approve_programs`.
fn settings_json(e: &idn_open_protocol::xml::Element) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for g in [
        "audio", "capture", "sitelink", "aes67", "listen", "data", "omt", "captions", "netaudio",
        "routers", "apps", "panel", "services", "update",
    ] {
        // A machine older than updates reports none: null, not empty (the page says so).
        if g == "update" && e.child(g).is_none() {
            m.insert(g.into(), serde_json::Value::Null);
            continue;
        }
        let o: serde_json::Map<String, serde_json::Value> = e
            .child(g)
            .map(|c| {
                c.attrs
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect()
            })
            .unwrap_or_default();
        m.insert(g.into(), serde_json::Value::Object(o));
    }
    m.insert(
        "approve_programs".into(),
        serde_json::Value::Bool(e.attr("approve_programs") == Some("true")),
    );
    // Every service these settings make, with its switch (§N.14.4): as the machine
    // reports them (`runs` is its own: the display service from boot is Linux's alone).
    let list: Vec<serde_json::Value> = e
        .children_named("service")
        .filter_map(|s| {
            let flag = |k: &str| s.attr(k) == Some("true");
            Some(
                serde_json::json!({"id": s.attr("id")?, "kind": s.attr("kind").unwrap_or(""),
                "title": s.attr("title").unwrap_or(""), "on": flag("on"), "auto": flag("auto"),
                "runs": s.attr("runs").unwrap_or("session")}),
            )
        })
        .collect();
    m.insert("services_list".into(), list.into());
    serde_json::Value::Object(m)
}

/// A site's backup (§SM.8) of a stopped Site Manager's folder `dir`: as the running one
/// makes it ([`backup_skip`] left out, its database without the audit), encrypted with
/// `passphrase`. Refused when the state is in Postgres.
pub fn backup_stopped(dir: &Path, passphrase: &str) -> io::Result<Vec<u8>> {
    backups::make_stopped(dir, &backup_skip(), passphrase)
}

/// What a site's backup leaves out (idn-site-manager.md §SM.8), by path in the Site
/// Manager's folder: crash reports, logs and the audit, releases, large files, a
/// restore waiting for the next start, and what is this machine's own (its key, work
/// folders, the backup's passphrase). From the one list of what lies there
/// ([`idn_open_protocol::state_table`]).
pub fn backup_skip() -> Vec<&'static str> {
    idn_open_protocol::state_table::backup_skip()
}

/// The panel's default port (idn-site-manager.md §SM.3.8).
pub const PANEL_PORT: u16 = idn_common::ports::SITE_MANAGER;

/// The file in the authority's directory that holds the site password's hash.
const PASSWORD_FILE: &str = web::SITE_PASSWORD_FILE;

/// The site password the environment gives (`IDN_SITE_PASSWORD`), for every way the Site
/// Manager starts; `None` when unset, or when it is the example's placeholder
/// (`change-me-please`: a published password lets anyone in), which is logged.
pub fn env_site_password() -> Option<String> {
    let p = idn_common::switches::value("IDN_SITE_PASSWORD")?;
    if p == "change-me-please" {
        idn_open_protocol::log::log(
            "IDN_SITE_PASSWORD not taken: it is the example's placeholder; set your own",
        );
        return None;
    }
    Some(p)
}

/// Beside the site password while a reset from the command line says what happens to the
/// administrator's tokens ([`set_password_choosing`]): `keep` or `remove`, and the hash it
/// is for ([`choice_text`]).
pub(crate) const ADMIN_TOKENS_CHOICE: &str = "admin-tokens.choice";

/// The site password reset from the command line (`admin-password`), with what happens to
/// the administrator's tokens and sessions: kept (`keep_tokens`), or withdrawn. The choice
/// is written first, then the password; the Site Manager that sees the changed password
/// (running: within 5 seconds, any way it runs; stopped: at its next start) does as it
/// says, for that one change only ([`admin_tokens_kept`]). With the state in Postgres the
/// two go into its database
/// first as well ([`PASSWORD_NOTE`]), so a Site Manager whose folder isn't this one sees
/// them too ([`take_password_note`]). A password put in place any other way has no
/// choice beside it: the tokens are withdrawn, as before.
pub fn set_password_choosing(dir: &Path, password: &str, keep_tokens: bool) -> io::Result<()> {
    web::PasswordGate::check_password_rules(password).map_err(|_| {
        idn_common::err::invalid_input(format!(
            "the site password needs {} characters or more",
            web::PasswordGate::MIN_PASSWORD
        ))
    })?;
    let beside = password_beside(dir)?;
    password_chosen(dir, beside.as_ref(), password, keep_tokens)
}

/// The database beside the Site Manager for a site password reset
/// ([`tokens::store_beside`]). A Postgres schema without the Site Manager's tables yet
/// (an installer's step before its first start) has none: the folder alone, whose files
/// that first start sends to the database (idn-store.md §ST.6).
fn password_beside(dir: &Path) -> io::Result<Option<idn_store::Store>> {
    match tokens::store_beside(dir, "the site password") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        r => r,
    }
}

/// [`set_password_choosing`] once the password is checked, with the database opened beside
/// the Site Manager `beside` when the state is in Postgres.
fn password_chosen(
    dir: &Path,
    beside: Option<&idn_store::Store>,
    password: &str,
    keep_tokens: bool,
) -> io::Result<()> {
    // One hash for the database and the folder: the Site Manager that sees both takes
    // them for one change.
    let hash = web::hash_password(password)?;
    if let Some(store) = beside {
        store.set_note(PASSWORD_NOTE, &password_note(&hash, keep_tokens))?;
    }
    put_password(dir, &hash, keep_tokens)
}

/// The site password reset from the command line (`admin-password`, its advanced choice)
/// keeping the administrator's tokens but `revoke`, chosen among their live ones
/// ([`chosen_tokens`]): the password checked first, then the chosen ones marked to be
/// revoked ([`revoke_pending`]: at the next start, or with the state in Postgres by the
/// running Site Manager too), then the password set as [`set_password_choosing`] sets it
/// with the tokens kept. Nothing is written when the password is refused or the mark
/// can't be written.
pub fn set_password_revoking(dir: &Path, password: &str, revoke: &[IssuedToken]) -> io::Result<()> {
    web::PasswordGate::check_password_rules(password).map_err(|_| {
        idn_common::err::invalid_input(format!(
            "the site password needs {} characters or more",
            web::PasswordGate::MIN_PASSWORD
        ))
    })?;
    let beside = password_beside(dir)?;
    tokens::mark_pending(beside.as_ref(), dir, revoke)?;
    password_chosen(dir, beside.as_ref(), password, true)
}

/// With the state in Postgres: the note of a site password reset from the command line
/// ([`set_password_choosing`]), `{"hash": "<the hash>", "tokens": "keep" | "remove"}`.
pub(crate) const PASSWORD_NOTE: &str = "admin-password";

/// [`PASSWORD_NOTE`]'s text.
fn password_note(hash: &str, keep_tokens: bool) -> String {
    serde_json::json!({"hash": hash, "tokens": if keep_tokens { "keep" } else { "remove" }})
        .to_string()
}

/// A [`PASSWORD_NOTE`] read: the hash, and whether the tokens are kept (only when it says
/// `keep`: anything else withdraws them). `None`: not a note with a password's hash.
fn read_password_note(text: &str) -> Option<(String, bool)> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let hash = v["hash"].as_str()?.trim();
    if !hash.starts_with("$argon2") || hash.contains(['\n', '\r']) {
        return None;
    }
    Some((hash.to_owned(), v["tokens"].as_str() == Some("keep")))
}

/// The choice, then the hash, in the folder `dir`, as the command line writes them there
/// ([`set_password_choosing`]), each given the folder's owner ([`give_dir_owner`]). The
/// choice names the hash it is for ([`choice_text`]): it holds for that one change only.
/// The hash not written: the choice taken away again.
fn put_password(dir: &Path, hash: &str, keep_tokens: bool) -> io::Result<()> {
    let choice = dir.join(ADMIN_TOKENS_CHOICE);
    let file = dir.join(PASSWORD_FILE);
    idn_common::fsutil::write_private(&choice, choice_text(hash, keep_tokens).as_bytes())?;
    let written = idn_common::fsutil::write_private(&file, hash.as_bytes())
        .and_then(|()| give_dir_owner(dir, &file));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&choice);
        return Err(e);
    }
    give_dir_owner(dir, &choice)?;
    crate::files::changed(dir);
    Ok(())
}

/// [`ADMIN_TOKENS_CHOICE`]'s text: `keep` or `remove`, then the SHA-256 of the password's
/// hash it is for.
fn choice_text(hash: &str, keep_tokens: bool) -> String {
    format!(
        "{} {}",
        if keep_tokens { "keep" } else { "remove" },
        idn_open_protocol::hash::sha256_hex(hash.trim().as_bytes())
    )
}

/// A file the command line wrote into the Site Manager's folder `dir` given the folder's
/// owner, when the command runs as root and the folder isn't root's (the service's own
/// user, `DynamicUser`; a container's): else the service can't read it.
/// Nothing otherwise, nor where there are no owners to give.
pub(crate) fn give_dir_owner(dir: &Path, file: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let me = std::fs::metadata("/proc/self")
            .map(|m| m.uid())
            .unwrap_or(u32::MAX);
        let top = std::fs::metadata(dir)?;
        if me == 0 && top.uid() != 0 {
            std::os::unix::fs::lchown(file, Some(top.uid()), Some(top.gid()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, file);
    Ok(())
}

/// With the state in Postgres (`store`): a site password reset from the command line
/// ([`PASSWORD_NOTE`]) put into the Site Manager's folder `dir` as the command line puts it
/// in its own (the choice, then the hash), so the change is followed as any other (at the
/// start [`users::follow_site_password`], running `State::sessions_follow_password`);
/// then the note taken. One whose hash is the folder's already (the command line wrote
/// this folder too) is only taken; a note that can't be read is taken and said, nothing
/// changed. `Ok(true)`: the folder's password changed. Nothing with the built-in
/// database.
pub(crate) fn take_password_note(store: &idn_store::Store, dir: &Path) -> io::Result<bool> {
    if !store.is_postgres() {
        return Ok(false);
    }
    let Some((_, text)) = store
        .notes(PASSWORD_NOTE)?
        .into_iter()
        .find(|(k, _)| k == PASSWORD_NOTE)
    else {
        return Ok(false);
    };
    let Some((hash, keep)) = read_password_note(&text) else {
        store.take_note(PASSWORD_NOTE, &text)?;
        return Err(idn_common::err::invalid_data(
            "the site password reset from the command line can't be read: dropped, \
             nothing changed",
        ));
    };
    let changed = put_reset(dir, &hash, keep)?;
    store.take_note(PASSWORD_NOTE, &text)?;
    Ok(changed)
}

/// A reset's `hash` and choice put in the folder `dir` ([`put_password`]) unless its password
/// is that one already; `Ok(true)`: put there. A password file that can't be read is written
/// over: the reset is how someone with access to the machine repairs it. (The reset waited
/// for the file to be readable, and nobody could sign in meanwhile.)
fn put_reset(dir: &Path, hash: &str, keep_tokens: bool) -> io::Result<bool> {
    if matches!(read_site_password_hash(dir), Ok(Some(h)) if h == hash) {
        return Ok(false);
    }
    put_password(dir, hash, keep_tokens)?;
    Ok(true)
}

/// Whether the site password's change just seen keeps the administrator's tokens
/// ([`set_password_choosing`]): the choice beside it, taken away as it is read. Kept only
/// when it says `keep` for `hash`, the one in the folder now ([`choice_text`]; the caller
/// has read it: while it can't be read the choice isn't looked at, and stays): a choice left
/// from a reset that never wrote its password, or from before another change, keeps
/// nothing. None there, or one that can't be read (said, after `log_name` when there is
/// one): not kept.
pub(crate) fn admin_tokens_kept(dir: &Path, hash: Option<&str>, log_name: Option<&str>) -> bool {
    let path = dir.join(ADMIN_TOKENS_CHOICE);
    let keep = match std::fs::read_to_string(&path) {
        Ok(c) => hash.is_some_and(|h| c.trim() == choice_text(h, true)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            link::server::log_as(
                log_name,
                &format!(
                    "site manager: {}: can't be read ({e}; written by another user, such as \
                     root?): the administrator's tokens not kept",
                    path.display()
                ),
            );
            false
        }
    };
    if std::fs::remove_file(&path).is_ok() {
        crate::files::changed(dir);
    }
    keep
}

/// Sets the site password (kept as an Argon2id hash in the authority's directory).
pub fn set_password(dir: &Path, password: &str) -> io::Result<()> {
    // The one minimum, as a user's and the engines' own LAN passwords.
    web::PasswordGate::check_password_rules(password).map_err(|_| {
        idn_common::err::invalid_input(format!(
            "the site password needs {} characters or more",
            web::PasswordGate::MIN_PASSWORD
        ))
    })?;
    web::set_site_password(dir, password)?;
    crate::files::changed(dir);
    Ok(())
}

/// The site password's file in the Site Manager's folder `dir` as it is now; `None` when
/// there is no file. Tried a few times; any other failure is an error, never "no password"
/// (one failed read signed everybody out and withdrew the administrator's tokens).
pub(crate) fn read_password_file(dir: &Path) -> io::Result<Option<Vec<u8>>> {
    let path = dir.join(PASSWORD_FILE);
    let mut pauses = [20, 80].into_iter();
    loop {
        match std::fs::read(&path) {
            Ok(b) => return Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => match pauses.next() {
                Some(ms) => std::thread::sleep(Duration::from_millis(ms)),
                None => return Err(e),
            },
        }
    }
}

/// The password's hash in what [`read_password_file`] read, if it holds one.
fn hash_in(file: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(file).ok()?.trim();
    text.starts_with("$argon2").then(|| text.to_owned())
}

/// The site password's hash in the Site Manager's folder `dir` (the built-in
/// administrator's), `None` when none is set; `Err` when nobody can tell now.
pub(crate) fn read_site_password_hash(dir: &Path) -> io::Result<Option<String>> {
    Ok(read_password_file(dir)?.as_deref().and_then(hash_in))
}

/// [`read_site_password_hash`] for a test.
#[cfg(test)]
pub(crate) fn site_password_hash(dir: &Path) -> Option<String> {
    read_site_password_hash(dir).expect("the password file read")
}

/// The running panel; stops when dropped.
pub struct SiteManagerPanel {
    state: Arc<State>,
    stop: Arc<AtomicBool>,
    /// The certificate's SHA-256 fingerprint, to compare with what browsers show.
    pub fingerprint: String,
    /// The port it listens on.
    pub port: u16,
    /// Its server's accept thread: dropped, the panel waits for it (the port free, the
    /// push channels ended).
    served: Option<std::thread::JoinHandle<()>>,
}

impl SiteManagerPanel {
    /// A typed command run for `user` (their role checked, the change audited as theirs):
    /// what the API answered, or why not.
    pub(crate) fn run(
        &self,
        user: &str,
        caller: &host_api::Caller,
        c: &typed::SiteCommand,
    ) -> Result<serde_json::Value, SiteError> {
        let r = web::Request {
            method: "POST".into(),
            path: format!("/api/v1/{}", c.path()),
            query: String::new(),
            headers: [
                ("x-idn-node".to_owned(), "1".to_owned()),
                ("x-idn-client".to_owned(), caller.client.clone()),
            ]
            .into(),
            body: c.body().to_string().into_bytes(),
            peer: std::net::IpAddr::from([127, 0, 0, 1]),
            tls: true,
        };
        // (The audit's `peer` and `client`: whom the host made it for.)
        let mut who = web::Who::host(user);
        who.peer = caller.address.clone();
        who.client = caller.client.clone();
        let resp = web::engine::handle_as(&self.state, r, who);
        if resp.status.starts_with('2') {
            Ok(serde_json::from_slice(&resp.body).unwrap_or_default())
        } else {
            Err(web::refusal_of(&resp))
        }
    }
}

impl SiteManagerPanel {
    /// Told to stop, not waited for: its server takes no more, its rounds end and the
    /// cloud copy ends at its next look. Dropped, it is waited for.
    pub(crate) fn tell_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.state.cloud_tell_stop();
        self.state.backups.tell_stop();
        self.state.storage.tell_stop();
    }
}

impl Drop for SiteManagerPanel {
    fn drop(&mut self) {
        self.tell_stop();
        if let Some(t) = self.served.take() {
            let _ = t.join();
        }
        // The cloud backup's copy, with its rclone in the folder: stopped with the Site
        // Manager, not left to whoever holds its state.
        self.state.cloud_stop();
        self.state.storage.stop();
    }
}

impl SiteManagerPanel {
    /// Serves the panel for `authority` (whose files are in `dir`, and whose Discovery
    /// Server listens on `ds_port`) on all interfaces at `port`. (IDN Voice is the Site
    /// Manager's, [`crate::host::start`]: not started here.) Its event log is the store's
    /// in `dir` (`site.redb`), the machines' alerts in it. What the running Site Manager
    /// ([`crate::host::start`]) tells of the authority's own events (joins, machines online
    /// and offline) is not told here. Its log lines carry no name: it serves no link.
    pub fn start(authority: Authority, dir: &Path, ds_port: u16, port: u16) -> io::Result<Self> {
        let store = idn_store::Store::open_redb(&dir.join("site.redb"))?;
        // The site's options in the site's one settings store (E6, §SM.5.4).
        let settings = site_settings::SiteSettings::open(&store)?;
        authority.keep_options_in(Arc::new(settings.clone()))?;
        let journal = journal::Journal::open(&store, None)?;
        let topics = topics::Topics::open(&store)?;
        journal.take_alerts(&authority);
        let parts = SiteParts {
            journal,
            updates: updates::Updates::new(dir, authority.clone(), store, None),
            settings,
            topics,
            log_name: None,
        };
        Self::start_on(authority, dir, ds_port, port, None, None, parts)
    }

    /// [`start`](Self::start), the site's MQTT broker `broker` when given (the link
    /// component's, opened in the same folder: one broker per site, §SM.6), else its own;
    /// the site's users `users` when given (shared with the link component and Voice),
    /// else its own on `dir`; the site's parts it shares with the link and the host
    /// ([`SiteParts`]: the one event log and the one update manager, whose LAN way it
    /// becomes; the name its log lines start with).
    pub(crate) fn start_on(
        authority: Authority,
        dir: &Path,
        ds_port: u16,
        port: u16,
        broker: Option<idn_mqtt::Broker>,
        users: Option<Arc<users::Users>>,
        parts: SiteParts,
    ) -> io::Result<Self> {
        let SiteParts {
            journal,
            updates,
            settings,
            topics,
            log_name,
        } = parts;
        // Before the API answers: a key the list calls revoked is stopped (a backup or a
        // store from between a revoke's two writes put back).
        match tokens::mend_revoked_keys(&authority, dir) {
            Ok(0) => {}
            Ok(n) => link::server::log_as(
                log_name.as_deref(),
                &format!(
                    "site manager: {n} revoked API key(s) were not stopped in the store: \
                     stopped now"
                ),
            ),
            Err(e) => link::server::log_as(
                log_name.as_deref(),
                &format!("site manager: the revoked API keys could not be checked: {e}"),
            ),
        }
        let (tls, fingerprint) = web::self_signed(dir, "IDN Site Manager")?;
        let l = TcpListener::bind(("0.0.0.0", port)).map_err(|e| {
            io::Error::new(e.kind(), format!("Site Manager panel port {port}: {e}"))
        })?;
        let port = l.local_addr()?.port();
        // Machines reporting on the LAN take their releases from this API's port.
        updates.set_lan(Arc::new(updates::LanWay::new(authority.clone(), port)));
        let state = Arc::new(State {
            authority,
            dir: dir.to_owned(),
            ds_port,
            sessions: Sessions::new(idn_web::login_life()),
            password_seen: Mutex::new(read_password_file(dir).ok()),
            admin_tokens_owed: Mutex::new(false),
            marks_said: Mutex::default(),
            logins: Arc::new(Logins::default()),
            checks: PasswordChecks::default(),
            log: Mutex::new(VecDeque::new()),
            sources: Arc::default(),
            updates,
            settings,
            watch: watch::Watch::start(ds_port, journal.clone(), log_name.as_deref()),
            users: users.unwrap_or_else(|| Arc::new(users::Users::new(dir, log_name.clone()))),
            mqtt: site_mqtt(dir, broker, topics, &journal, log_name.clone()),
            http_seq: Mutex::default(),
            keys_lock: Mutex::default(),
            status_seen: Mutex::new((0, 0, serde_json::Value::Null, std::time::Instant::now())),
            status_cache: Mutex::new(None),
            voice: Mutex::new(None),
            revoker: Mutex::new(None),
            link_side: Mutex::new(None),
            backups: Default::default(),
            cloud: cloud::Cloud::new(dir),
            storage: storage::SiteStorage::new(dir),
            log_name,
        });
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = state.clone();
        // A release comes in pieces of up to 4 MiB (idn-site-manager.md §SM.9); a backup to restore whole:
        // the largest one allowed (512 MB of files, a megabyte more for its index and
        // sealing) as base64, with room for the rest of the JSON.
        const LARGE: &[(&str, usize)] = &[
            (
                "/api/v1/release/",
                idn_open_protocol::release::Store::PIECE + 64 * 1024,
            ),
            (
                "/api/v1/restore",
                (idn_open_protocol::backup::MAX_SIZE as usize + (1 << 20)).div_ceil(3) * 4
                    + 64 * 1024,
            ),
        ];
        // Those large bodies only in a session.
        let s3 = state.clone();
        let gate: web::Gate = Arc::new(move |r: &web::Request| {
            s3.sessions_follow_password();
            s3.sessions
                .user(r.cookie(idn_web::guard::SITE.session()))
                .is_some()
        });
        let served = web::Server {
            tls: Some(tls),
            large: LARGE,
            gate: Some(gate),
        }
        .start(
            l,
            Arc::new(move |r| {
                // The push channel: only from this page's own origin (no other site's page
                // can open it with the session's cookie); then the shared front.
                if r.method == "GET" && r.path == "/api/v1/events" && !r.same_origin() {
                    return web::Response::json_err("403 Forbidden", "another site's page");
                }
                s2.serve(r)
            }),
            stop.clone(),
        )?;
        // A staged rollout's next step, as the first machine reports.
        {
            let (s3, stop) = (Arc::downgrade(&state), stop.clone());
            std::thread::Builder::new()
                .name("idn-site-updates".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(2));
                        let Some(s) = s3.upgrade() else { return };
                        s.updates.tick();
                    }
                })?;
        }
        // The site's sync groups (§A.14): every 2 s, receivers of the same transmitters
        // kept in line.
        {
            let (s5, stop) = (Arc::downgrade(&state), stop.clone());
            let name = state.log_name.clone();
            std::thread::Builder::new()
                .name("idn-site-sync".into())
                .spawn(move || {
                    let mut sync = sync::Sync::new(name);
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(2));
                        let Some(s) = s5.upgrade() else { return };
                        sync.tick(&s.authority);
                    }
                })?;
        }
        // Site monitoring's round (N5): every 5 s.
        {
            let (s4, stop) = (Arc::downgrade(&state), stop.clone());
            std::thread::Builder::new()
                .name("idn-site-watch".into())
                .spawn(move || {
                    let mut rounds = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(5));
                        let Some(s) = s4.upgrade() else { return };
                        s.watch
                            .tick(&s.authority, &|fp| s.mqtt.as_ref()?.level_of(fp));
                        // What the command line left while it runs (`admin-password`,
                        // `revoke-token`): followed here, not only at a request to the
                        // panel.
                        s.follow_command_line();
                        // The network audio pools' unused channels let go (K.12), every 30 s.
                        rounds = rounds.wrapping_add(1);
                        // Backup to the cloud (§SM.8.2): the machines told and asked when
                        // due (a "now" within seconds).
                        if !s.authority.closing() {
                            s.cloud_poll();
                            // The storage locations, the same way.
                            s.storage_poll();
                        }
                        // (Not while the presets can't be read: their routes would
                        // count as unused.)
                        if rounds.is_multiple_of(6)
                            && let Ok(kept) = s.kept_presets()
                        {
                            // Saved presets' routes count as in use.
                            let held: Vec<(String, u16)> = kept
                                .iter()
                                .flat_map(|p| {
                                    p["receivers"].as_array().cloned().unwrap_or_default()
                                })
                                .flat_map(|rx| presets::saved_routes(&rx).into_values())
                                .collect();
                            netaudio_pool::sweep_later(
                                &s.authority,
                                &s.dir,
                                held,
                                s.watch.linked.now(),
                                s.log_name.clone(),
                            );
                        }
                        // The site's machines on its MQTT broker (idn-site-manager.md §SM.6), where they changed
                        // (while the broker listens, or the link component takes them).
                        // (The machine list as last made, not the whole status.)
                        if let Some(m) = &s.mqtt {
                            m.publish_machines(
                                &serde_json::json!({ "machines": s.machines_json() }),
                            );
                        }
                    }
                })?;
        }
        // The scheduled site backups (§N.42), and what is copied to the cloud from here
        // (§SM.8.2), each on a thread of its own.
        backups::begin(&state, stop.clone())?;
        state.storage.begin(&state);
        state.cloud.begin(&state);
        Ok(SiteManagerPanel {
            state,
            stop,
            fingerprint,
            port,
            served: Some(served),
        })
    }

    /// A line for the panel's log (the console's lines, as they are printed).
    pub fn log(&self, line: &str) {
        self.state.log(line);
    }

    /// Ends every session (the password changed).
    pub fn logout_all(&self) {
        self.state.sessions.end_all();
    }
}

struct State {
    authority: Authority,
    /// One change to the named API keys' file at a time (a key's use noted while one is
    /// made dropped the new key: read, changed and written back from the same old list).
    keys_lock: Mutex<()>,
    dir: PathBuf,
    ds_port: u16,
    sessions: Sessions,
    /// When the password file was last seen changed: the Node sets the site password in
    /// it too (its settings), and the sessions went on.
    password_seen: Mutex<Option<Option<Vec<u8>>>>,
    /// The administrator's tokens still to be withdrawn after a change of the password
    /// ([`State::withdraw_admin_tokens_owed`]).
    admin_tokens_owed: Mutex<bool>,
    /// What went wrong at the last look at what the command line left
    /// ([`State::follow_command_line`]), as said.
    marks_said: Mutex<String>,
    /// Failed logins by address and by name (Voice's sign-ins count in them too).
    logins: Arc<Logins>,
    /// This API's password checks running at once (Voice has its own: a flood of sign-ins
    /// there doesn't hold these up).
    checks: PasswordChecks,
    log: Mutex<VecDeque<String>>,
    /// The Discovery Server's source names, and when they were asked for (the routing
    /// matrix's transmitters not on a Node machine).
    sources: Arc<status::DsSources>,
    /// Releases and their rollout (idn-site-manager.md §SM.9): the site's one update
    /// manager, shared with the link.
    updates: Arc<updates::Updates>,
    /// The site's one settings store (E6, idn-site-manager.md §SM.5.4): the options (the
    /// authority keeps them there), module files and templates.
    settings: site_settings::SiteSettings,
    /// Site monitoring (N5): clocks, links, streams, versions, its events, metrics.
    watch: Arc<watch::Watch>,
    /// Users, roles and the audit (N4, idn-site-manager.md §SM.3): the site's one list, shared with the link
    /// component and Voice.
    users: Arc<users::Users>,
    /// The site's MQTT broker (idn-site-manager.md §SM.6); none if its store couldn't be opened.
    mqtt: Option<mqtt_site::SiteMqtt>,
    /// The shared front's per-control sequence numbers over HTTP (`crate::front`).
    http_seq: Mutex<web::events::Sequencer>,
    /// The status's version, the hash of the status it was given for (without its
    /// running numbers), the site's part of the status as it was then, and when
    /// (`status.rs`).
    status_seen: Mutex<(u64, u64, serde_json::Value, std::time::Instant)>,
    /// The site's part of the status last made, when, and its version (`status.rs`).
    status_cache: Mutex<Option<(std::time::Instant, serde_json::Value, u64)>>,
    /// Where the Site Manager's Voice is, once it runs (`GET /api/v1/voice`, §SM.12).
    voice: Mutex<Option<voice::Found>>,
    /// With the link component: its revoke ([`machines::Revoker`]), the one rule every
    /// path takes; without it, [`machines::revoke_on_authority`].
    revoker: Mutex<Option<machines::Revoker>>,
    /// With the link component: its side of the machines for the commands
    /// ([`machine_ops`]: a machine reached only on the link is sent them there).
    link_side: Mutex<Option<Arc<dyn machine_ops::LinkSide>>>,
    /// The scheduled site backups ([`backups`]).
    backups: backups::Backups,
    /// Backup to the cloud ([`cloud`]).
    cloud: cloud::Cloud,
    /// The site's named storage locations ([`storage`]).
    storage: storage::SiteStorage,
    /// The name its lines in the process's log start with (the link server's
    /// `Config::log_name`, [`SiteParts::log_name`]), when it has one.
    log_name: Option<String>,
}

fn ok() -> Response {
    Response::json(r#"{"ok":true}"#)
}

/// What the Site Manager's parts share, made once as it starts: the site's one event log,
/// its one update manager, its one settings store and its machines' topics; and the name
/// their log lines start with (the link server's `Config::log_name`), when it has one.
#[derive(Clone)]
pub(crate) struct SiteParts {
    pub(crate) journal: journal::Journal,
    pub(crate) updates: Arc<updates::Updates>,
    pub(crate) settings: site_settings::SiteSettings,
    pub(crate) topics: topics::Topics,
    pub(crate) log_name: Option<String>,
}

/// The site's broker (`broker`, the link component's, else its own in `dir`); a broker of
/// its own is where the site's journal publishes. The machines' levels are `topics`'.
/// `None` (said, after `log_name` when there is one) when its store can't be opened.
fn site_mqtt(
    dir: &Path,
    broker: Option<idn_mqtt::Broker>,
    topics: topics::Topics,
    journal: &journal::Journal,
    log_name: Option<String>,
) -> Option<mqtt_site::SiteMqtt> {
    let own = broker.is_none();
    let said = log_name.clone();
    let m = mqtt_site::SiteMqtt::with_broker(dir, broker, topics, log_name)
        .map_err(|e| link::server::log_as(said.as_deref(), &format!("site MQTT: {e}")))
        .ok()?;
    if own {
        journal.set_broker(m.broker().clone());
    }
    Some(m)
}

/// The JSON body's string field.
fn field(body: &[u8], k: &str) -> Option<String> {
    text_in(&serde_json::from_slice(body).ok()?, k)
}

/// The text or number `k` of the JSON body `v`, as text.
fn text_in(v: &serde_json::Value, k: &str) -> Option<String> {
    match v.get(k)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The JSON body's yes/no field: a boolean, or a form's text value (on/off, true/false,
/// yes/no, 1/0).
fn field_bool(body: &[u8], k: &str) -> Option<bool> {
    flag_in(&serde_json::from_slice(body).ok()?, k)
}

/// The yes/no `k` of the JSON body `v`, as [`field_bool`] takes it.
fn flag_in(v: &serde_json::Value, k: &str) -> Option<bool> {
    match v.get(k)? {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::String(s) => idn_common::text::parse_on_off(s),
        _ => None,
    }
}

impl State {
    /// One line in the process's log, after its name when it has one. (`log` is the
    /// panel's own list of lines.)
    fn log_named(&self, msg: &str) {
        link::server::log_as(self.log_name.as_deref(), msg);
    }

    fn log(&self, line: &str) {
        // One line (names read from the network are in some).
        let line: String = line
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut l = self.log.lock_ok();
        if l.len() >= 200 {
            l.pop_front();
        }
        l.push_back(line);
    }

    /// Everyone signed out if the password file changed since last looked at (by its
    /// contents: two changes within one tick of the file's time were missed by its time).
    /// While the file can't be read nothing is done: the next look tries again.
    fn sessions_follow_password(&self) {
        // (The 5-second look says why it couldn't; a request's look says nothing.)
        let _ = self.follow_password_file();
    }

    /// [`sessions_follow_password`](Self::sessions_follow_password), with why it couldn't.
    fn follow_password_file(&self) -> io::Result<()> {
        let now = read_password_file(&self.dir)?;
        let mut seen = self.password_seen.lock_ok();
        if seen.is_none() {
            // Not read since the start: compared with the one the store last saw.
            if users::follow_site_password(
                &self.authority,
                &self.dir,
                self.settings.store(),
                self.log_name.as_deref(),
            )? {
                self.sessions.end_all();
            }
            *seen = Some(now);
            return Ok(());
        }
        if seen.as_ref() != Some(&now) {
            let hash = now.as_deref().and_then(hash_in);
            *seen = Some(now);
            // A reset from the command line that keeps the administrator's tokens
            // (`set_password_choosing`): nobody signed out, nothing withdrawn; the new
            // hash remembered, so the next start doesn't take it for a change.
            if admin_tokens_kept(&self.dir, hash.as_deref(), self.log_name.as_deref()) {
                drop(seen);
                *self.admin_tokens_owed.lock_ok() = false;
                users::remember_site_password(
                    self.settings.store(),
                    &self.dir,
                    self.log_name.as_deref(),
                );
                return Ok(());
            }
            // (Under `seen`: a request that comes meanwhile waits until they are ended.)
            self.sessions.end_all();
            drop(seen);
            // The site password is the built-in administrator's: their engine tokens end
            // too (idn-site-manager.md §SM.3.5), the first password set included (it was read at the start).
            // (Not written: said in the log, and tried again at each look at what the
            // command line left, until it is.)
            *self.admin_tokens_owed.lock_ok() = true;
            if let Err(e) = self.withdraw_admin_tokens_owed() {
                self.log(&format!("panel: {e}"));
            }
        }
        Ok(())
    }

    /// The administrator's tokens withdrawn, when a change of the password still owes it.
    /// Withdrawn, the hash is remembered as seen: the next start doesn't withdraw them
    /// again (`users::follow_site_password`). `Err`: not written, the tokens still good
    /// and still owed. (The sessions were ended at the change: never again here, or nobody
    /// could sign in while the withdrawal fails.)
    fn withdraw_admin_tokens_owed(&self) -> Result<(), String> {
        let mut owed = self.admin_tokens_owed.lock_ok();
        if *owed {
            tokens::withdraw_on(&self.authority, &self.dir, users::ADMIN).map_err(|e| {
                format!(
                    "the site password was changed, but the administrator's tokens weren't \
                     withdrawn (tried again): {e}"
                )
            })?;
            *owed = false;
            users::remember_site_password(
                self.settings.store(),
                &self.dir,
                self.log_name.as_deref(),
            );
        }
        Ok(())
    }

    /// What the command line left for the running Site Manager (`admin-password`,
    /// `revoke-token`), one look every 5 seconds: with the state in Postgres, a site
    /// password reset's note put in the folder ([`take_password_note`]) and login tokens
    /// revoked from their notes ([`tokens::apply_revoke_notes`]); then, either way, the
    /// password file followed as any change ([`Self::sessions_follow_password`]: a reset
    /// written straight into this folder has the same hash as its note, and is followed
    /// all the same), a withdrawal of the administrator's tokens that failed before tried
    /// again, and the folder's file of tokens to revoke acted on
    /// ([`tokens::apply_pending_revokes`]). A file read and a look for another; in
    /// Postgres one query of the notes. What went wrong said once until it changes.
    fn follow_command_line(&self) {
        let store = self.settings.store();
        let mut wrong = Vec::new();
        let notes = if store.is_postgres() {
            match store.notes("") {
                Ok(n) => n,
                Err(e) => {
                    wrong.push(format!("the command line's notes not read: {e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        if notes.iter().any(|(k, _)| k == PASSWORD_NOTE)
            && let Err(e) = take_password_note(store, &self.dir)
        {
            wrong.push(e.to_string());
        }
        if let Err(e) = self.follow_password_file() {
            wrong.push(format!(
                "the site password not checked for a change (tried again): {e}"
            ));
        }
        if let Err(e) = self.withdraw_admin_tokens_owed() {
            wrong.push(e);
        }
        let say = |line: String| self.log_named(&format!("site manager: {line}"));
        if notes
            .iter()
            .any(|(k, _)| k.starts_with(tokens::REVOKE_NOTE))
        {
            match tokens::apply_revoke_notes(&self.authority, store) {
                Err(e) => wrong.push(format!(
                    "login tokens chosen at the command line not all revoked (tried again): {e}"
                )),
                r => tokens::say_revoke_notes(r, &say),
            }
        }
        match tokens::apply_pending_revokes(&self.authority, &self.dir) {
            Ok(0) => {}
            Ok(n) => say(format!(
                "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
            )),
            Err(e) => wrong.push(format!(
                "login tokens chosen at the command line not revoked (tried again): {e}"
            )),
        }
        let wrong = wrong.join("; ");
        let mut said = self.marks_said.lock_ok();
        if *said != wrong {
            if !wrong.is_empty() {
                say(wrong.clone());
            }
            *said = wrong;
        }
    }
}

/// The `ms` of a latency request (idn-routing.md §A.12): a number of ms in range, or
/// null / absent / empty for the program's own.
fn latency_of(v: &serde_json::Value) -> Result<Option<u32>, String> {
    use serde_json::Value;
    let ms = match &v["ms"] {
        Value::Null => return Ok(None),
        Value::String(s) if s.trim().is_empty() => return Ok(None),
        Value::String(s) => s.trim().parse::<u32>().ok(),
        x => x.as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    ms.filter(|ms| idn_open_protocol::node::routing::LATENCY_MS.contains(ms))
        .map(Some)
        .ok_or_else(|| "latency: 1 to 500 ms, or none for the program's own".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machines_apps_and_its_services_as_it_reports_them() {
        use idn_open_protocol::xml::Element;
        let report = Element::new("node")
            .with_child(
                Element::new("apps")
                    .with_attr("display", "true")
                    .with_attr("display_boot", "true"),
            )
            .with_child(
                Element::new("service")
                    .with_attr("id", "display")
                    .with_attr("kind", "display")
                    .with_attr("title", "IDN Display service")
                    .with_attr("runs", "node")
                    .with_attr("on", "true")
                    .with_attr("auto", "true"),
            );
        let v = settings_json(&report);
        assert_eq!(v["apps"]["display"], "true");
        assert_eq!(v["apps"]["display_boot"], "true");
        let list = v["services_list"].as_array().unwrap();
        assert_eq!(list.len(), 1, "the machine's own list: {list:?}");
        assert_eq!(list[0]["runs"], "node");
        assert_eq!(
            (list[0]["on"].as_bool(), list[0]["auto"].as_bool()),
            (Some(true), Some(true))
        );
        // Sent through Apply as text or booleans.
        let s =
            machine_settings(&serde_json::json!({"apps.display": true, "apps.display_boot": "on"}))
                .unwrap();
        assert_eq!(
            (s["apps.display"].as_str(), s["apps.display_boot"].as_str()),
            (Some("true"), Some("on"))
        );
    }

    #[test]
    fn only_machine_settings_are_sent_and_a_pin_goes_as_its_hash() {
        let s = machine_settings(&serde_json::json!({
            "audio.mic": true,
            "listen.channels": "English=MIXER (Main)",
            "video.threads": 4,
            "clock": "on",
            "services_off": "screen:1",
            "pin": "2468",
        }))
        .unwrap();
        assert_eq!(s["audio.mic"], "true");
        assert_eq!(s["video.threads"], "4");
        let h = s["panel_pin"].as_str().unwrap();
        assert!(h.starts_with("$argon2") && web::verify_password(h, "2468"));
        assert!(!s.contains_key("pin"));
        // "none" is no PIN; an empty PIN is unchanged (not sent).
        for none in ["none", "None"] {
            assert_eq!(
                machine_settings(&serde_json::json!({"pin": none})).unwrap()["panel_pin"],
                ""
            );
        }
        for blank in ["", "  "] {
            let s = machine_settings(&serde_json::json!({"pin": blank, "clock": "on"})).unwrap();
            assert!(!s.contains_key("panel_pin") && !s.contains_key("pin"));
        }
        // A yes/no field: a boolean or the schema's text.
        for (body, want) in [
            (r#"{"x": true}"#, Some(true)),
            (r#"{"x": "on"}"#, Some(true)),
            (r#"{"x": "True"}"#, Some(true)),
            (r#"{"x": "off"}"#, Some(false)),
            (r#"{"x": "false"}"#, Some(false)),
            (r#"{"x": "maybe"}"#, None),
            (r#"{"y": true}"#, None),
        ] {
            assert_eq!(field_bool(body.as_bytes(), "x"), want, "{body}");
        }
        // Not sent: the machine's identity and secrets, unknown keys, a PIN in clear as a
        // hash, a short PIN, nested values.
        for bad in [
            serde_json::json!({"name": "X"}),
            serde_json::json!({"server": "1.2.3.4"}),
            serde_json::json!({"passphrase": "x"}),
            serde_json::json!({"lan_password": "x"}),
            serde_json::json!({"audio.": "x"}),
            serde_json::json!({"audio.Mic": "x"}),
            serde_json::json!({"panel_pin": "2468"}),
            serde_json::json!({"pin": "12"}),
            serde_json::json!({"listen.channels": ["a"]}),
            // The carrier is the machine's own registration (idn-node.md §N.12), not a
            // setting.
            serde_json::json!({"update.managed_by": "example-player"}),
            serde_json::json!({"update.track": "beta"}),
        ] {
            assert!(machine_settings(&bad).is_err(), "{bad}");
        }
    }

    /// A site password reset's note (the state in Postgres) reads back as written; one
    /// without a password's hash is none, and any choice but `keep` withdraws the tokens.
    #[test]
    fn a_password_notes_choice_keeps_only_when_it_says_keep() {
        let h = web::hash_password("password-one").unwrap();
        assert_eq!(
            read_password_note(&password_note(&h, true)),
            Some((h.clone(), true))
        );
        assert_eq!(
            read_password_note(&password_note(&h, false)),
            Some((h.clone(), false))
        );
        let odd = serde_json::json!({"hash": h, "tokens": "KEEP"}).to_string();
        assert_eq!(read_password_note(&odd), Some((h.clone(), false)));
        let none = serde_json::json!({"hash": h}).to_string();
        assert_eq!(read_password_note(&none), Some((h.clone(), false)));
        for bad in [
            "",
            "{not json",
            r#"{"tokens":"keep"}"#,
            r#"{"hash":"plain","tokens":"keep"}"#,
            r#"{"hash":"$argon2id$x\nmore","tokens":"keep"}"#,
        ] {
            assert_eq!(read_password_note(bad), None, "{bad}");
        }
    }

    /// With the built-in database a reset is the folder's alone, as before: no notes.
    #[test]
    fn with_the_built_in_database_a_reset_is_the_folders_alone() {
        let d = idn_common::testing::TempDir::new("idn-sm-password-note-redb");
        let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
        password_chosen(&d, None, "password-two", false).unwrap();
        let h = site_password_hash(&d).unwrap();
        assert!(web::verify_password(&h, "password-two"));
        assert_eq!(
            std::fs::read_to_string(d.join(ADMIN_TOKENS_CHOICE)).unwrap(),
            choice_text(&h, false)
        );
        assert!(!take_password_note(&store, &d).unwrap());
        assert!(store.notes("").unwrap().is_empty());
    }

    /// A reset from the command line, straight into the folder or by its note, goes over a
    /// password file that can't be read, with its choice; the same one again writes nothing.
    #[cfg(unix)]
    #[test]
    fn a_reset_goes_over_a_password_file_that_cant_be_read() {
        let d = idn_common::testing::TempDir::new("idn-sm-reset-unreadable");
        let file = d.join(PASSWORD_FILE);
        // (A link to itself: there, and read by nobody, whoever runs the test.)
        let unreadable = || {
            let _ = std::fs::remove_file(&file);
            std::os::unix::fs::symlink(PASSWORD_FILE, &file).unwrap();
            assert!(read_site_password_hash(&d).is_err());
        };
        std::fs::create_dir_all(&*d).unwrap();
        unreadable();
        let hash = web::hash_password("password-one").unwrap();
        assert!(put_reset(&d, &hash, false).unwrap());
        assert_eq!(site_password_hash(&d).as_deref(), Some(hash.as_str()));
        assert_eq!(
            std::fs::read_to_string(d.join(ADMIN_TOKENS_CHOICE)).unwrap(),
            choice_text(&hash, false)
        );
        assert!(!put_reset(&d, &hash, false).unwrap(), "there already");
        unreadable();
        password_chosen(&d, None, "password-two", false).unwrap();
        let h = site_password_hash(&d).unwrap();
        assert!(web::verify_password(&h, "password-two"));
    }

    /// A "keep" choice holds for the one password it was written with: left behind (its
    /// password never written, or another change made since), it keeps nothing; read, it
    /// goes.
    #[test]
    fn a_keep_choice_holds_for_its_own_password_only() {
        let d = idn_common::testing::TempDir::new("idn-sm-choice-once");
        password_chosen(&d, None, "password-one", true).unwrap();
        let kept = |d: &Path| admin_tokens_kept(d, site_password_hash(d).as_deref(), None);
        assert!(kept(&d), "kept for its own change");
        assert!(!d.join(ADMIN_TOKENS_CHOICE).exists(), "taken as it is read");
        assert!(!kept(&d), "once");
        // A choice left behind, then the password changed another way.
        password_chosen(&d, None, "password-two", true).unwrap();
        set_password(&d, "password-three").unwrap();
        assert!(!kept(&d), "not for another change");
        // One without the hash it is for (as written before): keeps nothing.
        std::fs::write(d.join(ADMIN_TOKENS_CHOICE), "keep").unwrap();
        assert!(!kept(&d));
        assert!(
            backup_skip().contains(&ADMIN_TOKENS_CHOICE),
            "never in a backup"
        );
    }
}
