//! Scheduled site backups (idn-node.md §N.42): the site's backup (idn-site-manager.md §SM.8) made by itself
//! every few hours into a folder (by default `backups` in the Site Manager's folder; a
//! network share's mount is the point), the newest kept. The schedule and its passphrase
//! are kept in `backup-schedule.json`, readable by the Site Manager's account only.

use super::*;

/// The schedule's file.
pub(super) const SCHEDULE_FILE: &str = "backup-schedule.json";
/// The default folder (in the Site Manager's folder; left out of the backups themselves).
pub(super) const DEFAULT_FOLDER: &str = "backups";
/// A backup file's name starts and ends so (only those are pruned).
const PREFIX: &str = "site-backup-";
const SUFFIX: &str = ".idnsite";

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
        return Err(idn_common::err::invalid_input(format!(
            "{what}: the state is in Postgres (IDN_STORE): back up and restore the database \
             instead, then mark it restored (idn-store.md §ST.10.3)"
        )));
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

/// A service of this machine joined by its host ([`OWN_SERVICES`]); already noted: kept.
pub(crate) fn note_own_service(dir: &Path, fingerprint: &str) -> io::Result<()> {
    use idn_common::sync::LockOk as _;
    let _one = OWN_SERVICES_LOCK.lock_ok();
    let f = dir.join(OWN_SERVICES);
    let mut s = std::fs::read_to_string(&f).unwrap_or_default();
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
    idn_open_protocol::backup::stage_with(&files, dir, &crate::site_lists::devices_now(dir))?;
    idn_open_protocol::backup::stage_note(
        dir,
        &crate::tokens::restore_note(keep_api_keys, keep_login_tokens),
    )?;
    Ok(m)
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

/// The schedule as kept.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Schedule {
    #[serde(default)]
    pub on: bool,
    #[serde(default = "day")]
    pub every_hours: u32,
    #[serde(default = "week")]
    pub keep: u32,
    /// Empty: `backups` in the Site Manager's folder.
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub passphrase: String,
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
            folder: String::new(),
            passphrase: String::new(),
            last_ok: 0,
            tries: 0,
            last_at: 0,
            last_file: String::new(),
            last_error: String::new(),
        }
    }
}

/// The schedule saved, or the default (a damaged file set aside and said, not read as
/// "no backups" and saved over), after `log_name` when there is one.
fn load(dir: &Path, log_name: Option<&str>) -> Schedule {
    idn_common::fsutil::load_json(&dir.join(SCHEDULE_FILE))
        .unwrap_or_else(|e| {
            crate::link::server::log_as(log_name, &format!("backups: {e}"));
            None
        })
        .unwrap_or_default()
}

fn store(dir: &Path, s: &Schedule) -> io::Result<()> {
    let b = serde_json::to_vec_pretty(s).map_err(io::Error::other)?;
    idn_common::fsutil::write_private(&dir.join(SCHEDULE_FILE), &b)?;
    crate::files::changed(dir);
    Ok(())
}

/// The folder the backups go to.
fn folder_of(dir: &Path, s: &Schedule) -> PathBuf {
    if s.folder.trim().is_empty() {
        dir.join(DEFAULT_FOLDER)
    } else {
        PathBuf::from(s.folder.trim())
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

/// How this site's scheduled backups made on this host start: the host and the site's id,
/// so a shared folder's other Site Managers' backups are never taken for ours.
fn own_prefix(host: &str, site: &str) -> String {
    format!("{PREFIX}{host}-{site}-")
}

/// Whether `name` is one of ours by its whole name ([`own_counter`]).
#[cfg(test)]
fn is_own(name: &str, own: &str) -> bool {
    own_counter(name, own).is_some()
}

/// `name`'s place among our backups made within the same second, when it is one of ours
/// by its whole name: `own` ([`own_prefix`]), then `YYYYMMDD-HHMMSS`, then nothing (1) or
/// a counter (`-2`, `-3`, …: [`free_name`]), and the suffix; nothing else (a host `a`
/// never matches `a-b`'s).
fn own_counter(name: &str, own: &str) -> Option<u32> {
    let date = name.strip_prefix(own)?.strip_suffix(SUFFIX)?;
    let b = date.as_bytes();
    let digits = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
    if !(b.len() >= 15 && b[8] == b'-' && digits(&b[..8]) && digits(&b[9..15])) {
        return None;
    }
    match &b[15..] {
        [] => Some(1),
        [b'-', n @ ..] if digits(n) => date[16..].parse().ok(),
        _ => None,
    }
}

/// A new backup's file name in `folder` for `stamp` (our prefix and its time):
/// `STAMP.idnsite`, or when that is taken (a second backup within the same second, which
/// replaced the first) `STAMP-2.idnsite`, `STAMP-3.idnsite`, … (Backups are made one at
/// a time: nothing takes the name between this look and its rename.)
fn free_name(folder: &Path, stamp: &str) -> String {
    let mut name = format!("{stamp}{SUFFIX}");
    let mut n = 1u32;
    while folder.join(&name).exists() {
        n += 1;
        name = format!("{stamp}-{n}{SUFFIX}");
    }
    name
}

/// Removes the oldest of our backups in `folder` beyond `keep` (by when they were made,
/// then the counter of those of one second); no other file is touched.
fn prune(folder: &Path, own: &str, keep: usize) {
    let mut l: Vec<(u64, u32, String)> = files_in(folder)
        .into_iter()
        .filter_map(|(name, _, at)| Some((at, own_counter(&name, own)?, name)))
        .collect();
    l.sort();
    for (_, _, old) in l.iter().take(l.len().saturating_sub(keep)) {
        let _ = std::fs::remove_file(folder.join(old));
    }
}

/// Whether a scheduled backup is due at `now` (seconds since 1970): `every_hours` after the
/// last one made, and after one that failed not before a wait that grows with each
/// ([`idn_cloud::backup::retry_wait`]; never longer than `every_hours`). A time in the
/// future (noted while the clock was set ahead) counts as long ago: else none ran until
/// the clock caught up with it.
fn is_due(s: &Schedule, now: u64) -> bool {
    let every = u64::from(s.every_hours) * 3600;
    let passed = |at: u64, wait: u64| at > now || now - at >= wait;
    let wait = match s.tries {
        0 => 0,
        n => idn_cloud::backup::retry_wait(n).as_secs().min(every),
    };
    s.on && passed(s.last_ok, every) && passed(s.last_at, wait)
}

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

/// What keeps a Site Manager's scheduled backups in order.
#[derive(Default)]
pub(super) struct Backups {
    /// One backup made at a time (the schedule's and the API's wrote over each other).
    making: Mutex<()>,
    /// The schedule read, changed and written back by one at a time.
    schedule: Mutex<()>,
}

/// Looks whether a scheduled backup is due, once a minute, on a thread of its own (a backup
/// takes as long as its folder does), until `stop`.
pub(super) fn begin(state: &Arc<State>, stop: Arc<AtomicBool>) -> io::Result<()> {
    const STEP: Duration = Duration::from_secs(2);
    const LOOK: Duration = Duration::from_secs(60);
    let state = Arc::downgrade(state);
    std::thread::Builder::new()
        .name("idn-site-backups".into())
        .spawn(move || {
            let mut looked = std::time::Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(STEP);
                let Some(s) = state.upgrade() else { return };
                // (Not begun once the site is stopping: it holds the store for as long as
                // the folder takes.)
                if looked.elapsed() >= LOOK
                    && !stop.load(Ordering::Relaxed)
                    && !s.authority.closing()
                {
                    s.backup_tick();
                    looked = std::time::Instant::now();
                }
            }
        })
        .map(drop)
}

impl State {
    /// `backup_schedule {on?, every_hours?, keep?, folder?, passphrase?}` (admins): the
    /// fields given; a passphrase is needed (at least 8 characters) to turn it on.
    pub(super) fn backup_schedule(&self, v: &serde_json::Value) -> Result<(), String> {
        // (Checked, and its folder made, before the schedule is changed: a slow share holds
        // up nothing.)
        let mut s = load(&self.dir, self.log_name.as_deref());
        self.schedule_change(&mut s, v)?;
        let folder = folder_of(&self.dir, &s);
        if s.on {
            std::fs::create_dir_all(&folder)
                .map_err(|e| format!("folder {}: {e}", folder.display()))?;
        }
        let s = {
            let _one = self.backups.schedule.lock_ok();
            let mut s = load(&self.dir, self.log_name.as_deref());
            self.schedule_change(&mut s, v)?;
            store(&self.dir, &s).map_err(|e| e.to_string())?;
            s
        };
        self.log(&format!(
            "backups: {} every {} h, keeping {}, in {}",
            if s.on { "on" } else { "off" },
            s.every_hours,
            s.keep,
            folder_of(&self.dir, &s).display()
        ));
        Ok(())
    }

    /// The fields of `v` changed in `s`, checked ([`State::backup_schedule`]).
    fn schedule_change(&self, s: &mut Schedule, v: &serde_json::Value) -> Result<(), String> {
        if let Some(h) = v["every_hours"].as_u64() {
            if !(1..=168).contains(&h) {
                return Err("every_hours: 1 to 168".into());
            }
            s.every_hours = h as u32;
        }
        if let Some(k) = v["keep"].as_u64() {
            if !(1..=100).contains(&k) {
                return Err("keep: 1 to 100".into());
            }
            s.keep = k as u32;
        }
        if let Some(f) = v["folder"].as_str() {
            let f = f.trim();
            if !f.is_empty() && !Path::new(f).is_absolute() {
                return Err("folder: a full path (empty: the Site Manager's own)".into());
            }
            // Not inside the Site Manager's folder (but its own `backups`, the default): each
            // backup carried all the earlier ones, until too large to make.
            let inside = |p: &Path| {
                let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                canon(p).starts_with(canon(&self.dir))
            };
            if !f.is_empty() && inside(Path::new(f)) {
                return Err(
                    "folder: outside the Site Manager's folder (empty: its own backups folder)"
                        .into(),
                );
            }
            s.folder = f.to_owned();
        }
        if let Some(p) = v["passphrase"].as_str() {
            if p.chars().count() < idn_open_protocol::backup::MIN_PASSPHRASE {
                return Err(format!(
                    "passphrase: at least {} characters",
                    idn_open_protocol::backup::MIN_PASSPHRASE
                ));
            }
            s.passphrase = p.to_owned();
        }
        if let Some(on) = field_bool(v.to_string().as_bytes(), "on") {
            if on {
                only_on_redb(&self.dir, "scheduled backups").map_err(|e| e.to_string())?;
            }
            if on && s.passphrase.is_empty() {
                return Err("a passphrase first: the backups are encrypted with it".into());
            }
            s.on = on;
        }
        Ok(())
    }

    /// Makes a backup now into the schedule's folder (with its passphrase), the oldest
    /// beyond `keep` removed: the file's name.
    pub(super) fn backup_now(&self) -> Result<String, String> {
        let _one = self.backups.making.lock_ok();
        let s = load(&self.dir, self.log_name.as_deref());
        if s.passphrase.is_empty() {
            return Err("no passphrase set for the backups (backup_schedule)".into());
        }
        let folder = folder_of(&self.dir, &s);
        let made = (|| -> io::Result<String> {
            std::fs::create_dir_all(&folder)?;
            // A folder inside the Site Manager's own (saved before that was refused) left
            // out too, else each backup carries the earlier ones.
            let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            let inner = canon(&folder)
                .strip_prefix(canon(&self.dir))
                .ok()
                .and_then(|r| r.components().next())
                .map(|c| c.as_os_str().to_string_lossy().into_owned());
            let mut skip: Vec<&str> = BACKUP_SKIP.to_vec();
            if let Some(n) = inner.as_deref() {
                skip.push(n);
            }
            let b = make(&self.dir, &skip, &s.passphrase)?;
            let t = idn_open_protocol::localtime::now();
            let own = own_prefix(
                &idn_open_protocol::discovery::hostname().to_lowercase(),
                &self.authority.site_id(),
            );
            let stamp = format!(
                "{own}{:04}{:02}{:02}-{:02}{:02}{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            );
            // Two within one second wrote one name, the second over the first.
            let name = free_name(&folder, &stamp);
            let part = folder.join(format!("{name}.part"));
            idn_common::fsutil::write_private(&part, &b)?;
            std::fs::rename(&part, folder.join(&name))?;
            // The oldest beyond `keep` (ours only, by name: the folder may be shared).
            prune(&folder, &own, s.keep as usize);
            Ok(name)
        })()
        .map_err(|e| e.to_string());
        match &made {
            Ok(name) => self.log(&format!("backups: {name} made")),
            Err(e) => self.log(&format!("backups: failed: {e}")),
        }
        // The schedule as it is now (changed meanwhile, perhaps: turned off, another
        // folder): only what this backup says is written back.
        let said = {
            let _one = self.backups.schedule.lock_ok();
            let mut s = load(&self.dir, self.log_name.as_deref());
            let said = ended(
                &mut s,
                made.as_deref().map_err(String::as_str),
                idn_common::epoch::secs(),
            );
            if let Err(e) = store(&self.dir, &s) {
                self.log(&format!("backups: {SCHEDULE_FILE}: {e}"));
            }
            said
        };
        if let Some((level, text, fields)) = said {
            self.watch.events.emit(FAILED, level, &text, fields);
        }
        made
    }

    /// The folder the scheduled backups go to.
    pub(super) fn backups_folder(&self) -> PathBuf {
        folder_of(&self.dir, &load(&self.dir, self.log_name.as_deref()))
    }

    /// Once a minute ([`begin`]): a backup when one is due.
    fn backup_tick(&self) {
        // (On Postgres the application backs up its database: none made here.)
        if on_postgres(&self.dir) {
            return;
        }
        if is_due(
            &load(&self.dir, self.log_name.as_deref()),
            idn_common::epoch::secs(),
        ) {
            let _ = self.backup_now();
        }
    }

    /// The schedule for the status (never its passphrase) with the files there.
    pub(super) fn backups_state(&self) -> serde_json::Value {
        let s = load(&self.dir, self.log_name.as_deref());
        let folder = folder_of(&self.dir, &s);
        serde_json::json!({
            "on": s.on,
            "every_hours": s.every_hours,
            "keep": s.keep,
            "folder": folder.display().to_string(),
            "passphrase_set": !s.passphrase.is_empty(),
            "last_at": (s.last_at > 0).then_some(s.last_at),
            "last_file": s.last_file,
            "last_error": s.last_error,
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

    /// A shared folder: only this site's own backups on this host are pruned, never another
    /// host's, another site's, a hand-made download or anything else.
    #[test]
    fn pruning_takes_only_our_own_backups() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-prune");
        let own = own_prefix("a", "0123456789abcdef");
        let others = [
            "site-backup-a-fedcba9876543210-20261101-000000.idnsite",
            "site-backup-a-b-0123456789abcdef-20261101-000000.idnsite",
            "site-backup-b-0123456789abcdef-20261101-000000.idnsite",
            "site-backup-a-20261101-000000.idnsite",
            "site-backup-a-20261101.idnsite",
            "site-backup-a-0123456789abcdef-20261101-000000x.idnsite",
        ];
        for n in others {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        for day in 1..=4 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(d.join(format!("{own}2026110{day}-000000{SUFFIX}")), b"1").unwrap();
        }
        prune(&d, &own, 2);
        for n in others {
            assert!(d.join(n).exists(), "{n} kept");
        }
        let ours: Vec<String> = files_in(&d)
            .into_iter()
            .map(|(n, _, _)| n)
            .filter(|n| is_own(n, &own))
            .collect();
        assert_eq!(
            ours,
            vec![
                format!("{own}20261103-000000{SUFFIX}"),
                format!("{own}20261104-000000{SUFFIX}")
            ]
        );
    }

    /// Two backups within one second get two names (the second's with a counter), both
    /// ours, the second pruned last; the usual name is unchanged.
    #[test]
    fn two_backups_in_one_second_get_two_names() {
        let d = idn_common::testing::TempDir::new("idn-sm-backups-same-second");
        std::fs::create_dir_all(&*d).unwrap();
        let own = own_prefix("a", "0123456789abcdef");
        let stamp = format!("{own}20261212-101010");
        let first = free_name(&d, &stamp);
        assert_eq!(first, format!("{stamp}{SUFFIX}"), "the usual name");
        std::fs::write(d.join(&first), b"1").unwrap();
        let second = free_name(&d, &stamp);
        assert_eq!(second, format!("{stamp}-2{SUFFIX}"));
        std::fs::write(d.join(&second), b"2").unwrap();
        assert_eq!(free_name(&d, &stamp), format!("{stamp}-3{SUFFIX}"));
        assert_eq!(own_counter(&first, &own), Some(1));
        assert_eq!(own_counter(&second, &own), Some(2));
        assert!(
            !is_own(&format!("{stamp}-{SUFFIX}"), &own),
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
        prune(&d, &own, 1);
        assert!(!d.join(&first).exists() && d.join(&second).exists());
    }

    #[test]
    fn a_damaged_schedule_is_set_aside_not_saved_over() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule");
        std::fs::write(d.join(SCHEDULE_FILE), b"{\"on\": tru").unwrap();
        assert_eq!(load(&d, None), Schedule::default());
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
