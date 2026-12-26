//! Tokens revoked from the command line, applied at the next start; their lines.

use super::*;

/// In the Site Manager's folder while tokens chosen at the command line are still to be
/// revoked at the next start: `{"<jti>": <expiry>, …}`, readable by the service only.
pub(super) const REVOKE_PENDING_FILE: &str = "tokens-revoke.pending";

/// The tokens waiting in the folder `dir` to be revoked ([`REVOKE_PENDING_FILE`]): none
/// when there is no file; an error when it can't be read (left as it is).
pub(super) fn pending_in(
    dir: &std::path::Path,
) -> std::io::Result<std::collections::BTreeMap<String, u64>> {
    let path = dir.join(REVOKE_PENDING_FILE);
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            idn_common::err::invalid_data(format!("{}: can't be read: {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        // (Written by another user, such as root, before the command line gave its marks
        // the folder's owner: said what to do, not only tried again.)
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(std::io::Error::new(
            e.kind(),
            format!(
                "{}: can't be read by this Site Manager ({e}): written by another user, such \
                 as root; give it the folder's owner, or remove it and revoke the tokens again",
                path.display()
            ),
        )),
        Err(e) => Err(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", path.display()),
        )),
    }
}

/// With the state in Postgres: the notes of the tokens waiting to be revoked
/// (`tokens.revoke.<jti>` → its expiry; [`idn_store::Store::notes`]), in place of
/// [`REVOKE_PENDING_FILE`].
pub(crate) const REVOKE_NOTE: &str = "tokens.revoke.";

/// With the state in Postgres (`IDN_STORE`): the Site Manager's database opened from the
/// command line beside the Site Manager, running or not, as the Site Manager opens it
/// (the same `IDN_STORE`, `IDN_STORE_SCHEMA`, TLS as its `sslmode` says): reads, and notes
/// it acts on ([`idn_store::Store::open_beside`]). `None` with the built-in database.
/// Refused, saying so, by a build without Postgres.
pub(crate) fn store_beside(
    dir: &std::path::Path,
    cmd: &str,
) -> std::io::Result<Option<idn_store::Store>> {
    if !idn_store::Backend::env_is_postgres() {
        return Ok(None);
    }
    let opened = idn_store::Backend::from_env(&dir.join("site.redb"))
        .map(|b| b.program("idn-site-manager"))
        .and_then(|b| idn_store::Store::open_beside(&b));
    match opened {
        Ok(s) => Ok(Some(s)),
        Err(e) => Err(std::io::Error::new(e.kind(), format!("{cmd}: {e}"))),
    }
}

/// The Site Manager's store opened from the command line: in Postgres beside it
/// ([`store_beside`]), else its built-in database once it is stopped ([`stopped_store`]).
pub(super) fn cli_store(dir: &std::path::Path, cmd: &str) -> std::io::Result<idn_store::Store> {
    match store_beside(dir, cmd)? {
        Some(s) => Ok(s),
        None => stopped_store(dir, cmd),
    }
}

/// The Site Manager's store in the folder `dir`, opened from the command line: the
/// built-in database (`site.redb`) of a stopped Site Manager only. Refused: a folder
/// without the database, and one a running Site Manager holds open.
pub(super) fn stopped_store(dir: &std::path::Path, cmd: &str) -> std::io::Result<idn_store::Store> {
    let path = dir.join("site.redb");
    if !path.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "{cmd}: no Site Manager database in {} (set IDN_DATA to its folder)",
                dir.display()
            ),
        ));
    }
    // The server holds its database open while it runs.
    idn_store::snapshot::ensure_closed(&path).map_err(|e| {
        idn_common::err::other(format_args!("{cmd}: stop the Site Manager first ({e})"))
    })?;
    idn_store::Store::open_redb(&path)
}

/// The tokens waiting to be revoked: with the state in Postgres its notes
/// ([`REVOKE_NOTE`]), else the folder's file ([`pending_in`]).
pub(super) fn pending_of(
    store: &idn_store::Store,
    dir: &std::path::Path,
) -> std::io::Result<std::collections::BTreeMap<String, u64>> {
    if !store.is_postgres() {
        return pending_in(dir);
    }
    Ok(store
        .notes(REVOKE_NOTE)?
        .into_iter()
        .filter_map(|(k, v)| {
            let jti = k.strip_prefix(REVOKE_NOTE)?.to_owned();
            Some((jti, v.trim().parse::<u64>().unwrap_or(0)))
        })
        .collect())
}

/// The live login tokens of the Site Manager in the folder `dir` (§SM.3.5), of `user` only
/// when given, in the order they expire: not expired, not withdrawn, not revoked, not
/// waiting to be revoked ([`live_among`]). For the command line (`idn-site-manager
/// tokens`): the Site Manager stopped, or running with the state in Postgres
/// ([`cli_store`]).
pub fn live_tokens_stopped(
    dir: &std::path::Path,
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    let store = cli_store(dir, "the login tokens")?;
    // A restore's switch-off still to come ([`mark_logins_off`]): every person's tokens
    // issued until then go at the next start.
    if crate::files::says(dir, LOGINS_OFF_FILE) {
        return Ok(Vec::new());
    }
    let all = issued_in(&store)?;
    // (Beside a Site Manager in Postgres nothing is written: its table is there already.)
    let settings = if store.is_postgres() {
        crate::site_settings::SiteSettings::reading(&store)
    } else {
        crate::site_settings::SiteSettings::open(&store)?
    };
    let opts = settings.options()?;
    let pending = pending_of(&store, dir)?;
    Ok(live_among(
        all,
        &opts,
        &pending,
        user,
        idn_common::epoch::secs(),
    ))
}

/// The recorded tokens of the Site Manager in the folder `dir` named by `ids` (each 16
/// hex digits, upper case taken), checked before anything is written: each must be in the
/// record and not expired (else refused, saying which and why), and, when `user` is
/// given, that user's. Then marked to be revoked ([`revoke_pending`]). Returns the tokens
/// marked. Refused where [`cli_store`] refuses.
pub fn revoke_tokens_stopped(
    dir: &std::path::Path,
    ids: &[String],
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    if ids.is_empty() {
        return Err(idn_common::err::invalid_input("no token ids given"));
    }
    let store = cli_store(dir, "the login tokens")?;
    let picks = chosen_in(&store, ids, user)?;
    let beside = store.is_postgres().then_some(&store);
    mark_pending(beside, dir, &picks)?;
    Ok(picks)
}

/// [`revoke_tokens_stopped`]'s check alone: the tokens `ids` names, nothing written.
pub fn chosen_tokens(
    dir: &std::path::Path,
    ids: &[String],
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    if ids.is_empty() {
        return Err(idn_common::err::invalid_input("no token ids given"));
    }
    chosen_in(&cli_store(dir, "the login tokens")?, ids, user)
}

/// [`chosen_tokens`] in the store `store` (`ids` not empty).
pub(super) fn chosen_in(
    store: &idn_store::Store,
    ids: &[String],
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    use idn_common::err::invalid_input as bad;
    let all = issued_in(store)?;
    let now = idn_common::epoch::secs();
    let mut picks: Vec<IssuedToken> = Vec::new();
    for id in ids {
        let id = id.trim().to_ascii_lowercase();
        if !is_token_id(&id) {
            return Err(bad(format!("{id:?}: not a token id (16 hex digits)")));
        }
        let Some(t) = all.iter().find(|t| t.jti == id) else {
            return Err(bad(format!(
                "{id}: no such login token in the record (see `idn-site-manager tokens`)"
            )));
        };
        if !t.live_at(now) {
            return Err(bad(format!("{id}: expired already (nothing to revoke)")));
        }
        if let Some(u) = user
            && t.sub != u
        {
            return Err(bad(format!("{id}: not one of {u}'s tokens")));
        }
        if !picks.iter().any(|p| p.jti == id) {
            picks.push(t.clone());
        }
    }
    Ok(picks)
}

/// Marks `tokens` to be revoked by the Site Manager in the folder `dir`: with the state in
/// Postgres, notes in its database ([`mark_pending`]); else added to those waiting in the
/// folder for its next start ([`apply_pending_revokes`]), in a file readable by the
/// service only. A waiting file that can't be read is left as it is, and nothing is
/// written (refused).
pub fn revoke_pending(dir: &std::path::Path, tokens: &[IssuedToken]) -> std::io::Result<()> {
    if tokens.is_empty() {
        return Ok(());
    }
    mark_pending(store_beside(dir, "the login tokens")?.as_ref(), dir, tokens)
}

/// [`revoke_pending`] with the database opened beside the Site Manager `beside` when the
/// state is in Postgres: one note each ([`REVOKE_NOTE`], its expiry), which the Site
/// Manager acts on ([`apply_revoke_notes`]).
pub(crate) fn mark_pending(
    beside: Option<&idn_store::Store>,
    dir: &std::path::Path,
    tokens: &[IssuedToken],
) -> std::io::Result<()> {
    if tokens.is_empty() {
        return Ok(());
    }
    if let Some(store) = beside {
        for t in tokens {
            store.set_note(&format!("{REVOKE_NOTE}{}", t.jti), &t.exp.to_string())?;
        }
        return Ok(());
    }
    let mut pending = pending_in(dir)?;
    for t in tokens {
        let e = pending.entry(t.jti.clone()).or_insert(t.exp);
        *e = (*e).max(t.exp);
    }
    let data = serde_json::to_vec_pretty(&pending).map_err(std::io::Error::other)?;
    let path = dir.join(REVOKE_PENDING_FILE);
    idn_common::fsutil::write_private(&path, &data)?;
    // (Written as root: the service's, so it can read it.)
    crate::give_dir_owner(dir, &path)?;
    crate::files::changed(dir);
    Ok(())
}

/// The token `jti` revoked on `authority` until `exp`, its site option
/// `tokens.revoked.<jti>` set to it (every machine gets it). `Ok(false)`: none needed, the
/// mark would already stop nothing ([`revoked_mark_stale`]), or it is set already to this
/// expiry or later.
pub(super) fn revoke_on(
    authority: &idn_authority::Authority,
    jti: &str,
    exp: u64,
    now: u64,
) -> Result<bool, String> {
    if revoked_mark_stale(exp, now) {
        return Ok(false);
    }
    let key = token::revoked_key(jti);
    // (Set already, to this expiry or later: nothing to change.)
    let held = authority
        .options()
        .for_device("")
        .get(&key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_some_and(|v| v >= exp);
    if held {
        return Ok(false);
    }
    authority
        .set_option(&OptionScope::Site, &key, &exp.to_string())
        .map(|_| true)
        .map_err(|e| e.to_string())
}

/// At each start, before anything is served, and while it runs at its look every 5
/// seconds: the tokens marked at the command line in the folder ([`revoke_pending`])
/// revoked on `authority` ([`revoke_on`]). The file goes once every one is set; `Err`:
/// one or more not set (or the file can't be read, said why), the file stays and the next
/// look tries again. `Ok(n)`: how many were set. (Nothing but a look for the file when
/// there is none.)
pub(crate) fn apply_pending_revokes(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
) -> Result<usize, String> {
    let path = dir.join(REVOKE_PENDING_FILE);
    if !path.exists() {
        return Ok(0);
    }
    let pending = pending_in(dir).map_err(|e| e.to_string())?;
    let now = idn_common::epoch::secs();
    let mut set = 0;
    let mut failed = Vec::new();
    for (jti, exp) in &pending {
        if !is_token_id(jti) {
            failed.push(format!("{jti:?}: not a token id"));
            continue;
        }
        match revoke_on(authority, jti, *exp, now) {
            Ok(true) => set += 1,
            Ok(false) => {}
            Err(e) => failed.push(format!("{jti}: {e}")),
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "{} of {} not revoked: {}",
            failed.len(),
            pending.len(),
            failed.join("; ")
        ));
    }
    std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    crate::files::changed(dir);
    Ok(set)
}

/// With the state in Postgres: the tokens marked at the command line in the database
/// ([`mark_pending`]) revoked on `authority` ([`revoke_on`]), each note taken once its
/// token is (one that never can be, not a token id with its expiry, taken too and said).
/// At each start before anything is served, and while the Site Manager runs at its look
/// every 5 seconds (any way it runs). `Err`: one or more not set; their notes stay for
/// the next look. `Ok(n)`: how many were set. Nothing with the built-in database.
pub(crate) fn apply_revoke_notes(
    authority: &idn_authority::Authority,
    store: &idn_store::Store,
) -> Result<usize, String> {
    if !store.is_postgres() {
        return Ok(0);
    }
    let notes = store.notes(REVOKE_NOTE).map_err(|e| e.to_string())?;
    let (total, now) = (notes.len(), idn_common::epoch::secs());
    let mut set = 0;
    let mut failed = Vec::new();
    for (key, value) in notes {
        let jti = key.strip_prefix(REVOKE_NOTE).unwrap_or_default();
        let exp = value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|_| is_token_id(jti));
        let Some(exp) = exp else {
            failed.push(format!(
                "{jti:?}: not a token id with its expiry (note dropped)"
            ));
            let _ = store.take_note(&key, &value);
            continue;
        };
        match revoke_on(authority, jti, exp, now) {
            Ok(n) => {
                set += usize::from(n);
                if let Err(e) = store.take_note(&key, &value) {
                    failed.push(format!("{jti}: revoked, its note not taken: {e}"));
                }
            }
            Err(e) => failed.push(format!("{jti}: {e}")),
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "{} of {total}: {}",
            failed.len(),
            failed.join("; ")
        ));
    }
    Ok(set)
}

/// The start's step for [`apply_pending_revokes`] and, with the state in Postgres
/// (`store`), [`apply_revoke_notes`], what was done said with `say`.
pub(crate) fn revoke_pending_at_start(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    store: &idn_store::Store,
    say: &(dyn Fn(String) + Send + Sync),
) {
    match apply_pending_revokes(authority, dir) {
        Ok(0) => {}
        Ok(n) => say(format!(
            "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
        )),
        Err(e) => say(format!(
            "login tokens chosen at the command line not revoked (tried again at the next \
             start): {e}"
        )),
    }
    say_revoke_notes(apply_revoke_notes(authority, store), say);
}

/// What [`apply_revoke_notes`] did, said with `say`.
pub(crate) fn say_revoke_notes(r: Result<usize, String>, say: &(dyn Fn(String) + Send + Sync)) {
    match r {
        Ok(0) => {}
        Ok(n) => say(format!(
            "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
        )),
        Err(e) => say(format!(
            "login tokens chosen at the command line not all revoked (tried again): {e}"
        )),
    }
}

/// A time for a person at the command line: `2026-12-11 09:14 UTC`.
pub fn utc_text(secs: u64) -> String {
    let rem = secs % 86_400;
    let (y, m, d) = idn_common::epoch::civil_from_days((secs / 86_400) as i64);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// The tokens as lines for a person (numbered from 1 when `numbered`): id, user, issued,
/// expires, engine, machine, scope.
pub fn token_lines(tokens: &[IssuedToken], numbered: bool) -> Vec<String> {
    tokens
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let n = if numbered {
                format!("{:>3}. ", i + 1)
            } else {
                String::new()
            };
            format!(
                "{n}{}  {:<16}  issued {}  expires {}  {:<12}  {:<16}  {}",
                t.jti,
                t.sub,
                utc_text(t.iat),
                utc_text(t.exp),
                t.engine,
                t.machine,
                t.scope
            )
        })
        .collect()
}
