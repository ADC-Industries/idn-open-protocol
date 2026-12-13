//! Delivering a carrying application's release to a machine (G10, idn-site-manager.md
//! §SM.9). IDN makes no releases of its own: the application that installed IDN on the
//! machine (its carrier) installs its own releases, which carry IDN. This is the machine's
//! side of the delivery, whoever installs: the package fetched in pieces and checked
//! against the signed manifest ([`fetch_package`]), kept for the next start ([`stage`]),
//! the carrier's install command run detached from the Node ([`command_from_template`],
//! [`spawn_detached`]), what was being installed recorded ([`begin_install`]) and how it
//! went decided at the Node's next start ([`finish_install`]), and the package installed
//! before kept for a rollback ([`previous`]).
//!
//! Files in the Node's state, `updates/`: `download/<product>/<version>/` (packages being
//! fetched, each offer's in its own folder); `staged.json` (installed at the next start);
//! `installing.json` (the carrier's command started: the version, the carrier's mark
//! before it, when; recorded `failed` once older than [`install_timeout`]); `result.json`
//! (how it went);
//! `kept/<version>/` (the package of the release installed, and of the one before it, with
//! its signed release); `carrier.log` (what the carrier's commands printed).

use crate::release;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::other(format!("update: {m}"))
}

/// A file the Node keeps in the updates folder: none when it isn't there; a damaged one
/// set aside (`NAME.bad-SECS-PID-N`), said in the log, and read as none.
fn load(path: &Path) -> Option<Value> {
    idn_common::fsutil::load_json(path).unwrap_or_else(|e| {
        crate::log::log(&format!("update: {e}"));
        None
    })
}

/// The updates folder in a Node's state.
pub fn dir(state: &Path) -> PathBuf {
    state.join("updates")
}

/// Where an update is, for the report and the panels (`<update state=… version=… error=…
/// progress=…/>`): `downloading`, `staged` (at the next start), `installing` (the carrier's
/// install started), `done`, `rolled_back`, `failed`, or none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// `downloading`, `staged`, `installing`, `done`, `rolled_back`, `failed`.
    pub state: String,
    /// The release's version.
    pub version: String,
    /// Why it failed.
    pub error: String,
    /// Downloaded, percent.
    pub progress: u8,
}

/// How long a carrier's install may stay `installing` before it is recorded `failed`:
/// `IDN_UPDATE_INSTALL_TIMEOUT_S` (seconds, at least 60), else an hour; a value that isn't
/// one is logged and the default kept.
pub fn install_timeout() -> Duration {
    const DEFAULT: u64 = 3600;
    let secs = match idn_common::switches::value("IDN_UPDATE_INSTALL_TIMEOUT_S") {
        None => DEFAULT,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if n >= 60 => n,
            _ => {
                crate::log::log(&format!(
                    "IDN_UPDATE_INSTALL_TIMEOUT_S={v:?}: not a number of seconds (at least 60); {DEFAULT} used"
                ));
                DEFAULT
            }
        },
    };
    Duration::from_secs(secs)
}

/// An install recorded longer ago than [`install_timeout`] (by `installing.json`'s `at`):
/// recorded `failed` and its record cleared ([`install_failed`]); whether it was.
pub fn expire_install(state: &Path) -> bool {
    let Some(p) = load(&dir(state).join("installing.json")) else {
        return false;
    };
    let at = p["at"].as_u64().unwrap_or(0);
    let limit = install_timeout();
    if idn_common::epoch::secs().saturating_sub(at) < limit.as_secs() {
        return false;
    }
    let version = p["version"].as_str().unwrap_or("").to_owned();
    let why = format!(
        "the carrier's install didn't finish within {} s (see updates/carrier.log)",
        limit.as_secs()
    );
    crate::log::log(&format!("update {version}: {why}"));
    let _ = install_failed(state, &version, &why);
    true
}

/// The state as the files say it (between restarts). An install older than
/// [`install_timeout`] is recorded `failed` first ([`expire_install`]).
pub fn from_files(state: &Path) -> Option<Progress> {
    let d = dir(state);
    let read = |n: &str| load(&d.join(n));
    expire_install(state);
    if let Some(p) = read("installing.json") {
        return Some(Progress {
            state: "installing".into(),
            version: p["version"].as_str().unwrap_or("").into(),
            progress: 100,
            ..Default::default()
        });
    }
    if let Some(s) = read("staged.json") {
        return Some(Progress {
            state: "staged".into(),
            version: s["version"].as_str().unwrap_or("").into(),
            ..Default::default()
        });
    }
    let r = read("result.json")?;
    Some(Progress {
        state: r["state"].as_str().unwrap_or("").into(),
        version: r["version"].as_str().unwrap_or("").into(),
        error: r["error"].as_str().unwrap_or("").into(),
        progress: 100,
    })
}

/// Keeps `package` (of the signed release `proof`: `{"manifest", "signature"}`, base64) to
/// install at the next start.
pub fn stage(state: &Path, version: &str, package: &Path, proof: &Value) -> io::Result<()> {
    let d = dir(state);
    let _ = std::fs::remove_file(d.join("result.json"));
    idn_common::fsutil::write(
        d.join("staged.json"),
        json!({"version": version, "package": package, "proof": proof}).to_string(),
    )
}

/// What [`take_staged`] gives: the version, the package and its signed release.
#[derive(Debug, Clone, PartialEq)]
pub struct Staged {
    /// The release's version.
    pub version: String,
    /// The package, as fetched and checked.
    pub package: PathBuf,
    /// The signed release (`{"manifest", "signature"}`, base64).
    pub proof: Value,
}

/// The update staged for this start, taken (its file removed).
pub fn take_staged(state: &Path) -> Option<Staged> {
    let path = dir(state).join("staged.json");
    let s = load(&path)?;
    let _ = std::fs::remove_file(&path);
    Some(Staged {
        version: s["version"].as_str()?.to_owned(),
        package: PathBuf::from(s["package"].as_str()?),
        proof: s["proof"].clone(),
    })
}

/// The manifest of a signed release as an offer carries it (`proof`), checked against
/// `keys`.
pub fn verify_proof(proof: &Value, keys: &[[u8; 32]]) -> io::Result<release::Manifest> {
    let b64 = |k: &str| {
        idn_common::text::unbase64_r(proof[k].as_str().unwrap_or(""))
            .map_err(|_| bad(format!("{k}: not base64")))
    };
    release::verify(&b64("manifest")?, &b64("signature")?, keys)
}

// ---- The carrier's install command.

/// The words of an install command template: split on spaces, a part in double quotes
/// kept whole (`"C:\Program Files\App\setup.exe" /S /pkg={package}`); no shell, so nothing
/// else is special. Refused: no program, or a quote left open.
pub fn split_template(template: &str) -> io::Result<Vec<String>> {
    let (mut words, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in template.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    words.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if quoted {
        return Err(idn_common::err::invalid_input(
            "the command: a quote isn't closed",
        ));
    }
    if any {
        words.push(cur);
    }
    if words.first().is_none_or(|w| w.is_empty()) {
        return Err(idn_common::err::invalid_input("the command: no program"));
    }
    if !words.iter().any(|w| w.contains("{package}")) {
        return Err(idn_common::err::invalid_input(
            "the command: it names no {package} (the release's package for this system)",
        ));
    }
    Ok(words)
}

/// The program and its arguments for an install: the template's words
/// ([`split_template`]), `{package}` in each put as the package's path and `{version}` as
/// the release's version (each word stays one argument, whatever the path holds).
pub fn command_from_template(
    template: &str,
    package: &Path,
    version: &str,
) -> io::Result<(String, Vec<String>)> {
    let pkg = package.to_string_lossy();
    let mut words = split_template(template)?
        .into_iter()
        .map(|w| w.replace("{package}", &pkg).replace("{version}", version));
    let program = words.next().unwrap_or_default();
    Ok((program, words.collect()))
}

/// Starts `program` with `args` detached from the Node: its own session (Unix) or process
/// group, no console (Windows), its output appended to `updates/carrier.log` in `state`,
/// so the install it does may stop the Node's service without ending itself. On Linux a
/// Node running as root as the system's service, with systemd the system's manager, starts
/// it in a unit of its own (`systemd-run`, a unit name of its own for each install):
/// stopping the service ends its whole control group. Without systemd (a container) the
/// command is started itself. (An unprivileged Node's command is in the service's group: the
/// carrier's command hands the install to something outside it, see idn-node.md §N.12.)
/// The child started (`systemd-run` in the unit's case, which ends when the unit ends,
/// with its exit status: [`in_unit`]), for the caller to wait on.
pub fn spawn_detached(
    state: &Path,
    program: &str,
    args: &[String],
    service: bool,
) -> io::Result<std::process::Child> {
    static UNITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = dir(state);
    std::fs::create_dir_all(&d)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(d.join("carrier.log"))?;
    #[cfg(target_os = "linux")]
    // SAFETY: no arguments.
    let as_root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(target_os = "linux"))]
    let as_root = false;
    // systemd running as the system's manager (its own test: the folder it makes at
    // boot): not in a container or on a system without it, where the command runs itself.
    let systemd = std::path::Path::new("/run/systemd/system").is_dir();
    let unit = cfg!(target_os = "linux") && service && as_root && systemd;
    let mut c = if unit {
        in_unit(
            &format!(
                "idn-carrier-update-{}-{}-{}",
                std::process::id(),
                idn_common::epoch::secs(),
                UNITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            program,
            args,
        )
    } else {
        let mut c = Command::new(program);
        c.args(args);
        c
    };
    c.stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own session: not the Node's to end.
        // SAFETY: the child runs only setsid, which is async-signal-safe.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let started = if unit { "systemd-run" } else { program };
    c.spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("starting {started}: {e}")))
}

/// `program` with `args` run as the service unit `name`, through a `systemd-run` that
/// waits for it (`--wait`: its exit status the unit's) and hands it its own output
/// (`--pipe`: `carrier.log`), itself in the scope `name` (`--scope`: out of the Node's
/// control group, so stopping the service, as an install may, doesn't end the wait and
/// read as the install failing). Without them `systemd-run` ended once the unit started:
/// a failing install was never noticed, and its output went to the journal (bug run
/// 2026-12).
fn in_unit(name: &str, program: &str, args: &[String]) -> Command {
    let mut c = Command::new("systemd-run");
    c.args(["--scope", "--quiet", "--collect"])
        .arg(format!("--unit={name}"))
        .arg("systemd-run")
        .args(["--wait", "--pipe", "--collect"])
        .arg(format!("--unit={name}"))
        .arg(program)
        .args(args);
    c
}

// ---- What is being installed, and how it went.

/// Records that the install of `version` (from `package`, of the signed release `proof`)
/// started: `mark` is what the carrier says of itself now (its version, and IDN's), so the
/// next start can tell whether the install changed it ([`finish_install`]). `rollback`:
/// a way back to an earlier release (said as `rolled_back` when it goes in). The package
/// is kept first (`kept/<version>/`, [`previous`]); the path to install from is returned.
pub fn begin_install(
    state: &Path,
    version: &str,
    package: &Path,
    proof: &Value,
    mark: &str,
    rollback: bool,
) -> io::Result<PathBuf> {
    let d = dir(state);
    std::fs::create_dir_all(&d)?;
    let kept = keep(state, version, package, proof)?;
    for f in ["staged.json", "result.json"] {
        let _ = std::fs::remove_file(d.join(f));
    }
    idn_common::fsutil::write(
        d.join("installing.json"),
        json!({
            "version": version, "package": kept, "from": mark, "rollback": rollback,
            "at": idn_common::epoch::secs(),
        })
        .to_string(),
    )?;
    Ok(kept)
}

/// An install that couldn't start (or failed, or ran out of time): its record removed,
/// its package dropped unless it is one installed before (a rollback's), the reason kept
/// as the result.
pub fn install_failed(state: &Path, version: &str, why: &str) -> io::Result<()> {
    let _ = std::fs::remove_file(dir(state).join("installing.json"));
    drop_uninstalled(state, version, false);
    write_result(&dir(state), version, "failed", why)
}

/// `kept/<version>` removed unless it was installed (`installed_at` set: the installed
/// release's or the one before it) or `keep` says so.
fn drop_uninstalled(state: &Path, version: &str, keep: bool) {
    if keep || !release::safe_version(version) {
        return;
    }
    let k = kept_dir(state).join(version);
    if load(&k.join("release.json")).is_some_and(|v| v["installed_at"].is_null()) {
        let _ = std::fs::remove_dir_all(&k);
    }
}

/// An install started at `at` (seconds, `installing.json`'s) of `version` ended with the
/// carrier's command failing (`code`): recorded `failed`, if that install is still the one
/// recorded. Whether it was.
pub fn command_failed(state: &Path, version: &str, at: u64, code: Option<i32>) -> bool {
    let Some(p) = load(&dir(state).join("installing.json")) else {
        return false;
    };
    if p["version"].as_str() != Some(version) || p["at"].as_u64() != Some(at) {
        return false;
    }
    let why = match code {
        Some(c) => format!("the carrier's install command exited with {c} (see updates/carrier.log)"),
        None => "the carrier's install command was ended by a signal (see updates/carrier.log)".into(),
    };
    install_failed(state, version, &why).is_ok()
}

/// When the install recorded now started (`installing.json`'s `at`, seconds).
pub fn installing_since(state: &Path) -> Option<u64> {
    load(&dir(state).join("installing.json"))?["at"].as_u64()
}

/// The version installed now, as the kept releases say (the one installed last); `None`
/// when none was installed through IDN.
pub fn installed_version(state: &Path) -> Option<String> {
    let mut all = installed(state);
    all.sort_by_key(|(_, at, _)| std::cmp::Reverse(*at));
    all.into_iter().next().map(|(v, _, _)| v)
}

// ---- One update at a time.

static BUSY: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The Node at a state folder fetching, handing over or rolling back an update: held
/// while it does, released when dropped. One per state folder, whichever path (the trust
/// connection's, the link's) asked; another Node in the same process isn't held up.
#[derive(Debug)]
pub struct Busy(PathBuf);

impl Drop for Busy {
    fn drop(&mut self) {
        use idn_common::sync::LockOk as _;
        BUSY.lock_ok().remove(&self.0);
    }
}

/// Takes the Node at `state` for one update: refused while another is fetched or handed
/// over in this process, or the files say one is installing ([`from_files`]).
pub fn take_busy(state: &Path) -> io::Result<Busy> {
    use idn_common::sync::LockOk as _;
    let mut b = BUSY.lock_ok();
    if b.contains(state) {
        return Err(bad("one is downloading or being handed over already"));
    }
    if from_files(state).is_some_and(|p| p.state == "downloading" || p.state == "installing") {
        return Err(bad("the carrier is installing one: wait until it is done"));
    }
    b.insert(state.to_owned());
    Ok(Busy(state.to_owned()))
}

/// At the Node's start (and when its carrier registers again): an install recorded by
/// [`begin_install`] is decided. `mark` is what the carrier says of itself now: changed
/// since the install started, it went in (`done`, or `rolled_back` for a way back; the
/// package kept as the one installed); the same, it didn't (`failed`, the kept package
/// dropped). `None` with no install recorded.
pub fn finish_install(state: &Path, mark: &str) -> Option<Progress> {
    let d = dir(state);
    let p = load(&d.join("installing.json"))?;
    let _ = std::fs::remove_file(d.join("installing.json"));
    let version = p["version"].as_str().unwrap_or("").to_owned();
    let (st, error) = if p["from"].as_str() != Some(mark) {
        set_installed(state, &version);
        let st = if p["rollback"].as_bool() == Some(true) {
            "rolled_back"
        } else {
            "done"
        };
        (st, String::new())
    } else {
        // (A rollback's package is the earlier install's, and a package installed before
        // (the same version offered again) the installed one's: kept.)
        drop_uninstalled(state, &version, p["rollback"].as_bool() == Some(true));
        (
            "failed",
            "the carrier's install ran but the application's version didn't change (see updates/carrier.log)".to_owned(),
        )
    };
    let _ = write_result(&d, &version, st, &error);
    Some(Progress {
        state: st.into(),
        version,
        error,
        progress: 100,
    })
}

/// An install that went in at once (a program hosting the Node installed it in its own
/// process): its record removed, the package kept as the one installed, `done` (or
/// `rolled_back`).
pub fn install_done(state: &Path, version: &str, rollback: bool) -> io::Result<()> {
    let _ = std::fs::remove_file(dir(state).join("installing.json"));
    set_installed(state, version);
    write_result(
        &dir(state),
        version,
        if rollback { "rolled_back" } else { "done" },
        "",
    )
}

/// Writes `result.json` in the updates folder `d` (how it went).
pub fn write_result(d: &Path, version: &str, state: &str, error: &str) -> io::Result<()> {
    std::fs::create_dir_all(d)?;
    idn_common::fsutil::write(
        d.join("result.json"),
        json!({"version": version, "state": state, "error": error, "at": idn_common::epoch::secs()})
            .to_string(),
    )
}

// ---- The packages kept for a way back.

fn kept_dir(state: &Path) -> PathBuf {
    dir(state).join("kept")
}

/// Keeps `package` as `kept/<version>/<its name>` with its signed release; the path kept.
fn keep(state: &Path, version: &str, package: &Path, proof: &Value) -> io::Result<PathBuf> {
    if !release::safe_version(version) {
        return Err(bad(format!("{version:?} can't be a folder's name")));
    }
    let to_dir = kept_dir(state).join(version);
    let name = package
        .file_name()
        .ok_or_else(|| bad("the package has no file name"))?;
    // Never the record's own name: the record was written over the package, and the
    // install handed the record (bug run 2026-12).
    let name = if name
        .to_str()
        .is_some_and(|n| n.eq_ignore_ascii_case("release.json"))
    {
        std::ffi::OsStr::new("package")
    } else {
        name
    };
    let to = to_dir.join(name);
    let was = load(&to_dir.join("release.json")).unwrap_or_default();
    if package != to {
        let _ = std::fs::remove_dir_all(&to_dir);
        std::fs::create_dir_all(&to_dir)?;
        if std::fs::rename(package, &to).is_err() {
            std::fs::copy(package, &to)?;
        }
    }
    idn_common::fsutil::write(
        to_dir.join("release.json"),
        json!({"version": version, "proof": proof, "package": name.to_string_lossy(),
               "installed_at": was["installed_at"]})
        .to_string(),
    )?;
    Ok(to)
}

/// Marks `version` the one installed now, and keeps only it and the one installed before.
fn set_installed(state: &Path, version: &str) {
    let k = kept_dir(state);
    let f = k.join(version).join("release.json");
    if let Some(mut v) = load(&f) {
        v["installed_at"] = json!(idn_common::epoch::now().as_millis() as u64);
        let _ = idn_common::fsutil::write(&f, v.to_string());
    }
    let mut all = installed(state);
    all.sort_by_key(|(_, at, _)| std::cmp::Reverse(*at));
    for (v, _, _) in all.iter().skip(2) {
        let _ = std::fs::remove_dir_all(k.join(v));
    }
    // Kept but never installed (an install that failed and wasn't decided): gone.
    for e in std::fs::read_dir(&k).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if !all.iter().take(2).any(|(v, _, _)| *v == n) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The kept releases that were installed: version, when, and its record.
fn installed(state: &Path) -> Vec<(String, u64, Value)> {
    std::fs::read_dir(kept_dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let v = load(&e.path().join("release.json"))?;
            let at = v["installed_at"].as_u64()?;
            Some((e.file_name().to_string_lossy().into_owned(), at, v))
        })
        .collect()
}

/// The release installed before the current one, for a rollback: its package (kept), and
/// its signed release. `None`: no earlier one kept.
pub fn previous(state: &Path) -> Option<Staged> {
    let mut all = installed(state);
    all.sort_by_key(|(_, at, _)| std::cmp::Reverse(*at));
    let (version, _, v) = all.into_iter().nth(1)?;
    let package = kept_dir(state)
        .join(&version)
        .join(v["package"].as_str()?);
    package.is_file().then(|| Staged {
        version,
        package,
        proof: v["proof"].clone(),
    })
}

/// How [`fetch_package`] fetches a package: the pieces asked for, the tries for each, the
/// pauses between tries, and how often it says how far it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOptions {
    /// Bytes asked for in each piece (at least 1; the server may send fewer, never more).
    pub piece: usize,
    /// Tries for each piece before the download fails (at least 1).
    pub tries: u32,
    /// The pause after a piece's first failed try; each pause after it twice as long, up
    /// to `max_pause`, each up to a quarter shorter at random (machines that failed
    /// together, their Site Manager restarting, don't all ask again at once).
    pub pause: Duration,
    /// The longest pause between tries.
    pub max_pause: Duration,
    /// Percent between progress reports: the next is said once the download is this much
    /// further than the last one said (0: after every piece). 100 is always said, once.
    pub progress_step: u8,
}

impl Default for FetchOptions {
    /// 1 MiB pieces (any Site Manager's limit takes them), 4 tries each, pauses from 2 s
    /// up to 8 s, progress every 5 %.
    fn default() -> FetchOptions {
        FetchOptions {
            piece: 1 << 20,
            tries: 4,
            pause: Duration::from_secs(2),
            max_pause: Duration::from_secs(8),
            progress_step: 5,
        }
    }
}

/// Where `product`'s `version` package is fetched: `updates/download/<product>/<version>/`
/// (each offer its own folder: one can't write over another's file). Refused for a name
/// that can't be a folder's.
pub fn download_dir(state: &Path, product: &str, version: &str) -> io::Result<PathBuf> {
    if !release::valid_product(product) || !release::safe_version(version) {
        return Err(bad(format!("{product:?} {version:?} can't be a folder's name")));
    }
    Ok(dir(state).join("download").join(product).join(version))
}

/// Fetches the package `p` (this system's, from the signed manifest of `product`'s
/// `version`) in pieces into the updates folder ([`download_dir`], under its own file
/// name), checks it, and gives its path. `fetch(offset, len)` gets up to `len` bytes of the package from `offset` (the Site
/// Manager's panel, a link's request: the product's own way); `on_progress` is told the
/// percent done as `opts` says.
///
/// The rules: each piece is tried up to `opts.tries` times (an error or an empty piece is
/// a failed try; the pauses as [`FetchOptions`] says), then the download fails with the
/// last error, its kind kept. A piece longer than asked fails it at once (the server
/// isn't sending this package). The pieces go to `NAME.part`, synced to the disk, then
/// checked against the manifest (size and SHA-256, as read back from the disk) and only
/// then renamed to `NAME`: a download that failed or doesn't match leaves no file behind
/// that looks like a package.
pub fn fetch_package(
    state: &Path,
    product: &str,
    version: &str,
    p: &release::Package,
    opts: &FetchOptions,
    mut fetch: impl FnMut(u64, usize) -> io::Result<Vec<u8>>,
    mut on_progress: impl FnMut(u8),
) -> io::Result<PathBuf> {
    let d = download_dir(state, product, version)?;
    std::fs::create_dir_all(&d)?;
    let path = d.join(package_file_name(p));
    let mut part_name = path.file_name().unwrap_or_default().to_os_string();
    part_name.push(".part");
    let part = path.with_file_name(part_name);
    let done = download(&part, p, opts, &mut fetch, &mut on_progress)
        .and_then(|()| release::check_package(&part, p))
        .and_then(|()| std::fs::rename(&part, &path));
    if let Err(e) = done {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    Ok(path)
}

/// The package's file name as its manifest gives it, its last part only (never a folder);
/// `package` when it gives none.
fn package_file_name(p: &release::Package) -> String {
    Path::new(&p.name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && !n.ends_with(".part"))
        .unwrap_or_else(|| "package".into())
}

/// [`fetch_package`]'s pieces, written to `part`.
fn download(
    part: &Path,
    p: &release::Package,
    opts: &FetchOptions,
    fetch: &mut impl FnMut(u64, usize) -> io::Result<Vec<u8>>,
    on_progress: &mut impl FnMut(u8),
) -> io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(part)?;
    let mut pause = idn_common::backoff::Backoff::new(opts.pause, opts.max_pause).jitter(0.25);
    let (mut got, mut said) = (0u64, 0u8);
    while got < p.size {
        let want = (p.size - got).min(opts.piece.max(1) as u64) as usize;
        let piece = fetch_piece(fetch, got, want, opts.tries, &mut pause)?;
        if piece.len() > want {
            return Err(idn_common::err::invalid_data(format!(
                "update: the piece at byte {got} is {} bytes, {want} asked for",
                piece.len()
            )));
        }
        f.write_all(&piece)?;
        got += piece.len() as u64;
        let pc = (got * 100 / p.size) as u8;
        if opts.progress_step == 0
            || pc >= said.saturating_add(opts.progress_step)
            || (pc == 100 && said < 100)
        {
            said = pc;
            on_progress(pc);
        }
    }
    f.sync_all()?;
    // (An empty package: nothing fetched, all of it there.)
    if said < 100 {
        on_progress(100);
    }
    Ok(())
}

/// One piece, tried up to `tries` times with `pause`'s waits between: the last try's error
/// when none gave it.
fn fetch_piece(
    fetch: &mut impl FnMut(u64, usize) -> io::Result<Vec<u8>>,
    offset: u64,
    len: usize,
    tries: u32,
    pause: &mut idn_common::backoff::Backoff,
) -> io::Result<Vec<u8>> {
    let tries = tries.max(1);
    pause.reset();
    let mut last = idn_common::err::other("no try");
    for n in 1..=tries {
        match fetch(offset, len) {
            Ok(b) if !b.is_empty() => return Ok(b),
            Ok(_) => last = idn_common::err::other("an empty piece"),
            Err(e) => last = e,
        }
        if n < tries {
            std::thread::sleep(pause.next());
        }
    }
    Err(io::Error::new(
        last.kind(),
        format!("update: the piece at byte {offset}, {tries} tries: {last}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    /// An install in a unit of its own is waited for, its exit status and output its own,
    /// the wait out of the Node's control group (bug run 2026-12).
    #[test]
    fn an_install_in_a_unit_is_waited_for_with_its_output() {
        let c = in_unit("idn-carrier-update-1-2-3", "/opt/app/install", &["a b".into()]);
        assert_eq!(c.get_program(), "systemd-run");
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--scope",
                "--quiet",
                "--collect",
                "--unit=idn-carrier-update-1-2-3",
                "systemd-run",
                "--wait",
                "--pipe",
                "--collect",
                "--unit=idn-carrier-update-1-2-3",
                "/opt/app/install",
                "a b",
            ]
        );
    }

    #[test]
    fn where_an_update_is_and_how_an_install_went() {
        let state = TempDir::new("update");
        let d = dir(&state);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(from_files(&state), None);
        // Staged for the next start, then taken.
        let pkg = state.join("pkg.tar.gz");
        std::fs::write(&pkg, b"one").unwrap();
        stage(&state, "1.0.0", &pkg, &json!({"manifest": "m1"})).unwrap();
        assert_eq!(from_files(&state).unwrap().state, "staged");
        let s = take_staged(&state).unwrap();
        assert_eq!((s.version.as_str(), s.package.as_path()), ("1.0.0", pkg.as_path()));
        assert_eq!(take_staged(&state), None);
        // Installing: the package kept; the carrier changed by the next start, done.
        let at = begin_install(&state, "1.0.0", &pkg, &s.proof, "app 0.9", false).unwrap();
        assert!(at.is_file() && at.starts_with(d.join("kept").join("1.0.0")));
        assert_eq!(from_files(&state).unwrap().state, "installing");
        let p = finish_install(&state, "app 1.0").unwrap();
        assert_eq!((p.state.as_str(), p.version.as_str()), ("done", "1.0.0"));
        assert_eq!(from_files(&state).unwrap().state, "done");
        assert_eq!(finish_install(&state, "app 1.0"), None, "decided once");
        assert_eq!(previous(&state), None, "nothing before it");
        // A second release: the first is then the way back.
        std::thread::sleep(Duration::from_millis(5));
        let pkg2 = state.join("pkg2.tar.gz");
        std::fs::write(&pkg2, b"two").unwrap();
        begin_install(&state, "2.0.0", &pkg2, &json!({"manifest": "m2"}), "app 1.0", false)
            .unwrap();
        assert_eq!(finish_install(&state, "app 2.0").unwrap().state, "done");
        let back = previous(&state).unwrap();
        assert_eq!(back.version, "1.0.0");
        assert_eq!(std::fs::read(&back.package).unwrap(), b"one");
        assert_eq!(back.proof["manifest"], "m1");
        // A third that doesn't change the carrier: failed, its package dropped, the way
        // back unchanged.
        std::thread::sleep(Duration::from_millis(5));
        let pkg3 = state.join("pkg3.tar.gz");
        std::fs::write(&pkg3, b"three").unwrap();
        begin_install(&state, "3.0.0", &pkg3, &Value::Null, "app 2.0", false).unwrap();
        let p = finish_install(&state, "app 2.0").unwrap();
        assert_eq!(p.state, "failed");
        assert!(p.error.contains("didn't change"), "{}", p.error);
        assert!(!d.join("kept").join("3.0.0").exists());
        assert_eq!(previous(&state).unwrap().version, "1.0.0");
        // The rollback: the earlier package installed again, said as rolled back; the
        // two then swap.
        std::thread::sleep(Duration::from_millis(5));
        begin_install(&state, &back.version, &back.package, &back.proof, "app 2.0", true)
            .unwrap();
        assert_eq!(finish_install(&state, "app 1.0").unwrap().state, "rolled_back");
        assert_eq!(previous(&state).unwrap().version, "2.0.0");
        // Couldn't start: failed with why.
        install_failed(&state, "4.0.0", "no such program").unwrap();
        let p = from_files(&state).unwrap();
        assert_eq!((p.state.as_str(), p.error.as_str()), ("failed", "no such program"));
    }

    /// A package named as the kept record (`release.json`) is kept under another name:
    /// the install gets the package, not the record written over it.
    #[test]
    fn a_package_named_as_the_record_is_kept_apart_from_it() {
        let state = TempDir::new("update-record-name");
        let pkg = state.join("release.json");
        std::fs::write(&pkg, b"the package").unwrap();
        let at = begin_install(&state, "1.0.0", &pkg, &Value::Null, "app 0.9", false).unwrap();
        assert_eq!(std::fs::read(&at).unwrap(), b"the package");
        let record = at.with_file_name("release.json");
        assert_ne!(at, record);
        assert_eq!(load(&record).unwrap()["version"], "1.0.0");
    }

    /// The installed version offered again and not going in: its kept package (the one
    /// installed) stays, and a rollback still has its way back.
    #[test]
    fn a_failed_reinstall_keeps_the_installed_package() {
        let state = TempDir::new("update-reinstall");
        let d = dir(&state);
        let pkg = state.join("pkg.tar.gz");
        std::fs::write(&pkg, b"one").unwrap();
        begin_install(&state, "1.0.0", &pkg, &json!({"manifest": "m1"}), "app 0.9", false)
            .unwrap();
        assert_eq!(finish_install(&state, "app 1.0").unwrap().state, "done");
        assert_eq!(installed_version(&state).as_deref(), Some("1.0.0"));
        let kept = d.join("kept").join("1.0.0");
        let again = kept.join("pkg.tar.gz");
        begin_install(&state, "1.0.0", &again, &json!({"manifest": "m1"}), "app 1.0", false)
            .unwrap();
        assert_eq!(finish_install(&state, "app 1.0").unwrap().state, "failed");
        assert!(again.is_file(), "the installed release's package kept");
        // Failed to start, the same.
        begin_install(&state, "1.0.0", &again, &json!({"manifest": "m1"}), "app 1.0", false)
            .unwrap();
        install_failed(&state, "1.0.0", "no such program").unwrap();
        assert!(again.is_file());
    }

    /// An install that stays `installing` past the limit is recorded failed; a command
    /// that exits non-zero fails the install it started, not a later one.
    #[test]
    fn an_install_times_out_or_fails_with_its_command() {
        let state = TempDir::new("update-timeout");
        let d = dir(&state);
        let pkg = state.join("pkg.tar.gz");
        std::fs::write(&pkg, b"one").unwrap();
        begin_install(&state, "2.0.0", &pkg, &Value::Null, "app 1.0", false).unwrap();
        assert!(!expire_install(&state), "not yet");
        // Started two hours ago (the default limit is an hour).
        let f = d.join("installing.json");
        let mut v: Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
        v["at"] = json!(idn_common::epoch::secs() - 7200);
        std::fs::write(&f, v.to_string()).unwrap();
        let p = from_files(&state).unwrap();
        assert_eq!(p.state, "failed");
        assert!(p.error.contains("didn't finish"), "{}", p.error);
        assert!(!f.exists() && !d.join("kept").join("2.0.0").exists());
        // The command's exit: only the install it started.
        let pkg = state.join("pkg3.tar.gz");
        std::fs::write(&pkg, b"three").unwrap();
        begin_install(&state, "3.0.0", &pkg, &Value::Null, "app 1.0", false).unwrap();
        let at = installing_since(&state).unwrap();
        assert!(!command_failed(&state, "3.0.0", at + 1, Some(1)));
        assert!(!command_failed(&state, "2.0.0", at, Some(1)));
        assert_eq!(from_files(&state).unwrap().state, "installing");
        assert!(command_failed(&state, "3.0.0", at, Some(2)));
        let p = from_files(&state).unwrap();
        assert!(p.state == "failed" && p.error.contains("exited with 2"), "{p:?}");
    }

    /// One update at a time for a state folder, whichever path asks; refused while the
    /// carrier installs one.
    #[test]
    fn one_update_at_a_time() {
        let state = TempDir::new("update-busy");
        let other = TempDir::new("update-busy-other");
        let b = take_busy(&state).unwrap();
        assert!(take_busy(&state).is_err());
        let _o = take_busy(&other).expect("another Node isn't held up");
        drop(b);
        let pkg = state.join("pkg.tar.gz");
        std::fs::write(&pkg, b"one").unwrap();
        begin_install(&state, "1.0.0", &pkg, &Value::Null, "app 0.9", false).unwrap();
        assert!(take_busy(&state).unwrap_err().to_string().contains("installing"));
        finish_install(&state, "app 1.0").unwrap();
        take_busy(&state).unwrap();
    }

    #[test]
    fn a_damaged_state_file_is_set_aside_and_read_as_none() {
        let state = TempDir::new("update-damaged");
        let d = dir(&state);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("staged.json"), b"{\"version\": \"0.3").unwrap();
        assert_eq!(from_files(&state), None);
        assert!(!d.join("staged.json").exists());
        assert!(std::fs::read_dir(&d).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("staged.json.bad-")
        }));
    }

    #[test]
    fn the_install_command_is_split_and_filled_in_without_a_shell() {
        let pkg = Path::new("/var/lib/idn-node/updates/kept/1.2.0/my app.deb");
        let (prog, args) = command_from_template(
            "/usr/bin/sudo -n /opt/app/install --file {package} --to=v{version}",
            pkg,
            "1.2.0",
        )
        .unwrap();
        assert_eq!(prog, "/usr/bin/sudo");
        assert_eq!(
            args,
            [
                "-n",
                "/opt/app/install",
                "--file",
                "/var/lib/idn-node/updates/kept/1.2.0/my app.deb",
                "--to=v1.2.0",
            ]
        );
        // Quotes keep a path with spaces whole; nothing else is special (no shell).
        let (prog, args) = command_from_template(
            r#""C:\Program Files\App\setup.exe"  /S "/pkg={package}" ; rm -rf $HOME"#,
            Path::new("C:\\x\\a.exe"),
            "2",
        )
        .unwrap();
        assert_eq!(prog, r"C:\Program Files\App\setup.exe");
        assert_eq!(args, ["/S", "/pkg=C:\\x\\a.exe", ";", "rm", "-rf", "$HOME"]);
        assert_eq!(split_template(r#"a "" {package}"#).unwrap(), ["a", "", "{package}"]);
        // Refused: nothing to run, a quote left open, no package named.
        for bad in ["", "   ", r#""" {package}"#, r#"app "{package}"#, "app --all"] {
            let e = split_template(bad).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
    }

    /// A package of `n` bytes and its manifest entry.
    fn package(n: usize) -> (Vec<u8>, release::Package) {
        let bytes: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
        let p = release::Package {
            platform: release::platform(),
            name: "../example-player-setup.exe".into(),
            size: n as u64,
            sha256: crate::hash::sha256_hex(&bytes),
        };
        (bytes, p)
    }

    fn quick() -> FetchOptions {
        FetchOptions {
            piece: 1000,
            pause: Duration::from_millis(1),
            max_pause: Duration::from_millis(2),
            ..FetchOptions::default()
        }
    }

    /// Serves `bytes` as a Site Manager would.
    fn serve(bytes: &[u8], offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let at = (offset as usize).min(bytes.len());
        Ok(bytes[at..(at + len).min(bytes.len())].to_vec())
    }

    #[test]
    fn a_package_is_fetched_in_pieces_through_failed_tries() {
        let state = TempDir::new("update-fetch");
        let (bytes, p) = package(3500);
        // Each piece fails twice (an error, then an empty piece), then comes.
        let (mut calls, mut asked) = (0u32, Vec::new());
        let mut said = Vec::new();
        let path = fetch_package(
            &state,
            "example-player",
            "1.0.0",
            &p,
            &FetchOptions {
                progress_step: 0,
                ..quick()
            },
            |offset, len| {
                calls += 1;
                match calls % 3 {
                    1 => Err(io::Error::other("the Site Manager restarting")),
                    2 => Ok(Vec::new()),
                    _ => {
                        asked.push((offset, len));
                        serve(&bytes, offset, len)
                    }
                }
            },
            |pc| said.push(pc),
        )
        .unwrap();
        // Its own name only (never a folder), the bytes as served, no part left.
        let d = download_dir(&state, "example-player", "1.0.0").unwrap();
        assert_eq!(path, d.join("example-player-setup.exe"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!d.join("example-player-setup.exe.part").exists());
        assert_eq!(calls, 12);
        // Never more asked for than the package holds.
        assert_eq!(asked, [(0, 1000), (1000, 1000), (2000, 1000), (3000, 500)]);
        assert_eq!(said, [28, 57, 85, 100]);
    }

    #[test]
    fn progress_is_said_every_step_and_100_once() {
        let state = TempDir::new("update-progress");
        let (bytes, p) = package(10_000);
        let mut said = Vec::new();
        let opts = FetchOptions {
            progress_step: 30,
            ..quick()
        };
        fetch_package(
            &state,
            "example-player",
            "1.0.0",
            &p,
            &opts,
            |o, l| serve(&bytes, o, l),
            |pc| said.push(pc),
        )
        .unwrap();
        assert_eq!(said, [30, 60, 90, 100]);
        // An empty package: 100 only.
        let (_, empty) = package(0);
        let mut said = Vec::new();
        fetch_package(
            &state,
            "example-player",
            "1.0.0",
            &empty,
            &opts,
            |_, _| unreachable!(),
            |pc| said.push(pc),
        )
        .unwrap();
        assert_eq!(said, [100]);
    }

    #[test]
    fn a_fetch_that_keeps_failing_fails_with_its_error() {
        let state = TempDir::new("update-fails");
        let (_, p) = package(3500);
        let mut calls = 0;
        let e = fetch_package(
            &state,
            "example-player",
            "1.0.0",
            &p,
            &quick(),
            |_, _| {
                calls += 1;
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "403 Forbidden",
                ))
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(calls, FetchOptions::default().tries);
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("403 Forbidden"), "{e}");
        let download = download_dir(&state, "example-player", "1.0.0").unwrap();
        assert_eq!(
            std::fs::read_dir(&download).unwrap().count(),
            0,
            "nothing left"
        );
    }

    #[test]
    fn a_package_that_doesnt_match_its_release_is_refused() {
        let state = TempDir::new("update-bad-hash");
        let (bytes, mut p) = package(3500);
        let download = download_dir(&state, "example-player", "1.0.0").unwrap();
        // Other bytes than the release signed (its hash), then a piece longer than asked.
        p.sha256 = crate::hash::sha256_hex(b"another package");
        let e = fetch_package(
            &state,
            "example-player",
            "1.0.0",
            &p,
            &quick(),
            |o, l| serve(&bytes, o, l),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_dir(&download).unwrap().count(), 0);
        let (_, p) = package(3500);
        let e = fetch_package(
            &state,
            "example-player",
            "1.0.0",
            &p,
            &quick(),
            |_, l| Ok(vec![0u8; l + 1]),
            |_| {},
        )
        .unwrap_err();
        assert!(e.to_string().contains("asked for"), "{e}");
        assert_eq!(std::fs::read_dir(&download).unwrap().count(), 0);
    }
}
