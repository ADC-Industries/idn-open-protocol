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
/// a failing install was never noticed, and its output went to the journal.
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
        Some(c) => {
            format!("the carrier's install command exited with {c} (see updates/carrier.log)")
        }
        None => {
            "the carrier's install command was ended by a signal (see updates/carrier.log)".into()
        }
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
    // install handed the record.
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
    let package = kept_dir(state).join(&version).join(v["package"].as_str()?);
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
        return Err(bad(format!(
            "{product:?} {version:?} can't be a folder's name"
        )));
    }
    Ok(dir(state).join("download").join(product).join(version))
}

/// Removes what earlier downloads left (one cut off by a stop, a package whose install
/// failed or that another offer took the place of), but the package staged for this
/// start. At the Node's start, before [`take_staged`]; nothing while an update is being
/// fetched or installed ([`take_busy`]).
pub fn sweep_downloads(state: &Path) {
    let Ok(_busy) = take_busy(state) else {
        return;
    };
    // (Both as the system names them: the state folder may be given another way than when
    // the package was staged.)
    let Ok(root) = dir(state).join("download").canonicalize() else {
        return;
    };
    let keep = load(&dir(state).join("staged.json"))
        .and_then(|s| Path::new(s["package"].as_str()?).canonicalize().ok());
    sweep_but(&root, keep.as_deref());
}

/// Removes everything in the folder `d` but the file `keep` and the folders it is in.
fn sweep_but(d: &Path, keep: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(d) else {
        return;
    };
    for e in entries.flatten() {
        let (path, is_dir) = (e.path(), e.file_type().is_ok_and(|t| t.is_dir()));
        let r = match keep.is_some_and(|k| k.starts_with(&path)) {
            true if is_dir => {
                sweep_but(&path, keep);
                Ok(())
            }
            true => Ok(()),
            false if is_dir => std::fs::remove_dir_all(&path),
            false => std::fs::remove_file(&path),
        };
        if let Err(e) = r {
            crate::log::log(&format!("update: {}: {e}", path.display()));
        }
    }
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
mod tests;
