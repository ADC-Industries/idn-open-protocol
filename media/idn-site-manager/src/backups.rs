//! Scheduled site backups (idn-node.md §N.42): the site's backup (idn-site-manager.md §SM.8) made by itself
//! every few hours into the folder `backups` of the Site Manager's folder, the newest kept;
//! and with a storage location named ([`crate::storage`]), sent from there into a folder of
//! it, where the newest are kept too. A backup is made whether the location can be reached
//! or not: what couldn't be sent is sent once it can, and the location says why it couldn't.
//! Sending has a thread of its own ([`begin_every`]): one that is slow, held by a pause or
//! hung on a share that is gone keeps no backup from being made.
//!
//! Of the site's backups the newest are kept, whichever host made them: the site's id is in
//! each name ([`own_made`]), so a Site Manager under another host name (a container made
//! again, a machine in a lost one's place) goes on with the same series, and another site's
//! in a shared folder are never touched.
//!
//! The schedule is kept in
//! `backup-schedule.json`; its passphrase sealed with this machine's key in a file of its
//! own ([`PASSPHRASE_FILE`]), in no backup and no snapshot: a site restored on another
//! machine is given it again.

use super::*;
use crate::saved::{Kept, read_kept, unread};
use idn_cloud::site_names::{PREFIX, SUFFIX, own_made, stamp_secs};
use idn_common::code::said_as;
use std::sync::Weak;
use std::time::Instant;

/// The schedule's file.
pub(super) const SCHEDULE_FILE: &str = "backup-schedule.json";
/// The backups' passphrase, sealed with this machine's key ([`idn_cloud::Sealed`]).
pub(super) const PASSPHRASE_FILE: &str = "backup-passphrase.sealed";
/// The backups' folder (in the Site Manager's folder; left out of the backups themselves).
pub(super) const DEFAULT_FOLDER: &str = "backups";

/// How far ahead of now a backup's time may be for the next to be named after it
/// ([`far_ahead`]), in seconds: the clocks changed, or another time zone (the furthest two
/// are 26 hours apart).
const AHEAD_MOST_S: i64 = 26 * 3600;

/// The database's file in the Site Manager's folder: in a backup as a consistent copy of
/// the open store, not the file as it is written ([`make`]).
const STORE_FILE: &str = "site.redb";

/// Voice's database in the Site Manager's folder (`voice/voice.redb`): in a backup as a
/// consistent copy of the open store while Voice runs.
const VOICE_STORE_FILE: &str = "voice/voice.redb";

/// Whether the Site Manager of `dir` keeps its state in Postgres (its running store's, else
/// `IDN_STORE` as set).
pub(crate) fn on_postgres(dir: &Path) -> bool {
    match crate::files::store_of(dir) {
        Some(s) => s.is_postgres(),
        None => idn_store::Backend::env_is_postgres(),
    }
}

/// Refuses a site backup or restore (§SM.8) when the state is in Postgres: the folder then
/// isn't the state; the application backs up and restores its database and marks it
/// restored (idn-store.md §ST.10.3), as the command line's `backup` and `restore` say.
pub(crate) fn only_on_redb(dir: &Path, what: &str) -> io::Result<()> {
    if on_postgres(dir) {
        return Err(Code::Conflict.io_as(
            io::ErrorKind::InvalidInput,
            format_args!(
                "{what}: the state is in Postgres (IDN_STORE): back up and restore the database \
                 instead, then mark it restored (idn-store.md §ST.10.3)"
            ),
        ));
    }
    Ok(())
}

/// A site's backup of `dir` (§SM.8), but `skip`'s names: the folder's files and, while its
/// Site Manager runs, a consistent copy of its store as `site.redb`
/// (`link::server::sidecar::backup_copy`: the audit left out) and of Voice's as
/// `voice/voice.redb`. Refused on Postgres ([`only_on_redb`]).
pub(crate) fn make(dir: &Path, skip: &[&str], passphrase: &str) -> io::Result<Vec<u8>> {
    only_on_redb(dir, "backup")?;
    let mut skip = skip.to_vec();
    let mut extra = Vec::new();
    if let Some(store) = crate::files::store_of(dir) {
        skip.push(STORE_FILE);
        extra.push((
            STORE_FILE.to_owned(),
            crate::link::server::sidecar::backup_copy(&store, dir)?,
        ));
    }
    voice_copy(dir, &mut extra)?;
    idn_open_protocol::backup::make_with(dir, "site-manager", &skip, &extra, passphrase)
}

/// Why a restore is refused into a site machines have joined.
pub(crate) const MACHINES_JOINED: &str = "machines have joined this site: restore only into a Site Manager that only its own machine has joined";

/// In the Site Manager's folder: the key fingerprint of the machine it runs on
/// (`Config::host`, else `IDN_SITE_HOST_SPKI`), written at each start, none: no file.
/// Of this machine, not of the site: never in a backup, kept through a restore.
pub(crate) const THIS_MACHINE: &str = "this-machine.txt";
/// In the Site Manager's folder: the key fingerprints of the services this machine's host
/// joined with `join_own_site`, one a line. Of this machine, as [`THIS_MACHINE`].
pub(crate) const OWN_SERVICES: &str = "own-services.txt";

/// One writer of [`OWN_SERVICES`] at a time (services joining at once).
static OWN_SERVICES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The machine this Site Manager runs on, noted at its start ([`THIS_MACHINE`]).
pub(crate) fn note_this_machine(dir: &Path, fingerprint: Option<&str>) -> io::Result<()> {
    let f = dir.join(THIS_MACHINE);
    match fingerprint {
        Some(fp) => idn_common::fsutil::write(&f, format!("{fp}\n")),
        None => match std::fs::remove_file(&f) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// The fingerprint noted in [`THIS_MACHINE`].
pub(crate) fn this_machine(dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(dir.join(THIS_MACHINE)).ok()?;
    Some(s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// A service of this machine joined by its host ([`OWN_SERVICES`]); already noted: kept.
/// An error when the list there can't be read: written anew it would lose the others, which
/// then count as machines that joined ([`machines_joined`]).
pub(crate) fn note_own_service(dir: &Path, fingerprint: &str) -> io::Result<()> {
    use idn_common::sync::LockOk as _;
    let _one = OWN_SERVICES_LOCK.lock_ok();
    let f = dir.join(OWN_SERVICES);
    let mut s = match std::fs::read_to_string(&f) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", f.display()))),
    };
    if s.lines().any(|l| l.trim() == fingerprint) {
        return Ok(());
    }
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str(fingerprint);
    s.push('\n');
    idn_common::fsutil::write(&f, s)
}

/// This machine's own members of the site: [`THIS_MACHINE`] and [`OWN_SERVICES`].
fn own_members(dir: &Path) -> std::collections::HashSet<String> {
    [THIS_MACHINE, OWN_SERVICES]
        .iter()
        .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
        .flat_map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The site's machine list `list` (`devices.tsv`'s lines) without this machine's own members
/// ([`own_members`]), for a staged restore's check: the same list when it is staged and at
/// the start that puts it in place, whichever of this machine's own services joined in
/// between (one joining after the staging stopped the restore; [`machines_joined`]
/// doesn't count them either).
pub(crate) fn others(dir: &Path, list: &[u8]) -> Vec<u8> {
    let own = own_members(dir);
    let mut out = Vec::with_capacity(list.len());
    for l in list.split_inclusive(|b| *b == b'\n') {
        let fingerprint = l
            .split(|b| *b == b'\t')
            .nth(1)
            .and_then(|f| std::str::from_utf8(f).ok())
            .map(str::trim);
        if !fingerprint.is_some_and(|f| own.contains(f)) {
            out.extend_from_slice(l);
        }
    }
    out
}

/// Whether machines have joined the site (§SM.8: a restore is for a Site Manager with
/// none yet). This machine's own members don't count: the machine the Site Manager runs
/// on (it is given a certificate from the restored keys at the start) and the services
/// its host joined with `join_own_site` (each joins the restored site anew).
pub(crate) fn machines_joined(a: &idn_authority::Authority, dir: &Path) -> bool {
    let own = own_members(dir);
    a.devices().iter().any(|d| !own.contains(&d.fingerprint))
}

/// A site's backup `data` staged in the Site Manager's folder `dir` to take its place at
/// the next start (§SM.8), with the site's machine list as it is now where the Site
/// Manager keeps it, and what the person restoring keeps of the backup's keys and tokens.
pub(crate) fn stage(
    dir: &Path,
    data: &[u8],
    passphrase: &str,
    keep_api_keys: bool,
    keep_login_tokens: bool,
) -> io::Result<idn_open_protocol::backup::Manifest> {
    let (m, files) = idn_open_protocol::backup::open(data, passphrase)?;
    if m.kind != "site-manager" {
        return Err(io::Error::other(format!(
            "a backup of {:?}, not of a Site Manager",
            m.kind
        )));
    }
    let devices = crate::site_lists::devices_now(dir)?;
    idn_open_protocol::backup::stage_with(&files, dir, &others(dir, &devices))?;
    let note = crate::tokens::restore_note(keep_api_keys, keep_login_tokens);
    if let Err(e) = idn_open_protocol::backup::stage_note(dir, &note) {
        // (Said to have failed: not put in place at the next start without that choice.)
        let _ = idn_open_protocol::backup::unstage(dir);
        return Err(e);
    }
    Ok(m)
}

/// The storage locations of the Site Manager in `dir` put into the list of the restore
/// staged there, just before that takes its place ([`crate::site_lists::apply_staged`]): so
/// one entered or changed at any time before the restart is kept. Of two with one id the one
/// here wins where its sign-in can be opened: it is the newer, and the backup's is mostly
/// sealed with another machine's key. One that is only here, or only there, is kept too.
pub(crate) fn keep_locations(dir: &Path) -> io::Result<()> {
    use idn_storage::locations::{FILE, Locations};
    let staged = dir.join(idn_open_protocol::backup::STAGED);
    if !staged.is_dir() {
        return Ok(());
    }
    let list_of = |file: &Path| -> io::Result<Vec<serde_json::Value>> {
        let v = idn_common::fsutil::load_json::<serde_json::Value>(file)?.unwrap_or_default();
        Ok(v["locations"].as_array().cloned().unwrap_or_default())
    };
    let ours = list_of(&dir.join(FILE))?;
    if ours.is_empty() {
        return Ok(());
    }
    let theirs = list_of(&staged.join(FILE))?;
    let opened = Locations::load(dir);
    let opens = |id: &serde_json::Value| {
        id.as_str()
            .and_then(|id| opened.listed(id))
            .is_some_and(|l| l.location.is_ok())
    };
    let has =
        |list: &[serde_json::Value], id: &serde_json::Value| list.iter().any(|l| l["id"] == *id);
    let mut all: Vec<serde_json::Value> = ours
        .into_iter()
        .filter(|l| opens(&l["id"]) || !has(&theirs, &l["id"]))
        .collect();
    for l in theirs {
        if !has(&all, &l["id"]) {
            all.push(l);
        }
    }
    let text = serde_json::to_vec_pretty(&serde_json::json!({ "locations": all }))
        .map_err(io::Error::other)?;
    idn_common::fsutil::write_private(&staged.join(FILE), &text)
}

/// A stopped Site Manager's backup of `dir` (the command line's `backup`): as [`make`],
/// its closed `site.redb` copied table by table so the audit is left out (§SM.3.3).
pub(crate) fn make_stopped(dir: &Path, skip: &[&str], passphrase: &str) -> io::Result<Vec<u8>> {
    only_on_redb(dir, "backup")?;
    let mut skip = skip.to_vec();
    let mut extra = Vec::new();
    let file = dir.join(STORE_FILE);
    if file.is_file() {
        skip.push(STORE_FILE);
        let store = idn_store::Store::open_redb(&file)?;
        extra.push((
            STORE_FILE.to_owned(),
            crate::link::server::sidecar::backup_copy(&store, dir)?,
        ));
    }
    idn_open_protocol::backup::make_with(dir, "site-manager", &skip, &extra, passphrase)
}

/// Voice's open store (redb) as a consistent copy, in place of its file as it is written.
/// Nothing while Voice doesn't run (its file is then closed and copied as it is).
fn voice_copy(dir: &Path, extra: &mut Vec<(String, Vec<u8>)>) -> io::Result<()> {
    if let Some(b) = voice_store_copy(&dir.join("voice"))? {
        extra.push((VOICE_STORE_FILE.to_owned(), b));
    }
    Ok(())
}

/// The bytes of a consistent copy of Voice's open redb store in Voice's folder `vdir`
/// (one read transaction), or `None` while Voice doesn't run there or keeps its store in
/// Postgres. Made through a file of its own in `vdir` (`.part`: never in a backup or a
/// snapshot), removed after.
pub(crate) fn voice_store_copy(vdir: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(v) = crate::files::voice_store_of(vdir).filter(|s| !s.is_postgres()) else {
        return Ok(None);
    };
    let path = vdir.join(format!(
        "voice-backup-{}.redb.part",
        idn_open_protocol::random::token_hex(8)
    ));
    let made = v
        .read(|r| {
            let copy = idn_store::Store::open_redb(&path)?;
            // One commit (a commit per table synced the file each time).
            idn_store::snapshot::copy_tables_in_one(r, &copy, idn_voice::store::TABLES, &[])
                .map(drop)
        })
        .and_then(|()| std::fs::read(&path));
    let _ = std::fs::remove_file(&path);
    made.map(Some)
}

/// The backups' passphrase in memory: never in a debug line, never in the schedule's file.
#[derive(Clone, PartialEq, Default)]
pub(super) struct Passphrase(idn_common::secret::Secret);

impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "(none)"
        } else {
            "(hidden)"
        })
    }
}

impl std::ops::Deref for Passphrase {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// The passphrase kept in `dir`: none when there is none, or when it was sealed on another
/// machine (it is given again).
fn load_passphrase(dir: &Path) -> Passphrase {
    let Ok(sealed) = std::fs::read_to_string(dir.join(PASSPHRASE_FILE)) else {
        return Passphrase::default();
    };
    Passphrase(
        idn_cloud::Sealed::new(dir)
            .and_then(|k| k.open(&sealed))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
            .into(),
    )
}

/// `passphrase` kept in `dir`, sealed.
pub(crate) fn store_passphrase(dir: &Path, passphrase: &str) -> io::Result<()> {
    let sealed = idn_cloud::Sealed::new(dir)?.seal(passphrase.as_bytes());
    idn_common::fsutil::write_private(&dir.join(PASSPHRASE_FILE), sealed.as_bytes())
}

/// Why no backup is made without a passphrase.
const NO_PASSPHRASE: &str = "no passphrase for the backups on this machine: give it again \
     (backup_schedule; a site restored from a backup or moved to another machine comes \
     without it)";

/// The schedule as kept.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Schedule {
    #[serde(default)]
    pub on: bool,
    #[serde(default = "day")]
    pub every_hours: u32,
    #[serde(default = "week")]
    pub keep: u32,
    /// The storage location they are sent to, by its id; empty: none, they stay here.
    #[serde(default)]
    pub location: String,
    /// The folder in it; empty: its top.
    #[serde(default)]
    pub folder: String,
    /// Kept in its own file ([`load_passphrase`]).
    #[serde(skip)]
    pub passphrase: Passphrase,
    /// The last backup made (seconds since 1970; 0 none).
    #[serde(default)]
    pub last_ok: u64,
    /// The runs that failed since.
    #[serde(default)]
    pub tries: u32,
    /// The last run, made or failed: when, its file, why it failed.
    #[serde(default)]
    pub last_at: u64,
    #[serde(default)]
    pub last_file: String,
    #[serde(default)]
    pub last_error: String,
    /// Backups here may not be in the location yet.
    #[serde(default)]
    pub unsent: bool,
    /// When all of them last were, the last try, and the tries that failed since.
    #[serde(default)]
    pub sent_at: u64,
    #[serde(default)]
    pub send_tried_at: u64,
    #[serde(default)]
    pub send_tries: u32,
}

fn day() -> u32 {
    24
}

fn week() -> u32 {
    7
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            on: false,
            every_hours: day(),
            keep: week(),
            location: String::new(),
            folder: String::new(),
            passphrase: Passphrase::default(),
            last_ok: 0,
            tries: 0,
            last_at: 0,
            last_file: String::new(),
            last_error: String::new(),
            unsent: false,
            sent_at: 0,
            send_tried_at: 0,
            send_tries: 0,
        }
    }
}

/// The schedule kept in `dir`, or the default when there is none.
fn load(dir: &Path) -> Kept<Schedule> {
    let read = read_kept(&dir.join(SCHEDULE_FILE), |b| {
        serde_json::from_slice::<Schedule>(b).ok()
    });
    match read {
        Kept::Read(s) => Kept::Read(Some(with_passphrase(dir, s.unwrap_or_default()))),
        other => other,
    }
}

/// `s` as read from its file, with the passphrase kept in `dir`.
fn with_passphrase(dir: &Path, mut s: Schedule) -> Schedule {
    s.passphrase = load_passphrase(dir);
    if s.location.is_empty() {
        // (A folder is one in the location: kept without, it would be used in the next.)
        s.folder.clear();
    }
    s
}

fn store(dir: &Path, s: &Schedule) -> io::Result<()> {
    let b = serde_json::to_vec_pretty(s).map_err(io::Error::other)?;
    idn_common::fsutil::write_private(&dir.join(SCHEDULE_FILE), &b)?;
    crate::files::changed(dir);
    Ok(())
}

/// What the runs so far left in the schedule `run` (made, failed, sent), laid over `s`, as
/// read from its file: what a person sets stays as `s` has it.
fn lay_run(s: &mut Schedule, run: &Schedule) {
    s.last_ok = run.last_ok;
    s.tries = run.tries;
    s.last_at = run.last_at;
    s.last_file.clone_from(&run.last_file);
    s.last_error.clone_from(&run.last_error);
    s.unsent = run.unsent;
    s.sent_at = run.sent_at;
    s.send_tried_at = run.send_tried_at;
    s.send_tries = run.send_tries;
}

/// Removes the copies of the stores and the backups that a stop or a crash left half made in
/// the Site Manager's folder `dir` (a store's copy there isn't sealed). At the start, with
/// the store open: none is being made then, by a command line either, as that needs the
/// store too.
pub(crate) fn sweep_half_made(dir: &Path) {
    let places = [
        (dir.to_path_buf(), PREFIX, ".redb.part"),
        (dir.join("voice"), "voice-backup-", ".redb.part"),
        (dir.join(DEFAULT_FOLDER), PREFIX, ".idnsite.part"),
    ];
    for (folder, start, end) in places {
        for e in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(start)
                && name.ends_with(end)
                && e.file_type().is_ok_and(|t| t.is_file())
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// The backup files in `folder`, oldest first: (name, size, modified seconds).
fn files_in(folder: &Path) -> Vec<(String, u64, u64)> {
    let mut l: Vec<(String, u64, u64)> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with(PREFIX) && name.ends_with(SUFFIX)) {
                return None;
            }
            let m = e.metadata().ok()?;
            let at = m
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some((name, m.len(), at))
        })
        .collect();
    l.sort_by(|a, b| (a.2, &a.0).cmp(&(b.2, &b.0)));
    l
}

/// How a backup of the site `site` made on `host` starts: the site's id last, so that its
/// backups are known by it whatever the host is called ([`own_made`]).
fn own_prefix(host: &str, site: &str) -> String {
    format!("{PREFIX}{host}-{site}-")
}

/// Now, as a backup's name has it: `YYYYMMDD-HHMMSS`, local time.
fn stamp_now() -> String {
    idn_open_protocol::localtime::now().file_stamp()
}

/// Whether a backup that says it was made at `made` is further ahead of `now` than local
/// time can go back ([`AHEAD_MOST_S`]): the machine's clock was wrong then, or is now. Such a
/// one counts as older than every other. (It counted as the newest: it was never removed, and
/// each later backup was named after it.)
fn far_ahead(made: &str, now: &str) -> bool {
    stamp_secs(made) - stamp_secs(now) > AHEAD_MOST_S
}

/// The file name in `folder` of a new backup of the site `site`, begun with `own`
/// ([`own_prefix`]) and made at `now` ([`stamp_now`]): always the last of the site's there, as
/// [`prune`] and [`to_place`] order them. After one of the same second, or of a later one (local time went back:
/// the clocks changed, another time zone), it has that one's time and the next counter:
/// `…-2.idnsite`, `…-3.idnsite`. (Named by its own time it counted as older than that one:
/// it was removed at once, or never sent.) Backups are made one at a time: nothing takes the
/// name between this look and its rename.
fn new_name(folder: &Path, site: &str, own: &str, now: &str) -> String {
    let there = files_in(folder);
    let last = there
        .iter()
        .filter_map(|(n, _, _)| own_made(n, site))
        .filter(|(made, _)| !far_ahead(made, now))
        .max();
    match last {
        Some((made, n)) if made >= now => format!("{own}{made}-{}{SUFFIX}", n.saturating_add(1)),
        _ => format!("{own}{now}{SUFFIX}"),
    }
}

/// Removes the oldest of the backups of the site `site` in `folder` beyond `keep` (by when
/// they were made, then the counter of those of one second; one [`far_ahead`] of `now` before
/// the others); no other file is touched.
fn prune(folder: &Path, site: &str, keep: usize, now: &str) {
    // (By the time in the name, as in a place: a file's own time may be a copy's.)
    let mut l: Vec<(bool, String, u32, String)> = files_in(folder)
        .into_iter()
        .filter_map(|(name, _, _)| {
            let (made, n) = own_made(&name, site)?;
            Some((!far_ahead(made, now), made.to_owned(), n, name))
        })
        .collect();
    l.sort();
    for (_, _, _, old) in l.iter().take(l.len().saturating_sub(keep)) {
        let _ = std::fs::remove_file(folder.join(old));
    }
}

/// What is to be done for the place to hold the newest `keep` of the site `site`'s backups,
/// of those `here` and those `there` (names), ordered at `now` as [`prune`] does: the ones to
/// send, oldest first, and the ones there to remove.
fn to_place(
    here: &[String],
    there: &[String],
    site: &str,
    keep: usize,
    now: &str,
) -> (Vec<String>, Vec<String>) {
    let mut all: Vec<(bool, &str, u32, &String)> = here
        .iter()
        .chain(there.iter().filter(|n| !here.contains(n)))
        .filter_map(|n| own_made(n, site).map(|(at, c)| (!far_ahead(at, now), at, c, n)))
        .collect();
    all.sort();
    let kept = all.split_off(all.len().saturating_sub(keep));
    let names = |l: Vec<(bool, &str, u32, &String)>, want: bool| -> Vec<String> {
        l.into_iter()
            .filter(|(_, _, _, n)| there.contains(n) == want)
            .map(|(_, _, _, n)| n.clone())
            .collect()
    };
    (names(kept, false), names(all, true))
}

/// Whether `wait` seconds have passed at `now` since `at` (a time in the future counts as long
/// ago).
fn passed(now: u64, at: u64, wait: u64) -> bool {
    at > now || now - at >= wait
}

/// When backups that couldn't be sent are tried again (Unix seconds).
fn send_again_at(s: &Schedule) -> u64 {
    let wait = match s.send_tries {
        0 => 0,
        n => idn_cloud::backup::retry_wait(n).as_secs(),
    };
    s.send_tried_at + wait
}

/// When backups that couldn't be sent are tried again, for the location's health: `None` when
/// none wait to be, or when that isn't after `now` (they are due then).
fn next_send(s: &Schedule, now: u64) -> Option<u64> {
    let at = send_again_at(s);
    let waits = !s.location.is_empty() && s.unsent && s.send_tries > 0;
    // (Tried in the future: the clock was ahead then, and they are due.)
    (waits && s.send_tried_at <= now && at > now).then_some(at)
}

/// Whether a scheduled backup is due at `now` (seconds since 1970): `every_hours` after the
/// last one made, and after one that failed not before a wait that grows with each
/// ([`idn_cloud::backup::retry_wait`]; never longer than `every_hours`). A time in the
/// future (noted while the clock was set ahead) counts as long ago: else none ran until
/// the clock caught up with it. One that failed for want of a passphrase, given since, is
/// due without waiting for the period.
fn is_due(s: &Schedule, now: u64) -> bool {
    let every = u64::from(s.every_hours) * 3600;
    let passed = |at, wait| passed(now, at, wait);
    let wait = match s.tries {
        0 => 0,
        n => idn_cloud::backup::retry_wait(n).as_secs().min(every),
    };
    let given = s.last_error == NO_PASSPHRASE && !s.passphrase.is_empty();
    s.on && (given || passed(s.last_ok, every)) && passed(s.last_at, wait)
}

/// The schedule's last error as the status shows it: a failure for want of a passphrase
/// is over once one is given (the backup it is due for is made at the next look; the
/// status said both "set" and "give it again" until then).
fn shown_error(s: &Schedule) -> &str {
    if s.last_error == NO_PASSPHRASE && !s.passphrase.is_empty() {
        ""
    } else {
        &s.last_error
    }
}

/// The scheduled backups as a user of their storage location, for people.
const USE: &str = "site backup";

/// The event of a scheduled backup failing.
const FAILED: &str = "site_backup_failed";

/// What a run (`made`: its file's name, or why it failed) at `now` changes in the schedule,
/// and what is said of it: a failure once, until a backup is made again.
fn ended(
    s: &mut Schedule,
    made: Result<&str, &str>,
    now: u64,
) -> Option<(&'static str, String, serde_json::Value)> {
    s.last_at = now;
    match made {
        Ok(name) => {
            let failed = std::mem::take(&mut s.tries) > 0;
            s.last_ok = now;
            s.last_file = name.to_owned();
            s.last_error.clear();
            failed.then(|| {
                (
                    "ok",
                    format!("site backup: made again ({name})"),
                    serde_json::json!({"over": true, "last_ok": now, "file": name}),
                )
            })
        }
        Err(why) => {
            s.tries = s.tries.saturating_add(1);
            s.last_error = why.to_owned();
            (s.tries == 1).then(|| {
                (
                    "error",
                    format!("site backup failed: {why}"),
                    serde_json::json!({"error": why, "last_ok": s.last_ok}),
                )
            })
        }
    }
}

/// Backups on with no passphrase, as found at `now`: a run that failed ([`ended`]), said
/// though others failed before for another reason; `None` when it isn't so, or was said.
fn without_passphrase(
    s: &mut Schedule,
    now: u64,
) -> Option<(&'static str, String, serde_json::Value)> {
    if !s.on || !s.passphrase.is_empty() || s.last_error == NO_PASSPHRASE {
        return None;
    }
    s.tries = 0;
    ended(s, Err(NO_PASSPHRASE), now)
}

/// What keeps a Site Manager's scheduled backups in order.
#[derive(Default)]
pub(super) struct Backups {
    /// One backup made at a time (the schedule's and the API's wrote over each other).
    making: Mutex<()>,
    /// The schedule read, changed and written back by one at a time.
    schedule: Mutex<()>,
    /// A backup made, or the location changed: sent at the next step, not the next look.
    send: AtomicBool,
    /// The Site Manager stops: what is being sent ends, and nothing more is.
    stop: AtomicBool,
    /// The round of sending under way (one at a time), ended by this.
    sending: Mutex<Option<Sending>>,
    /// The next try, as the location's health has it from here.
    told: Mutex<Option<Told>>,
    /// The schedule as read last, for the status while its file can't be read.
    last: Mutex<Last>,
    /// The log has it that the location keeps what is to be removed there.
    said_kept: AtomicBool,
}

/// How long a round of sending may get no further before its location is said to fail (a
/// place that never answers holds it for as long as that lasts).
const STUCK_AFTER: Duration = Duration::from_secs(600);

/// A round of sending under way.
struct Sending {
    /// Ends it.
    stop: Arc<AtomicBool>,
    /// When it last got further.
    moved: Arc<Mutex<Instant>>,
    /// Its location was said to fail, as it got no further.
    said: bool,
}

impl Sending {
    /// What is to be said of it at `now`: `Some(true)` it is stuck, `Some(false)` it goes on
    /// again. While transfers are paused (`held`) it isn't expected to get further.
    fn look(&mut self, now: Instant, held: bool) -> Option<bool> {
        let mut moved = self.moved.lock_ok();
        if held && !self.said {
            *moved = now;
        }
        let stuck = now.saturating_duration_since(*moved) >= STUCK_AFTER;
        if stuck == self.said || self.stop.load(Ordering::SeqCst) {
            return None;
        }
        self.said = stuck;
        Some(stuck)
    }
}

/// What is known of the schedule's file from the last look at it ([`State::schedule`]).
#[derive(Default)]
struct Last {
    schedule: Schedule,
    /// What the last runs left, while the file can't be written ([`lay_run`]).
    run: Option<Schedule>,
    /// Why it can't be read now.
    unread: Option<String>,
    /// It was damaged, and that is still to be said ([`State::backups_say_damaged`]).
    damaged: bool,
}

/// Why there is no schedule any more, for people.
const DAMAGED: &str = "the schedule's file was damaged and set aside: scheduled backups are \
     off until they are set again (backup_schedule)";

/// When a location is tried again, told to its health.
struct Told {
    storage: Arc<idn_storage::Storage>,
    location: String,
    at: u64,
}

impl Told {
    /// No longer so (another feature's time since is left).
    fn end(self) {
        let mut said = Some(self.at);
        idn_cloud::backup::say_retry(&self.storage, &self.location, &mut said, None);
    }
}

impl Backups {
    /// What is being sent to the location ends, and nothing more is.
    pub(super) fn tell_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.let_go();
        if let Some(t) = self.told.lock_ok().take() {
            t.end();
        }
    }

    /// The health of `location` told when it is tried again (`None`: a try begins, or none
    /// comes by itself), in place of what was told before, of whichever location. Another
    /// feature's time there is left as it is.
    fn say_next(&self, storage: &Arc<idn_storage::Storage>, location: &str, next: Option<u64>) {
        let mut told = self.told.lock_ok();
        let same = |t: &Told| t.location == location && Some(t.at) == next;
        if told.as_ref().is_some_and(same) && storage.health(location).next_retry == next {
            return;
        }
        if let Some(t) = told.take() {
            t.end();
        }
        let Some(at) = next.filter(|_| !self.stop.load(Ordering::SeqCst)) else {
            return;
        };
        idn_cloud::backup::say_retry(storage, location, &mut None, next);
        // (Not taken, for another's time or a location that doesn't fail: said again at the
        // next look.)
        if storage.health(location).next_retry == next {
            *told = Some(Told {
                storage: storage.clone(),
                location: location.to_owned(),
                at,
            });
        }
    }

    /// Whether the time told has come: the try begins now, not at the next look.
    fn told_is_over(&self, now: u64) -> bool {
        self.told.lock_ok().as_ref().is_some_and(|t| t.at <= now)
    }

    /// The round of sending under way ends.
    fn let_go(&self) {
        if let Some(s) = &*self.sending.lock_ok() {
            s.stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Looks whether a scheduled backup is due, once a minute, and sends those made to the
/// location, until `stop`.
pub(super) fn begin(state: &Arc<State>, stop: Arc<AtomicBool>) -> io::Result<()> {
    begin_every(state, stop, Duration::from_secs(2), Duration::from_secs(60))
}

/// [`begin`], with a look every `look` and what is asked for followed within `step`. Making
/// them and sending them have a thread each: sending takes as long as the location does.
pub(super) fn begin_every(
    state: &Arc<State>,
    stop: Arc<AtomicBool>,
    step: Duration,
    look: Duration,
) -> io::Result<()> {
    if let Ok(s) = state.schedule() {
        state.backups_use(&s);
    }
    state.backups_say_damaged();
    state.backups_look_for_passphrase();
    let mut looked = std::time::Instant::now();
    steps(state, &stop, step, "idn-site-backups", move |s| {
        let Some(s) = s.upgrade() else { return };
        // (Found by any look at the schedule, the status's too.)
        s.backups_say_damaged();
        if looked.elapsed() < look {
            return;
        }
        // (Here: a round that is stuck holds the thread that sends.)
        s.backups_look_at_sending();
        s.backup_tick();
        looked = std::time::Instant::now();
    })?;
    let mut looked = std::time::Instant::now();
    steps(state, &stop, step, "idn-site-send", move |s| {
        let due = looked.elapsed() >= look;
        if due {
            looked = std::time::Instant::now();
        }
        let round = s.upgrade().and_then(|s| {
            let asked = s.backups.send.swap(false, Ordering::Relaxed);
            let again = s.backups.told_is_over(idn_common::epoch::secs());
            (due || asked || again)
                .then(|| s.backups_due(asked))
                .flatten()
        });
        // (The state isn't held meanwhile: a place that never answers would keep the site's
        // files open after its stop.)
        let Some(round) = round else { return };
        let sent = round.run();
        if let Some(s) = s.upgrade() {
            s.backups_sent(&round, sent);
        }
    })
}

/// `each` run every `step` on a thread called `name`, until `stop` or the end of `state`;
/// not begun once the site is stopping (it holds the store meanwhile).
fn steps(
    state: &Arc<State>,
    stop: &Arc<AtomicBool>,
    step: Duration,
    name: &str,
    mut each: impl FnMut(&Weak<State>) + Send + 'static,
) -> io::Result<()> {
    let (state, stop) = (Arc::downgrade(state), stop.clone());
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(step);
                let closing = match state.upgrade() {
                    Some(s) => s.authority.closing(),
                    None => return,
                };
                if !closing && !stop.load(Ordering::Relaxed) {
                    each(&state);
                }
            }
        })
        .map(drop)
}

/// A round of sending: all it needs, as it was when it began.
struct Round {
    schedule: Schedule,
    storage: Arc<idn_storage::Storage>,
    /// The backups' folder here.
    folder: PathBuf,
    /// The site's id.
    site: String,
    stop: Arc<AtomicBool>,
    /// When it last got further ([`Sending`]).
    moved: Arc<Mutex<Instant>>,
    /// The location was set anew before the round failed.
    changed: AtomicBool,
}

/// What a round of sending did.
struct Sent {
    /// The backups sent.
    n: usize,
    /// Why the oldest there beyond `keep` stay: the location won't have them removed.
    kept: Option<String>,
}

impl Round {
    /// The location brought up to date with the backups here; `None`: a pause began before it
    /// was done, the rest goes there after it.
    fn run(&self) -> io::Result<Option<Sent>> {
        let s = &self.schedule;
        // (Opened for each round: always as the location is now.)
        let place = self
            .storage
            .open(&s.location, &s.folder, self.stop.clone())?;
        self.bring_up(&place).map_err(|e| {
            // (Set anew meanwhile: that says nothing of the location as it is now, which the
            // next round finds.)
            self.changed.store(place.changed(), Ordering::SeqCst);
            let text = place.location().remote.hide(&e.to_string());
            idn_rclone::place::reworded(e, text)
        })
    }

    /// [`Round::run`], with the location open.
    fn bring_up(&self, place: &idn_storage::Opened) -> io::Result<Option<Sent>> {
        let s = &self.schedule;
        let further = || {
            *self.moved.lock_ok() = Instant::now();
        };
        place.reach("")?;
        let mut there = Vec::new();
        place.files("", &mut |e| {
            further();
            if own_made(&e.path, &self.site).is_some() {
                there.push(e.path);
            }
            Ok(())
        })?;
        let local = files_in(&self.folder);
        let here: Vec<String> = local.iter().map(|(name, _, _)| name.clone()).collect();
        let (send, gone) = to_place(&here, &there, &self.site, s.keep as usize, &stamp_now());
        let mut sent = 0;
        for name in &send {
            // (A file under way waits where it is; no other is begun.)
            if paused(&self.storage) {
                return Ok(None);
            }
            let from = self.folder.join(name);
            let at = local.iter().find(|l| l.0 == *name).map(|l| l.2);
            let with = idn_rclone::place::PutAs {
                modified: at,
                ..Default::default()
            };
            further();
            let mut before = 0;
            let mut told = |done: u64, _: u64| {
                if done != before {
                    before = done;
                    further();
                }
                true
            };
            match place.send(name, &from, with, &|| true, &mut told) {
                Ok(()) => sent += 1,
                // (Pruned here meanwhile, a newer one made.)
                Err(_) if !from.exists() => {}
                Err(e) => return Err(e),
            }
        }
        for name in &gone {
            further();
            match place.remove(name) {
                // (An object lock, or a key that may write and not delete: the backups are
                // there all the same, and an old one stays. It failed every round from the
                // first backup past `keep` on, said not to be sent, for ever.)
                Err(e) if idn_storage::kept::removal_only(&e) => {
                    return Ok(Some(Sent {
                        n: sent,
                        kept: Some(e.to_string()),
                    }));
                }
                r => r?,
            }
        }
        Ok(Some(Sent {
            n: sent,
            kept: None,
        }))
    }
}

/// Whether `v`, a `backup_schedule`'s body, has none of the fields it sets: it only asks how
/// the schedule is ([`State::backups_state`]).
pub(super) fn sets_nothing(v: &serde_json::Value) -> bool {
    // (A field it doesn't have is no question: refused as a change.)
    v.as_object().is_none_or(|o| {
        o.iter()
            .all(|(k, v)| v.is_null() && SCHEDULE_FIELDS.contains(&k.as_str()))
    })
}

/// The fields of a `backup_schedule`'s body.
const SCHEDULE_FIELDS: &[&str] = &[
    "on",
    "every_hours",
    "keep",
    "location",
    "folder",
    "passphrase",
];

/// Whether the transfers of `storage`'s program are paused now.
fn paused(storage: &idn_storage::Storage) -> bool {
    storage
        .live()
        .is_some_and(|l| l.mode == idn_storage::LiveMode::Pause)
}

impl State {
    /// The schedule as kept now. A damaged file is set aside and said: none is set from then
    /// on. The error: it can't be read now (logged once): nothing is saved over it, and what
    /// was to be done waits for a later look. (It was taken as "no backups", for good.)
    fn schedule(&self) -> Result<Schedule, SiteError> {
        let say = |why: &str| self.log_named(&format!("backups: {why}"));
        let last = || self.backups.last.lock_ok();
        let mut s = match load(&self.dir) {
            Kept::Read(s) => s.unwrap_or_default(),
            Kept::Damaged(why) => {
                last().damaged = true;
                say(&why);
                with_passphrase(&self.dir, Schedule::default())
            }
            Kept::Unread(why) => {
                let before = last().unread.replace(why.clone());
                if before.is_none() {
                    say(&why);
                }
                return Err(unread(&why));
            }
        };
        let was_unread = {
            let mut last = last();
            if let Some(run) = &last.run {
                lay_run(&mut s, run);
            }
            last.schedule = s.clone();
            last.unread.take().is_some()
        };
        if was_unread {
            // (Not known at the start, perhaps.)
            self.backups_use(&s);
        }
        Ok(s)
    }

    /// `s` kept after a run. While its file can't be written (a full disk), what the runs left
    /// is kept in memory, until a write works: a failed backup then counts as one, is said
    /// once and shown, and its wait grows. (With the file alone, each look found the run
    /// before it undone: a backup tried and its failure said again every minute.)
    fn schedule_keep(&self, s: &Schedule) {
        let kept = store(&self.dir, s);
        let had = {
            let mut last = self.backups.last.lock_ok();
            let run = kept.is_err().then(|| s.clone());
            std::mem::replace(&mut last.run, run).is_some()
        };
        if let Err(e) = kept
            && !had
        {
            self.log(&format!("backups: {SCHEDULE_FILE}: {e}"));
        }
    }

    /// Says that the schedule's file was damaged, once: a scheduled backup that failed
    /// ([`ended`]), over when one is made again. With nothing locked: whoever hears of it may
    /// look at the schedule.
    fn backups_say_damaged(&self) {
        if !std::mem::take(&mut self.backups.last.lock_ok().damaged) || on_postgres(&self.dir) {
            return;
        }
        let said = {
            let _one = self.backups.schedule.lock_ok();
            let Ok(mut s) = self.schedule() else {
                // (Said at a later look.)
                self.backups.last.lock_ok().damaged = true;
                return;
            };
            s.tries = 0;
            let said = ended(&mut s, Err(DAMAGED), idn_common::epoch::secs());
            // (For the status, and for the end of it to be said.)
            self.schedule_keep(&s);
            said
        };
        if let Some((level, text, fields)) = said {
            self.watch.events.emit(FAILED, level, &text, fields);
        }
    }

    /// `backup_schedule {on?, every_hours?, keep?, location?, folder?, passphrase?}`
    /// (admins): the fields given; a passphrase is needed (at least 8 characters) to turn it
    /// on. `location`: a storage location's id ("" none: the backups stay here), `folder` a
    /// path in it ("" its top). (One with nothing to set doesn't come here: [`sets_nothing`].)
    pub(super) fn backup_schedule(&self, v: &serde_json::Value) -> Result<(), SiteError> {
        let (s, moved) = {
            let _one = self.backups.schedule.lock_ok();
            let mut s = self.schedule()?;
            let before = (s.location.clone(), s.folder.clone());
            self.schedule_change(&mut s, v)?;
            let moved = before != (s.location.clone(), s.folder.clone());
            if moved {
                // (Those made before go to the new place too.)
                s.unsent = !s.location.is_empty();
                (s.sent_at, s.send_tried_at, s.send_tries) = (0, 0, 0);
                self.backups.say_next(&self.storage.here, &s.location, None);
            }
            if v["passphrase"].is_string() {
                store_passphrase(&self.dir, &s.passphrase)
                    .map_err(|e| said_as(&e, format_args!("{PASSPHRASE_FILE}: {e}")))?;
            }
            store(&self.dir, &s)?;
            // (With what the runs left, read into it above.)
            self.backups.last.lock_ok().run = None;
            self.backups_use(&s);
            (s, moved)
        };
        // (What goes to the old place still isn't waited for.)
        if moved {
            self.backups.let_go();
        }
        self.backups.send.store(true, Ordering::Relaxed);
        let to = self.storage.here.locations().listed(&s.location);
        self.log(&format!(
            "backups: {} every {} h, keeping {}{}",
            if s.on { "on" } else { "off" },
            s.every_hours,
            s.keep,
            to.map(|l| format!(", sent to {}", l.name))
                .unwrap_or_default()
        ));
        Ok(())
    }

    /// The fields of `v` changed in `s`, checked ([`State::backup_schedule`]): a field it
    /// doesn't have, or a value of another kind, is refused. (Both were passed over, and the
    /// answer was that it was done.)
    fn schedule_change(&self, s: &mut Schedule, v: &serde_json::Value) -> Result<(), SiteError> {
        crate::commands::only_fields(v, SCHEDULE_FIELDS)?;
        for k in ["location", "folder", "passphrase"] {
            if !v[k].is_null() && !v[k].is_string() {
                return Err(format!("{k}: a text").into());
            }
        }
        let on = match &v["on"] {
            serde_json::Value::Null => None,
            _ => Some(crate::flag_in(v, "on").ok_or("on: true or false")?),
        };
        if !v["every_hours"].is_null() {
            let h = v["every_hours"].as_u64().filter(|h| (1..=168).contains(h));
            s.every_hours = h.ok_or("every_hours: 1 to 168")? as u32;
        }
        if !v["keep"].is_null() {
            let k = v["keep"].as_u64().filter(|k| (1..=100).contains(k));
            s.keep = k.ok_or("keep: 1 to 100")? as u32;
        }
        if let Some(id) = v["location"].as_str().map(str::trim) {
            if !id.is_empty() {
                let l = self.storage.here.locations().get(id);
                let l = l.map_err(|e| storage::place_error(&e, "location: "))?;
                if !l.is_for(idn_storage::SITE_MANAGER) {
                    return Err(Code::Conflict.why(format!(
                        "location: {} is on another machine: the backups are made here",
                        l.name
                    )));
                }
            } else if v["folder"].is_null() {
                s.folder.clear();
            }
            s.location = id.to_owned();
        }
        if let Some(f) = v["folder"].as_str() {
            let f = f.trim();
            if !f.is_empty() {
                if s.location.is_empty() {
                    return Err("folder: goes with a storage location (location)".into());
                }
                if !idn_rclone::path::is_path(f.trim_end_matches('/')) {
                    return Err("folder: a plain path in the location (empty: its top)".into());
                }
            }
            s.folder = f.trim_end_matches('/').to_owned();
        }
        if let Some(p) = v["passphrase"].as_str() {
            if p.chars().count() < idn_open_protocol::backup::MIN_PASSPHRASE {
                return Err(format!(
                    "passphrase: at least {} characters",
                    idn_open_protocol::backup::MIN_PASSPHRASE
                )
                .into());
            }
            s.passphrase = Passphrase(p.into());
        }
        if let Some(on) = on {
            if on {
                only_on_redb(&self.dir, "scheduled backups")?;
            }
            if on && s.passphrase.is_empty() {
                return Err(
                    Code::Conflict.why("a passphrase first: the backups are encrypted with it")
                );
            }
            s.on = on;
        }
        Ok(())
    }

    /// The location the schedule names said to be in use
    /// ([`idn_storage::Storage::set_use`]), also while it is off.
    fn backups_use(&self, s: &Schedule) {
        self.storage.here.set_use(USE, Some(&s.location));
    }

    /// Makes a backup now into the backups' folder (with the schedule's passphrase), the
    /// oldest beyond `keep` removed: the file's name. It is sent to the location soon after
    /// ([`begin_every`]).
    pub(super) fn backup_now(&self) -> Result<String, SiteError> {
        let _one = self.backups.making.lock_ok();
        let s = self.schedule()?;
        // (Asked for by a person before any was given: said to them, no failed run.)
        if s.passphrase.is_empty() && !s.on {
            return Err(Code::Conflict.why(NO_PASSPHRASE));
        }
        let folder = self.backups_folder();
        let made = (|| -> io::Result<String> {
            // (Scheduled, and the passphrase stayed on the machine the site came from: a
            // failed run, said once and in the status.)
            if s.passphrase.is_empty() {
                return Err(Code::Conflict.io(NO_PASSPHRASE));
            }
            std::fs::create_dir_all(&folder)?;
            let b = make(&self.dir, &backup_skip(), &s.passphrase)?;
            let site = self.authority.site_id();
            let host = idn_open_protocol::discovery::hostname().to_lowercase();
            let now = stamp_now();
            let name = new_name(&folder, &site, &own_prefix(&host, &site), &now);
            let part = folder.join(format!("{name}.part"));
            idn_common::fsutil::write_private(&part, &b)?;
            std::fs::rename(&part, folder.join(&name))?;
            // The oldest beyond `keep` (this site's only, by name).
            prune(&folder, &site, s.keep as usize, &now);
            Ok(name)
        })()
        .map_err(SiteError::from);
        match &made {
            Ok(name) => self.log(&format!("backups: {name} made")),
            Err(e) => self.log(&format!("backups: failed: {e}")),
        }
        // The schedule as it is now (changed meanwhile, perhaps: turned off, another
        // folder): only what this backup says is written back.
        let said = {
            let _one = self.backups.schedule.lock_ok();
            // (Not readable now: nothing is noted, and a scheduled one is made again.)
            self.schedule().ok().and_then(|mut s| {
                let said = ended(
                    &mut s,
                    made.as_deref().map_err(|e| e.text.as_str()),
                    idn_common::epoch::secs(),
                );
                s.unsent |= made.is_ok() && !s.location.is_empty();
                self.schedule_keep(&s);
                said
            })
        };
        if let Some((level, text, fields)) = said {
            self.watch.events.emit(FAILED, level, &text, fields);
        }
        self.backups.send.store(true, Ordering::Relaxed);
        made
    }

    /// A round that sends the backups not in the location yet there, and removes the oldest
    /// there beyond `keep`: when there may be some and, unless `asked`, when that is due
    /// after a try that failed. None while one is under way, nor while transfers are paused:
    /// a later look begins it. The location's health is told when that is, and nothing once it
    /// begins.
    fn backups_due(&self, asked: bool) -> Option<Round> {
        // (A change of the place comes before this, or finds the round to end.)
        let _one = self.backups.schedule.lock_ok();
        let s = self.schedule().ok()?;
        let now = idn_common::epoch::secs();
        // (Tried ahead of its time in the future: the clock was ahead then.)
        let due = asked || s.send_tried_at > now || now >= send_again_at(&s);
        let storage = self.storage.here.clone();
        let held = paused(&storage);
        if s.location.is_empty() || !s.unsent || !due || held {
            // (Held by a pause, when it is tried isn't known.)
            let next = next_send(&s, now).filter(|_| !held);
            self.backups.say_next(&storage, &s.location, next);
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let moved = Arc::new(Mutex::new(Instant::now()));
        {
            let mut sending = self.backups.sending.lock_ok();
            if sending.is_some() {
                return None;
            }
            *sending = Some(Sending {
                stop: stop.clone(),
                moved: moved.clone(),
                said: false,
            });
        }
        self.backups.say_next(&storage, &s.location, None);
        // (Told to stop just before: whoever comes later finds this round.)
        if self.backups.stop.load(Ordering::SeqCst) {
            stop.store(true, Ordering::SeqCst);
        }
        Some(Round {
            schedule: s,
            storage,
            folder: self.backups_folder(),
            site: self.authority.site_id(),
            stop,
            moved,
            changed: AtomicBool::new(false),
        })
    }

    /// Once a minute ([`begin`]): the location of a round of sending that gets no further is
    /// said to fail, and to work once the round goes on. (A share that never answers held the
    /// backups here with nothing said.)
    fn backups_look_at_sending(&self) {
        let storage = &self.storage.here;
        let held = paused(storage);
        let stuck = match &mut *self.backups.sending.lock_ok() {
            Some(s) => s.look(Instant::now(), held),
            None => None,
        };
        let (Some(stuck), Ok(s)) = (stuck, self.schedule()) else {
            return;
        };
        if stuck {
            let why = format!(
                "the place hasn't answered for {} minutes",
                STUCK_AFTER.as_secs() / 60
            );
            self.log(&format!(
                "backups: not sent to the storage location yet: {why}"
            ));
            storage.report_failed(&s.location, &io::Error::new(io::ErrorKind::TimedOut, why));
        } else {
            storage.report_ok(&s.location);
        }
    }

    /// The round `r` ended with `sent`: noted. A failure is the location's to tell of.
    fn backups_sent(&self, r: &Round, sent: io::Result<Option<Sent>>) {
        *self.backups.sending.lock_ok() = None;
        let s = &r.schedule;
        // (Ended by us, or by a pause: what is owed stays owed.)
        if r.stop.load(Ordering::SeqCst) || matches!(sent, Ok(None)) {
            return;
        }
        // (Told with nothing locked: whoever hears of it may look at the schedule.)
        let storage = &self.storage.here;
        match &sent {
            Ok(_) => storage.report_ok(&s.location),
            Err(_) if r.changed.load(Ordering::SeqCst) => None,
            Err(e) => storage.report_failed(&s.location, e),
        };
        let _one = self.backups.schedule.lock_ok();
        // (Not readable now: what was sent is found there at the next round.)
        let Ok(mut n) = self.schedule() else { return };
        // (Another place meanwhile: this says nothing of it.)
        if (&n.location, &n.folder) != (&s.location, &s.folder) {
            return;
        }
        n.send_tried_at = idn_common::epoch::secs();
        match sent {
            Ok(sent) => {
                let (sent, kept) = sent.map_or((0, None), |s| (s.n, s.kept));
                (n.send_tries, n.sent_at) = (0, n.send_tried_at);
                // (One made meanwhile is still to be sent.)
                n.unsent = n.last_file != s.last_file;
                if sent > 0 {
                    self.log(&format!("backups: {sent} sent to the storage location"));
                }
                // (Once, not at each backup.)
                let said = self
                    .backups
                    .said_kept
                    .swap(kept.is_some(), Ordering::Relaxed);
                if let Some(why) = kept.filter(|_| !said) {
                    self.log(&format!(
                        "backups: the oldest in the storage location stay there, more than are \
                         to be kept: it doesn't let them be removed ({why})"
                    ));
                }
            }
            Err(e) => {
                n.send_tries = n.send_tries.saturating_add(1);
                let next = next_send(&n, n.send_tried_at);
                self.backups.say_next(storage, &s.location, next);
                self.log(&format!("backups: not sent to the storage location: {e}"));
            }
        }
        self.schedule_keep(&n);
    }

    /// The folder the scheduled backups are made in.
    pub(super) fn backups_folder(&self) -> PathBuf {
        self.dir.join(DEFAULT_FOLDER)
    }

    /// Whether scheduled backups are on with no passphrase here: none can be made.
    pub(super) fn backups_without_passphrase(&self) -> bool {
        self.schedule()
            .is_ok_and(|s| s.on && s.passphrase.is_empty())
    }

    /// Scheduled backups that can't be made for want of a passphrase said now, once, not
    /// when the next is due ([`without_passphrase`]).
    fn backups_look_for_passphrase(&self) {
        if on_postgres(&self.dir) {
            return;
        }
        let said = {
            let _one = self.backups.schedule.lock_ok();
            let Ok(mut s) = self.schedule() else { return };
            let Some(said) = without_passphrase(&mut s, idn_common::epoch::secs()) else {
                return;
            };
            self.schedule_keep(&s);
            said
        };
        let (level, text, fields) = said;
        self.log(&format!("backups: failed: {NO_PASSPHRASE}"));
        self.watch.events.emit(FAILED, level, &text, fields);
    }

    /// Once a minute ([`begin`]): a backup when one is due.
    fn backup_tick(&self) {
        // (On Postgres the application backs up its database: none made here.)
        if on_postgres(&self.dir) {
            return;
        }
        self.backups_look_for_passphrase();
        if self
            .schedule()
            .is_ok_and(|s| is_due(&s, idn_common::epoch::secs()))
        {
            let _ = self.backup_now();
        }
    }

    /// The schedule for the status (never its passphrase) with the files here. `location`: how
    /// sending does is in its own health; `unsent`: some may not be there yet. While its file
    /// can't be read: as it was read last, `last_error` saying so.
    pub(super) fn backups_state(&self) -> serde_json::Value {
        let s = self.schedule().unwrap_or_else(|e| Schedule {
            last_error: e.text,
            ..self.backups.last.lock_ok().schedule.clone()
        });
        let folder = self.backups_folder();
        serde_json::json!({
            "on": s.on,
            "every_hours": s.every_hours,
            "keep": s.keep,
            "location": s.location,
            "folder": s.folder,
            "sent_at": (s.sent_at > 0).then_some(s.sent_at),
            "unsent": s.unsent,
            "made_in": folder.display().to_string(),
            "passphrase_set": !s.passphrase.is_empty(),
            "last_at": (s.last_at > 0).then_some(s.last_at),
            "last_file": s.last_file,
            "last_error": shown_error(&s),
            "files": files_in(&folder)
                .into_iter()
                .rev()
                .map(|(name, size, at)| serde_json::json!({"name": name, "size": size, "at": at}))
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The schedule in `dir`, its file read or none there.
    fn read(dir: &Path) -> Schedule {
        match load(dir) {
            Kept::Read(s) => s.unwrap(),
            Kept::Damaged(why) | Kept::Unread(why) => panic!("{why}"),
        }
    }

    /// A schedule's body with nothing in it, or only nulls, asks; any field given sets (one it
    /// doesn't have too: refused then).
    #[test]
    fn a_body_without_a_field_sets_nothing() {
        use serde_json::json;
        for v in [json!({}), json!(null), json!({"on": null, "folder": null})] {
            assert!(sets_nothing(&v), "{v}");
        }
        for v in [
            json!({"on": false}),
            json!({"every_hours": 24}),
            json!({"keep": 7}),
            json!({"location": ""}),
            json!({"folder": ""}),
            json!({"passphrase": ""}),
            json!({"other": 1}),
            json!({"on": null, "every_hour": null}),
        ] {
            assert!(!sets_nothing(&v), "{v}");
        }
    }

    /// A round that gets no further is said once to be stuck, and once to go on; one held by
    /// a pause, or told to end, isn't.
    #[test]
    fn a_round_that_is_stuck_is_said_once() {
        let began = Instant::now();
        let moved = Arc::new(Mutex::new(began));
        let mut s = Sending {
            stop: Arc::new(AtomicBool::new(false)),
            moved: moved.clone(),
            said: false,
        };
        let later = began + STUCK_AFTER;
        assert_eq!(s.look(later - Duration::from_secs(1), false), None);
        assert_eq!(s.look(later, false), Some(true));
        assert_eq!(s.look(later + STUCK_AFTER, false), None);
        *moved.lock_ok() = later + STUCK_AFTER;
        assert_eq!(s.look(later + STUCK_AFTER, false), Some(false));
        let paused = later + STUCK_AFTER * 3;
        assert_eq!(s.look(paused, true), None);
        assert_eq!(s.look(paused, false), None);
        s.stop.store(true, Ordering::SeqCst);
        assert_eq!(s.look(paused + STUCK_AFTER, false), None);
    }

    /// Only the names of half-made copies and backups go at the start.
    #[test]
    fn half_made_backups_are_swept() {
        let d = idn_common::testing::TempDir::new("idn-sm-half-made");
        let gone = [
            "site-backup-0123abcd.redb.part",
            "voice/voice-backup-0123abcd.redb.part",
            "backups/site-backup-host-ab-20260101-000000.idnsite.part",
        ];
        let stay = [
            "site.redb",
            "site-backup-0123abcd.redb",
            "voice/voice.redb",
            "voice/r1.part",
            "backups/site-backup-host-ab-20260101-000000.idnsite",
        ];
        for n in gone.iter().chain(&stay) {
            let p = d.join(n);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        sweep_half_made(d.path());
        assert!(gone.iter().all(|n| !d.join(n).exists()));
        assert!(stay.iter().all(|n| d.join(n).exists()));
    }

    /// The status no longer asks for a passphrase that was given, and shows any other error.
    #[test]
    fn a_passphrase_given_ends_the_ask_for_one_in_the_status() {
        let mut s = Schedule {
            last_error: NO_PASSPHRASE.into(),
            ..Schedule::default()
        };
        assert_eq!(shown_error(&s), NO_PASSPHRASE);
        s.passphrase = Passphrase("one".into());
        assert_eq!(shown_error(&s), "");
        s.last_error = "the disk is full".into();
        assert_eq!(shown_error(&s), "the disk is full");
    }

    /// A staged restore's machine list leaves this machine's own members out: a service of
    /// the host that joins after the staging changes nothing of it, another machine does.
    #[test]
    fn a_service_of_the_host_joined_since_doesnt_change_the_staged_list() {
        let dir = idn_common::testing::TempDir::new("idn-sm-others");
        idn_common::fsutil::write(dir.join(THIS_MACHINE), "aa\n").unwrap();
        note_own_service(&dir, "bb").unwrap();
        let line = |serial: u32, fp: &str| format!("{serial}\t{fp}\tapp\t0\t0\tName\n");
        let staged = others(&dir, (line(1, "aa") + &line(2, "bb")).as_bytes());
        assert!(staged.is_empty(), "only its own");
        // A service joined after the staging, noted as it joined.
        note_own_service(&dir, "cc").unwrap();
        let now = line(1, "aa") + &line(2, "bb") + &line(3, "cc");
        assert_eq!(others(&dir, now.as_bytes()), staged);
        // Another machine counts, whole line kept.
        let with = now + &line(4, "dd");
        assert_eq!(others(&dir, with.as_bytes()), line(4, "dd").as_bytes());
        // A name that holds an own fingerprint is no own member.
        let named = "5\tee\tapp\t0\t0\taa\n";
        assert_eq!(others(&dir, named.as_bytes()), named.as_bytes());
    }

    /// This machine's own services are noted one a line, each once; a list that can't be
    /// read is left as it is.
    #[test]
    fn a_list_of_own_services_that_cant_be_read_is_kept() {
        let d = idn_common::testing::TempDir::new("idn-sm-own-services");
        for fp in ["aa", "bb", "aa"] {
            note_own_service(&d, fp).unwrap();
        }
        let f = d.join(OWN_SERVICES);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "aa\nbb\n");
        // (Not text: read_to_string fails, with the file there.)
        std::fs::write(&f, b"aa\n\xff\n").unwrap();
        let e = note_own_service(&d, "cc").unwrap_err();
        assert!(e.to_string().contains(OWN_SERVICES), "{e}");
        assert_eq!(std::fs::read(&f).unwrap(), b"aa\n\xff\n");
    }

    /// Oldest first by when they were made, the name only breaking a tie: named against
    /// their age here (the test passed on name order alone).
    #[test]
    fn only_backup_files_are_listed_oldest_first() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups");
        let aged = |name: &str, data: &[u8], secs_ago: u64| {
            let p = d.join(name);
            std::fs::write(&p, data).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
            f.set_modified(at).unwrap();
        };
        aged("site-backup-a-20261102-000000.idnsite", b"1", 120);
        aged("site-backup-a-20261101-000000.idnsite", b"22", 60);
        std::fs::write(d.join("notes.txt"), b"x").unwrap();
        let l = files_in(&d);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].0, "site-backup-a-20261102-000000.idnsite");
        assert_eq!(l[1].1, 2);
    }

    /// The place holds the newest of those here and there; another's are left alone.
    #[test]
    fn the_location_is_brought_up_to_date() {
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let n = |day: u32| format!("{own}2026110{day}-000000{SUFFIX}");
        let second = format!("{own}20261103-000000-2{SUFFIX}");
        let other = "site-backup-a-fedcba9876543210-20261101-000000.idnsite".to_owned();
        let here = [n(2), n(3), second.clone(), other.clone()];
        let there = [n(1), n(2), other];
        let now = "20261104-000000";
        assert_eq!(
            to_place(&here, &there, site, 3, now),
            (vec![n(3), second.clone()], vec![n(1)])
        );
        // One here so old that it wouldn't stay isn't sent.
        assert_eq!(
            to_place(&[n(1), n(3)], &[n(2)], site, 2, now),
            (vec![n(3)], vec![])
        );
        assert_eq!(to_place(&[], &[n(1)], site, 2, now), (vec![], vec![]));
        // Those made under another host name are of the same series: they age out.
        let old = |day: u32| {
            format!(
                "{}2026110{day}-000000{SUFFIX}",
                own_prefix("4f1c-box", site)
            )
        };
        assert_eq!(
            to_place(&[n(3), n(4)], &[old(1), old(2), n(3)], site, 2, now),
            (vec![n(4)], vec![old(1), old(2)])
        );
        assert_eq!(
            to_place(&[n(3)], &[old(1), old(2)], site, 2, now),
            (vec![n(3)], vec![old(1)])
        );
    }

    /// A store that holds the backups `there` under `folder` and takes no removal: its address.
    fn keeping(folder: &str, there: &[String]) -> String {
        use std::io::{BufRead as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", l.local_addr().unwrap());
        let items: String = there
            .iter()
            .map(|n| format!("<Contents><Key>{folder}/{n}</Key><Size>1</Size></Contents>"))
            .collect();
        let list = format!("<ListBucketResult>{items}</ListBucketResult>");
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut r = io::BufReader::new(s.unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    match r.read_line(&mut line) {
                        Ok(n) if n > 0 && line != "\r\n" => {}
                        _ => break,
                    }
                }
                let denied = "<Error><Code>AccessDenied</Code></Error>";
                let (status, body) = match first.split(' ').next().unwrap() {
                    "GET" => ("200 OK", list.as_str()),
                    "HEAD" => ("200 OK", ""),
                    _ => ("403 Forbidden", denied),
                };
                let _ = write!(
                    r.get_mut(),
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        address
    }

    /// Backups that are all there count as sent, though the location won't have the oldest
    /// removed.
    #[test]
    fn a_location_that_keeps_the_oldest_has_the_backups_all_the_same() {
        let d = idn_common::testing::TempDir::new("sm-backups-kept-there");
        let site = "0123456789abcdef";
        let n = |day: u32| format!("{}2026110{day}-000000{SUFFIX}", own_prefix("a", site));
        let folder = d.join("backups");
        std::fs::create_dir_all(&folder).unwrap();
        for day in [2, 3] {
            std::fs::write(folder.join(n(day)), b"b").unwrap();
        }
        let storage = idn_storage::Storage::at(&d.join("state"));
        let remote = idn_rclone::Remote::S3 {
            provider: String::new(),
            endpoint: keeping("site", &[n(1), n(2), n(3)]),
            region: "garage".into(),
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "a-secret-key".into(),
            bucket: "copies".into(),
            path: String::new(),
            path_style: None,
            ca: None,
        };
        let scope = idn_storage::Scope::Machine(idn_storage::SITE_MANAGER.into());
        let l = idn_storage::Location::new("Store", remote, scope, "").unwrap();
        storage.locations().put(l.clone()).unwrap();
        let round = Round {
            schedule: Schedule {
                location: l.id,
                folder: "site".into(),
                keep: 2,
                ..Default::default()
            },
            storage,
            folder,
            site: site.into(),
            stop: Arc::default(),
            moved: Arc::new(Mutex::new(Instant::now())),
            changed: AtomicBool::new(false),
        };
        let sent = round.run().unwrap().unwrap();
        assert_eq!(sent.n, 0);
        assert!(sent.kept.is_some_and(|why| why.contains("AccessDenied")));
        assert!(!round.changed.load(Ordering::SeqCst));
    }

    /// The next try is one still to come of backups that wait to be sent.
    #[test]
    fn the_next_try_to_send_is_one_still_to_come() {
        let now = 1_765_000_000;
        let first = idn_cloud::backup::retry_wait(1).as_secs();
        let waits = Schedule {
            location: "loc-a".into(),
            unsent: true,
            send_tries: 1,
            send_tried_at: now,
            ..Schedule::default()
        };
        assert_eq!(next_send(&waits, now), Some(now + first));
        assert_eq!(next_send(&waits, now + first), None, "due");
        assert_eq!(next_send(&waits, now - 60), None, "the clock was ahead");
        for none in [
            Schedule {
                unsent: false,
                ..waits.clone()
            },
            Schedule {
                send_tries: 0,
                ..waits.clone()
            },
            Schedule {
                location: String::new(),
                ..waits.clone()
            },
        ] {
            assert_eq!(next_send(&none, now), None);
        }
    }

    /// The health's next try is the backups' to change only while it is the one they told.
    #[test]
    fn the_next_try_told_is_the_backups_own() {
        use idn_storage::{Location, SITE_MANAGER};
        let d = idn_common::testing::TempDir::new("idn-sm-backups-next-try");
        let storage = idn_storage::Storage::at(d.path());
        let gone = |e: &str| std::io::Error::new(std::io::ErrorKind::NotConnected, e.to_owned());
        for id in ["loc-a", "loc-b"] {
            let v = serde_json::json!({"id": id, "name": id,
                "remote": {"kind": "folder", "path": d.join(id).display().to_string()}});
            let l = Location::from_call(&v, SITE_MANAGER).unwrap();
            storage.locations().add(l).unwrap();
            storage.report_failed(id, &gone("away"));
        }
        let next = |id: &str| storage.health(id).next_retry;
        let b = Backups::default();
        b.say_next(&storage, "loc-a", Some(50));
        assert_eq!(next("loc-a"), Some(50));
        assert!(!b.told_is_over(49) && b.told_is_over(50));
        b.say_next(&storage, "loc-a", Some(60));
        assert_eq!(next("loc-a"), Some(60));
        // A try begins; another location; the end.
        b.say_next(&storage, "loc-a", None);
        assert_eq!(next("loc-a"), None);
        assert!(!b.told_is_over(u64::MAX));
        b.say_next(&storage, "loc-a", Some(70));
        b.say_next(&storage, "loc-b", Some(80));
        assert_eq!((next("loc-a"), next("loc-b")), (None, Some(80)));
        // Another feature's: neither taken over nor taken away.
        storage.retry_at("loc-b", Some(90));
        b.say_next(&storage, "loc-b", None);
        assert_eq!(next("loc-b"), Some(90));
        b.say_next(&storage, "loc-b", Some(100));
        b.say_next(&storage, "loc-b", None);
        assert_eq!(next("loc-b"), Some(90));
        // It works: nothing waits for it.
        storage.report_ok("loc-b");
        b.say_next(&storage, "loc-b", Some(110));
        assert_eq!(next("loc-b"), None);
        b.say_next(&storage, "loc-a", Some(120));
        b.tell_stop();
        assert_eq!(next("loc-a"), None);
        b.say_next(&storage, "loc-a", Some(130));
        assert_eq!(next("loc-a"), None, "stopped");
    }

    /// A last run in the future (the clock was ahead then) doesn't stop the schedule until
    /// the clock gets there.
    #[test]
    fn a_last_run_in_the_future_leaves_a_backup_due() {
        let now = 1_765_000_000;
        let s = |last_at| Schedule {
            on: true,
            last_ok: last_at,
            last_at,
            ..Schedule::default()
        };
        assert!(!is_due(&s(now - 3600), now), "made an hour ago");
        assert!(is_due(&s(now - 24 * 3600), now), "a day ago");
        assert!(is_due(&s(now + 180 * 24 * 3600), now), "half a year ahead");
        let off = Schedule {
            last_ok: now + 3600,
            last_at: now + 3600,
            ..Schedule::default()
        };
        assert!(!is_due(&off, now), "off is off");
    }

    /// A backup that failed is tried again soon, not a whole period later, and the failure
    /// is said once, as is its end.
    #[test]
    fn a_failed_backup_is_tried_again_soon() {
        let now = 1_765_000_000;
        let mut s = Schedule {
            on: true,
            ..Schedule::default()
        };
        assert!(ended(&mut s, Ok("a.idnsite"), now - 25 * 3600).is_none());
        assert!(is_due(&s, now));
        let (level, text, f) = ended(&mut s, Err("the share is away"), now).unwrap();
        assert_eq!(level, "error");
        assert!(text.contains("the share is away"), "{text}");
        assert_eq!(f["last_ok"], now - 25 * 3600);
        assert_eq!((s.last_file.as_str(), s.tries), ("a.idnsite", 1));
        let first = idn_cloud::backup::retry_wait(1).as_secs();
        assert!(!is_due(&s, now + first - 1), "not at once");
        assert!(is_due(&s, now + first), "soon");
        // Failing again: not said again, and a longer wait.
        assert!(ended(&mut s, Err("the share is away"), now + first).is_none());
        assert!(!is_due(&s, now + 2 * first), "a longer wait");
        // Never longer than the period itself.
        s.tries = 1000;
        s.every_hours = 1;
        assert!(is_due(&s, now + first + 3600));
        // Made: its end said, and none due until the period has passed.
        let at = now + 7200;
        let (level, _, f) = ended(&mut s, Ok("b.idnsite"), at).unwrap();
        assert_eq!((level, &f["over"]), ("ok", &serde_json::json!(true)));
        assert_eq!((s.tries, s.last_error.as_str()), (0, ""));
        assert!(!is_due(&s, at + 3599) && is_due(&s, at + 3600));
    }

    /// Backups on with no passphrase: said before one is due, once; given, one is made soon.
    #[test]
    fn a_missing_passphrase_is_said_at_once() {
        let now = 1_765_000_000;
        let mut s = Schedule {
            on: true,
            last_ok: now - 60,
            last_at: now - 60,
            // (Said for another reason before.)
            tries: 3,
            last_error: "the disk is full".into(),
            ..Schedule::default()
        };
        assert!(!is_due(&s, now));
        let (level, _, f) = without_passphrase(&mut s, now).unwrap();
        assert_eq!(level, "error");
        assert_eq!(
            f,
            serde_json::json!({"error": NO_PASSPHRASE, "last_ok": now - 60})
        );
        assert!(without_passphrase(&mut s, now + 60).is_none());
        let first = idn_cloud::backup::retry_wait(1).as_secs();
        assert!(!is_due(&s, now + first), "none can be made");
        s.passphrase = Passphrase("a long passphrase".into());
        assert!(without_passphrase(&mut s, now + first).is_none());
        assert!(is_due(&s, now + first));
        let (level, _, _) = ended(&mut s, Ok("a.idnsite"), now + first).unwrap();
        assert_eq!(level, "ok");
        // Off: nothing to say.
        assert!(without_passphrase(&mut Schedule::default(), now).is_none());
    }

    /// A folder kept without a location is no folder in the one set later.
    #[test]
    fn a_folder_without_a_location_is_not_kept() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule-folder");
        let kept = |v: serde_json::Value| {
            idn_common::fsutil::write_private(&d.join(SCHEDULE_FILE), v.to_string().as_bytes())
                .unwrap();
            read(&d).folder
        };
        assert_eq!(
            kept(serde_json::json!({"on": true, "folder": "/mnt/x"})),
            ""
        );
        assert_eq!(
            kept(serde_json::json!({"location": "loc-1", "folder": "site"})),
            "site"
        );
    }

    /// A shared folder: only this site's own backups are pruned, from whichever host, never
    /// another site's, a hand-made download or anything else.
    #[test]
    fn pruning_takes_only_our_own_backups() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-prune");
        let site = "0123456789abcdef";
        let others = [
            "site-backup-a-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-0123456789abcdef-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-a-0123456789abcdef-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-0123456789abcdef-20261101-000000.idnsite",
            "site-backup-a-20261101-000000.idnsite",
            "site-backup-a-20261101.idnsite",
            "site-backup-a-0123456789abcdef-20261101-000000x.idnsite",
        ];
        for n in others {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        let own = |day: u32| {
            let host = ["a", "a-b", "b", "0123456789abcdef"][day as usize - 1];
            format!("{}2026110{day}-000000{SUFFIX}", own_prefix(host, site))
        };
        for day in 1..=4 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(d.join(own(day)), b"1").unwrap();
        }
        prune(&d, site, 2, "20261104-000000");
        for n in others {
            assert!(d.join(n).exists(), "{n} kept");
        }
        let mut ours: Vec<String> = files_in(&d)
            .into_iter()
            .map(|(n, _, _)| n)
            .filter(|n| own_made(n, site).is_some())
            .collect();
        ours.sort();
        let mut kept = vec![own(3), own(4)];
        kept.sort();
        assert_eq!(ours, kept);
    }

    /// Two backups within one second get two names (the second's with a counter), both
    /// ours, the second pruned last; the usual name is unchanged.
    #[test]
    fn two_backups_in_one_second_get_two_names() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-same-second");
        std::fs::create_dir_all(&*d).unwrap();
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let now = "20261212-101010";
        let stamp = format!("{own}{now}");
        let first = new_name(&d, site, &own, now);
        assert_eq!(first, format!("{stamp}{SUFFIX}"), "the usual name");
        std::fs::write(d.join(&first), b"1").unwrap();
        let second = new_name(&d, site, &own, now);
        assert_eq!(second, format!("{stamp}-2{SUFFIX}"));
        std::fs::write(d.join(&second), b"2").unwrap();
        assert_eq!(new_name(&d, site, &own, now), format!("{stamp}-3{SUFFIX}"));
        assert_eq!(own_made(&first, site), Some(("20261212-101010", 1)));
        assert_eq!(own_made(&second, site), Some(("20261212-101010", 2)));
        assert_eq!(
            own_made(&format!("{stamp}-{SUFFIX}"), site),
            None,
            "no counter after the dash"
        );
        // Made in the same second: the first goes first.
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        for n in [&first, &second] {
            let f = std::fs::File::options()
                .write(true)
                .open(d.join(n))
                .unwrap();
            f.set_modified(at).unwrap();
        }
        prune(&d, site, 1, now);
        assert!(!d.join(&first).exists() && d.join(&second).exists());
    }

    /// Local time went back: the new backup is still the last by name, so it is the one kept
    /// here and sent; a counter that was pruned isn't used again.
    #[test]
    fn a_backup_made_after_local_time_went_back_is_the_newest() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-time-back");
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let ahead = format!("{}20261101-015000-3{SUFFIX}", own_prefix("b", site));
        std::fs::write(d.join(&ahead), b"1").unwrap();
        let new = new_name(&d, site, &own, "20261101-011000");
        assert_eq!(new, format!("{own}20261101-015000-4{SUFFIX}"));
        std::fs::write(d.join(&new), b"2").unwrap();
        prune(&d, site, 1, "20261101-011000");
        assert!(d.join(&new).exists() && !d.join(&ahead).exists());
        assert_eq!(
            to_place(
                std::slice::from_ref(&new),
                std::slice::from_ref(&ahead),
                site,
                1,
                "20261101-011000"
            ),
            (vec![new.clone()], vec![ahead])
        );
        // Past that time: its own again.
        assert_eq!(
            new_name(&d, site, &own, "20261101-015001"),
            format!("{own}20261101-015001{SUFFIX}")
        );
    }

    /// A backup made while the clock was far ahead gives the later ones neither its time nor
    /// its place: they are named by their own, sent, and it is the first to go.
    #[test]
    fn a_backup_from_a_clock_far_ahead_is_the_first_to_go() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-far-ahead");
        std::fs::create_dir_all(&*d).unwrap();
        let site = "0123456789abcdef";
        let own = own_prefix("a", site);
        let ahead = format!("{own}20360101-000000{SUFFIX}");
        std::fs::write(d.join(&ahead), b"1").unwrap();
        let mut made = Vec::new();
        for now in ["20261230-235900", "20261231-235900"] {
            let new = new_name(&d, site, &own, now);
            assert_eq!(new, format!("{own}{now}{SUFFIX}"));
            std::fs::write(d.join(&new), b"2").unwrap();
            prune(&d, site, 2, now);
            assert!(d.join(&new).exists(), "the one just made stays");
            made.push(new);
        }
        assert!(!d.join(&ahead).exists(), "gone first");
        assert_eq!(
            to_place(
                &made,
                std::slice::from_ref(&ahead),
                site,
                2,
                "20261231-235900"
            ),
            (made.clone(), vec![ahead])
        );
        assert!(!far_ahead("20270101-015900", "20261231-235900"));
        assert!(far_ahead("20270102-020000", "20261231-235900"));
    }

    /// The passphrase is in no file as it is, not in the schedule's, not in a debug line;
    /// where this machine's key isn't, it is not there.
    #[test]
    fn the_passphrase_is_kept_sealed_and_stays_on_the_machine() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule-passphrase");
        std::fs::create_dir_all(&*d).unwrap();
        let s = Schedule {
            on: true,
            passphrase: Passphrase("a long passphrase".into()),
            ..Schedule::default()
        };
        store_passphrase(&d, &s.passphrase).unwrap();
        store(&d, &s).unwrap();
        assert_eq!(read(&d), s);
        assert!(!format!("{s:?}").contains("a long"), "{s:?}");
        for e in std::fs::read_dir(d.path()).unwrap().flatten() {
            let b = std::fs::read(e.path()).unwrap();
            let text = String::from_utf8_lossy(&b).into_owned();
            assert!(!text.contains("a long"), "{:?}", e.file_name());
        }
        assert!(crate::backup_skip().contains(&PASSPHRASE_FILE));
        assert!(crate::backup_skip().contains(&idn_cloud::sealed::KEY_FILE));
        // On another machine: the schedule, on, without it.
        std::fs::remove_file(d.join(idn_cloud::sealed::KEY_FILE)).unwrap();
        let there = read(&d);
        assert!(there.on && there.passphrase.is_empty());
    }

    /// What this machine can open wins over the backup's of the same id; one it can't gives
    /// way; the rest of both lists is kept.
    #[test]
    fn the_locations_here_go_into_the_staged_site() {
        use idn_storage::{Location, Locations, SITE_MANAGER, locations::FILE};
        let location = |id: &str, name: &str, key: &str| {
            Location::from_call(
                &serde_json::json!({"id": id, "name": name, "remote": {"kind": "s3",
                    "endpoint": "https://s3.lan", "access_key": "AKIDEXAMPLE1234",
                    "secret_key": key, "bucket": "idn"}}),
                SITE_MANAGER,
            )
            .unwrap()
        };
        let d = idn_common::testing::TempDir::new("idn-sm-staged-locations");
        let staged = d.join(idn_open_protocol::backup::STAGED);
        // Nothing staged: nothing made.
        keep_locations(d.path()).unwrap();
        assert!(!staged.exists());
        std::fs::create_dir_all(&staged).unwrap();
        // None here: the backup's list is left as it is.
        keep_locations(d.path()).unwrap();
        assert!(!staged.join(FILE).exists());
        // (The lost machine's, sealed with its own key.)
        let lost = idn_common::testing::TempDir::new("idn-sm-lost-locations");
        let theirs = Locations::load(lost.path());
        for (id, name) in [("loc-a", "Store"), ("loc-b", "Second"), ("loc-c", "Third")] {
            theirs.add(location(id, name, "old")).unwrap();
        }
        std::fs::copy(lost.join(FILE), staged.join(FILE)).unwrap();
        let ours = Locations::load(d.path());
        ours.add(location("loc-a", "Store", "new")).unwrap();
        ours.add(location("loc-new", "New", "new")).unwrap();
        ours.add(location("loc-c", "Old name", "new")).unwrap();
        // (One here that can't be opened any more.)
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(d.join(FILE)).unwrap()).unwrap();
        v["locations"][2]["sealed"] = "bm90IG91cnM=".into();
        std::fs::write(d.join(FILE), v.to_string()).unwrap();
        // (Twice: a start cut short does it again.)
        keep_locations(d.path()).unwrap();
        keep_locations(d.path()).unwrap();
        // The restart: the staged files over this folder's.
        std::fs::copy(staged.join(FILE), d.join(FILE)).unwrap();
        let now = Locations::load(d.path());
        assert_eq!(now.list().len(), 4);
        for (id, name) in [("loc-a", "Store"), ("loc-new", "New")] {
            assert_eq!(now.get(id).unwrap(), location(id, name, "new"));
        }
        assert!(now.listed("loc-b").is_some_and(|l| l.location.is_err()));
        assert!(now.listed("loc-c").is_some_and(|l| l.name == "Third"));
    }

    #[test]
    fn a_damaged_schedule_is_set_aside_not_saved_over() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule");
        std::fs::write(d.join(SCHEDULE_FILE), b"{\"on\": tru").unwrap();
        assert!(matches!(load(&d), Kept::Damaged(_)));
        assert!(!d.join(SCHEDULE_FILE).exists());
        let aside = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("backup-schedule.json.bad-")
            })
            .count();
        assert_eq!(aside, 1, "set aside as NAME.bad-SECS");
    }
}
