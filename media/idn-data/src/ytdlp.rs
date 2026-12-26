//! yt-dlp (public domain, github.com/yt-dlp/yt-dlp), run as a program of its own for
//! IDN Data's downloads (idn-data.md §D.6): fetched from its GitHub releases, checked
//! against the release's SHA2-256SUMS, whose signature by yt-dlp's pinned key is checked
//! first ([`sig`]), and checked again weekly (a new file only when the published
//! checksum changed), since sites change and yt-dlp follows within days. A release that
//! fails a check, or whose time of signing can't be kept (none signed earlier is taken
//! after it), leaves the yt-dlp already here in use (and the Node alerted).
//! A yt-dlp of the system's can be named instead (then it is left as it is).

pub mod sig;

use idn_common::cmd::RunWithin as _;
use idn_common::sync::LockOk as _;
use idn_open_protocol::hash::sha256_hex;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

/// The latest release: it redirects to `…/releases/tag/TAG`, and that release's files are
/// all taken from `…/releases/download/TAG/` (not three `latest` requests, which could
/// straddle a new release).
pub const LATEST: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest";
const DOWNLOAD: &str = "https://github.com/yt-dlp/yt-dlp/releases/download/";
/// After a failed check, the next try (not every hour).
const RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);
/// How often the release is checked.
pub const CHECK_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);
/// Beside the program: when the newest release taken was signed (Unix seconds).
const FLOOR: &str = "yt-dlp.signed";
/// The largest file taken (the builds are about 35 MB).
const MAX_SIZE: usize = 200 << 20;

/// The release file for this system: `yt-dlp.exe`, `yt-dlp_linux`,
/// `yt-dlp_linux_aarch64` or `yt-dlp_macos`.
pub fn asset() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("yt-dlp.exe"),
        ("linux", "x86_64") => Some("yt-dlp_linux"),
        ("linux", "aarch64") => Some("yt-dlp_linux_aarch64"),
        ("macos", _) => Some("yt-dlp_macos"),
        _ => None,
    }
}

/// The checksum `SHA2-256SUMS` gives `file` (lines `HEX  NAME`).
pub fn sum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, name) = l.trim().split_once(char::is_whitespace)?;
        (name.trim().trim_start_matches('*') == file && hash.len() == 64)
            .then(|| hash.to_ascii_lowercase())
    })
}

fn now() -> u64 {
    idn_common::epoch::secs()
}

/// How yt-dlp is: its program, version, when it was last checked, and the last error.
#[derive(Debug, Clone, Default)]
pub struct ToolState {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// Unix seconds of the last check against the release.
    pub checked: Option<u64>,
    pub error: Option<String>,
    /// What kind of failure (`signature`, `checksum`, `older`, `network`, `in use`,
    /// `file`): the site is alerted once per kind, not per message.
    pub error_kind: Option<&'static str>,
    /// Unix seconds of the last failed check.
    pub failed_at: Option<u64>,
    /// Kept by IDN Data (fetched and updated), or the system's (left alone).
    pub managed: bool,
}

/// Whether the release is to be checked at `t` (Unix seconds): IDN Data keeps this yt-dlp
/// and has it, [`CHECK_EVERY`] has passed since it was last checked and [`RETRY_AFTER`]
/// since a check failed. A time ahead of `t` (a clock that was wrong then) has passed.
fn due(s: &ToolState, t: u64) -> bool {
    let passed = |c: u64, wait: Duration| c > t || t - c >= wait.as_secs();
    s.managed
        && s.path.is_some()
        && s.checked.is_none_or(|c| passed(c, CHECK_EVERY))
        && s.failed_at.is_none_or(|f| passed(f, RETRY_AFTER))
}

/// yt-dlp for this machine.
pub struct YtDlp {
    /// Where IDN Data keeps its own (`tools/`), or the system's program.
    dir: PathBuf,
    system: Option<PathBuf>,
    state: Mutex<ToolState>,
    /// One fetch at a time.
    fetching: Mutex<()>,
}

impl YtDlp {
    /// IDN Data's own, kept in `dir`; or, with `system`, that program (not updated).
    pub fn new(dir: PathBuf, system: Option<PathBuf>) -> YtDlp {
        let managed = system.is_none();
        let path = match &system {
            Some(p) => Some(p.clone()),
            None => asset()
                .map(|_| dir.join(local_name()))
                .filter(|p| p.exists()),
        };
        let checked = std::fs::read_to_string(dir.join("yt-dlp.checked"))
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let y = YtDlp {
            dir,
            system,
            state: Mutex::new(ToolState {
                path,
                checked,
                managed,
                ..Default::default()
            }),
            fetching: Mutex::new(()),
        };
        y.read_version();
        y
    }

    /// How it is now.
    pub fn state(&self) -> ToolState {
        self.state.lock_ok().clone()
    }

    /// The program, fetched first if IDN Data has none yet.
    pub fn program(&self) -> Result<PathBuf, String> {
        if let Some(p) = self.state.lock_ok().path.clone() {
            return Ok(p);
        }
        self.update()?;
        self.state.lock_ok().path.clone().ok_or("no yt-dlp".into())
    }

    /// Checks the release now if a week has passed (or it was never checked).
    pub fn update_if_due(&self) {
        let is_due = due(&self.state.lock_ok(), now());
        if is_due && let Err(e) = self.update() {
            idn_open_protocol::log::log(&format!("idn-data: yt-dlp update: {e}"));
        }
    }

    /// Checks the release now: fetches its file when the published checksum isn't the
    /// one on this machine, and checks what it fetched against it.
    pub fn update(&self) -> Result<(), String> {
        if self.system.is_some() {
            return Err("yt-dlp is the system's (--yt-dlp): update it there".into());
        }
        let _one = self.fetching.lock_ok();
        let r = self.fetch();
        let mut s = self.state.lock_ok();
        s.error = r.as_ref().err().map(|(_, e)| e.clone());
        s.error_kind = r.as_ref().err().map(|(k, _)| *k);
        s.failed_at = r.is_err().then(now);
        drop(s);
        if r.is_ok() {
            self.read_version();
        }
        r.map_err(|(_, e)| e)
    }

    /// The release on GitHub now: its tag (`…/releases/tag/TAG`).
    fn latest_tag(t: Duration) -> Result<String, String> {
        let to = idn_web::httpc::redirect_of(LATEST, t)
            .map_err(|e| e.to_string())?
            .ok_or("no redirect to a release")?;
        let tag = to
            .split_once("/releases/tag/")
            .map(|(_, t)| t.trim_end_matches('/'))
            .ok_or_else(|| format!("not a release: {to}"))?;
        let ok = !tag.is_empty()
            && tag.len() <= 64
            && tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        ok.then(|| tag.to_owned())
            .ok_or_else(|| format!("not a release tag: {tag}"))
    }

    /// When the newest release taken was signed ([`FLOOR`]; at least the one this was
    /// written against): none signed before it is taken. An error when it is there and can't
    /// be read.
    fn floor(&self) -> Result<u64, (&'static str, String)> {
        let kept = match std::fs::read_to_string(self.dir.join(FLOOR)) {
            Ok(s) => s.trim().parse::<u64>().unwrap_or(0),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(("file", format!("{FLOOR} can't be read: {e}"))),
        };
        Ok(kept.max(sig::SIGNED_2026_10_26))
    }

    /// Keeps `signed` as the [`floor`](Self::floor).
    fn keep_floor(&self, signed: u64) -> Result<(), (&'static str, String)> {
        idn_common::fsutil::write(self.dir.join(FLOOR), signed.to_string())
            .map_err(|e| ("file", format!("{FLOOR} can't be written: {e}")))
    }

    /// The checked release `body`, signed at `signed`, put in place as `path`. Its time is
    /// kept first: with that not written, a restart would take an older release again, so the
    /// program here stays.
    fn put_in_place(
        &self,
        path: &Path,
        body: &[u8],
        signed: u64,
    ) -> Result<(), (&'static str, String)> {
        self.keep_floor(signed)?;
        let tmp = self.dir.join(format!("{}.new", local_name()));
        std::fs::write(&tmp, body).map_err(|e| ("file", e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
        }
        // Windows: a running program can't be replaced, but it can be renamed (a
        // download in progress keeps running from the old one).
        let old = cfg!(windows).then(|| self.dir.join("yt-dlp.old.exe"));
        swap_in(&tmp, path, old.as_deref())
    }

    fn fetch(&self) -> Result<(), (&'static str, String)> {
        let file = asset().ok_or(("file", "no yt-dlp build for this system".to_owned()))?;
        let t = Duration::from_secs(30);
        let net = |what: &str, e: String| ("network", format!("{what}: {e}"));
        let tag = Self::latest_tag(t).map_err(|e| net("the latest release", e))?;
        let base = format!("{DOWNLOAD}{tag}/");
        let sums = idn_web::httpc::get(&format!("{base}SHA2-256SUMS"), t)
            .map_err(|e| net("the release's checksums", e.to_string()))?;
        let signature = idn_web::httpc::get(&format!("{base}SHA2-256SUMS.sig"), t)
            .map_err(|e| net("the release's signature", e.to_string()))?;
        self.take(&tag, file, &sums, &signature, || {
            idn_web::httpc::get_up_to(&format!("{base}{file}"), t, MAX_SIZE)
                .map_err(|e| net(file, e.to_string()))
        })
    }

    /// The release `tag` checked and its `file` put in place: its checksums `sums` and
    /// their `signature` as downloaded, the file itself downloaded by `get` only once
    /// those are found good, and when it isn't the one here. A check that fails leaves the
    /// program here, and the [`floor`](Self::floor), as they are.
    fn take(
        &self,
        tag: &str,
        file: &str,
        sums: &[u8],
        signature: &[u8],
        get: impl FnOnce() -> Result<Vec<u8>, (&'static str, String)>,
    ) -> Result<(), (&'static str, String)> {
        // Signed by yt-dlp's own key (pinned), or nothing of this release is taken.
        let signed = sig::verify(sums, signature).map_err(|e| {
            (
                "signature",
                format!("the release's checksums aren't signed by yt-dlp's key: {e}"),
            )
        })?;
        // Never an older release than one already taken (or than the one this was written
        // against): a genuine old release, its known faults and all, put up again as the
        // latest is refused.
        let floor = self.floor()?;
        if signed < floor {
            return Err((
                "older",
                format!(
                    "release {tag} was signed before the one already taken ({signed} < {floor}): an older release is not used"
                ),
            ));
        }
        let want = sum_for(&String::from_utf8_lossy(sums), file).ok_or((
            "checksum",
            format!("the release's checksums don't list {file}"),
        ))?;
        let path = self.dir.join(local_name());
        let have = std::fs::read(&path).ok().map(|b| sha256_hex(&b));
        if have.as_deref() == Some(want.as_str()) {
            self.keep_floor(signed)?;
        } else {
            let body = get()?;
            let got = sha256_hex(&body);
            if got != want {
                return Err((
                    "checksum",
                    format!("{file}: its checksum is {got}, the release says {want}: not used"),
                ));
            }
            self.put_in_place(&path, &body, signed)?;
            idn_open_protocol::log::log(&format!("idn-data: yt-dlp {tag} {file} fetched ({want})"));
        }
        let at = now();
        let _ = idn_common::fsutil::write(self.dir.join("yt-dlp.checked"), at.to_string());
        let mut s = self.state.lock_ok();
        s.path = Some(path);
        s.checked = Some(at);
        Ok(())
    }

    fn read_version(&self) {
        let Some(p) = self.state.lock_ok().path.clone() else {
            return;
        };
        let v = command(&p)
            .arg("--version")
            .output_within(std::time::Duration::from_secs(30))
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        self.state.lock_ok().version = v;
    }
}

/// The program `new` put at `path`, whole and on the disk (an empty one left by a power cut
/// was taken for yt-dlp, and no download started). `aside`: the one there is moved to it
/// first, and put back when the new one can't take its place.
fn swap_in(new: &Path, path: &Path, aside: Option<&Path>) -> Result<(), (&'static str, String)> {
    let old = aside.filter(|_| path.exists());
    if let Some(old) = old {
        let _ = std::fs::remove_file(old);
        std::fs::rename(path, old).map_err(|e| ("in use", e.to_string()))?;
    }
    idn_common::fsutil::put_in_place(new, path).map_err(|e| {
        if let Some(old) = old {
            let _ = std::fs::rename(old, path);
        }
        let _ = std::fs::remove_file(new);
        ("file", e.to_string())
    })
}

/// IDN Data's own copy's name.
fn local_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

/// The yt-dlp `p`, to be given the rest of its arguments: it reads no config file (one
/// planted in the folder or the account's config could add `--exec`), and gets none of
/// IDN's secrets in its environment.
pub(crate) fn command(p: &Path) -> Command {
    let mut cmd = Command::new(p);
    cmd.arg("--ignore-config");
    idn_common::supervisor::scrub_secrets(&mut cmd);
    cmd
}

/// Whether `p` is a program that answers `--version` (for checking a system yt-dlp).
pub fn answers(p: &Path) -> bool {
    command(p)
        .arg("--version")
        .output_within(std::time::Duration::from_secs(30))
        .is_ok_and(|o| o.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// yt-dlp is started with no config file read and every secret of IDN's taken out of
    /// its environment.
    #[test]
    fn it_gets_no_config_and_none_of_idns_secrets() {
        use idn_common::switches::{ALL, Kind};
        let cmd = command(Path::new("yt-dlp"));
        assert_eq!(cmd.get_args().next().unwrap(), "--ignore-config");
        let taken: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.is_none()))
            .collect();
        let secrets = || ALL.iter().filter(|s| s.kind == Kind::Secret);
        assert!(secrets().count() > 0);
        assert!(secrets().all(|s| taken.contains(&(s.name, true))));
        assert_eq!(taken.len(), secrets().count(), "nothing else");
    }

    /// A release is put in place only once its time is kept, so that an older one is refused
    /// after a restart too; not kept, the program here stays.
    #[test]
    fn a_release_whose_time_cant_be_kept_is_not_used() {
        let dir = idn_common::testing::TempDir::new("ytdlp-floor");
        let y = YtDlp::new(dir.to_path_buf(), None);
        let path = dir.join(local_name());
        assert_eq!(y.floor().unwrap(), sig::SIGNED_2026_10_26);
        let newer = sig::SIGNED_2026_10_26 + 10;
        y.put_in_place(&path, b"one", newer).unwrap();
        assert_eq!(y.floor().unwrap(), newer);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        // (A folder where the file goes: it can be neither written nor read.)
        std::fs::remove_file(dir.join(FLOOR)).unwrap();
        std::fs::create_dir(dir.join(FLOOR)).unwrap();
        let (kind, e) = y.put_in_place(&path, b"two", newer + 10).unwrap_err();
        assert_eq!(kind, "file");
        assert!(e.contains(FLOOR), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        assert_eq!(y.floor().unwrap_err().0, "file");
    }

    /// A new program that can't take its place leaves the old one there, moved aside first
    /// or not; one that can replaces it.
    #[test]
    fn a_program_that_cant_be_replaced_stays() {
        let dir = idn_common::testing::TempDir::new("ytdlp-swap");
        let [new, path, old] = ["new", "yt-dlp", "old"].map(|n| dir.join(n));
        std::fs::write(&path, b"one").unwrap();
        for aside in [None, Some(old.as_path())] {
            // (The new one is gone: it can't be put there.)
            assert_eq!(swap_in(&new, &path, aside).unwrap_err().0, "file");
            assert_eq!(std::fs::read(&path).unwrap(), b"one");
            assert!(!old.exists());
        }
        std::fs::write(&new, b"two").unwrap();
        swap_in(&new, &path, Some(&old)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read(&old).unwrap(), b"one");
        assert!(!new.exists());
    }

    /// A release whose checksums aren't the signed ones, signed before the one already
    /// taken, not listing the file, or whose file isn't the one listed, is refused, each
    /// said as what it is; the program here and the time kept stay. The file is downloaded
    /// only once its checksums are found good.
    #[test]
    fn a_forged_older_or_damaged_release_is_not_used() {
        const SUMS: &[u8] = include_bytes!("../tests/vectors/yt-dlp-2026.10.26-SHA2-256SUMS");
        const SIG: &[u8] = include_bytes!("../tests/vectors/yt-dlp-2026.10.26-SHA2-256SUMS.sig");
        const FILE: &str = "yt-dlp_linux";
        let dir = idn_common::testing::TempDir::new("ytdlp-refused");
        let y = YtDlp::new(dir.to_path_buf(), None);
        let (path, floor) = (dir.join(local_name()), dir.join(FLOOR));
        std::fs::write(&path, b"the one here").unwrap();
        let mut forged = SUMS.to_vec();
        forged[0] ^= 1;
        let signed = sig::SIGNED_2026_10_26;
        // Each: the time kept, the checksums, their signature, the file asked for, what its
        // download gives (`None`: not to be downloaded), and what is said.
        type Body = Option<Result<&'static [u8], &'static str>>;
        type Case<'a> = (u64, &'a [u8], &'a [u8], &'a str, Body, &'a str);
        let cases: [Case; 6] = [
            (signed, &forged, SIG, FILE, None, "signature"),
            (signed, SUMS, b"", FILE, None, "signature"),
            (signed + 1, SUMS, SIG, FILE, None, "older"),
            (signed, SUMS, SIG, "yt-dlp_other", None, "checksum"),
            (signed, SUMS, SIG, FILE, Some(Ok(b"another")), "checksum"),
            (signed, SUMS, SIG, FILE, Some(Err("away")), "network"),
        ];
        for (kept, sums, signature, file, body, want) in cases {
            std::fs::write(&floor, kept.to_string()).unwrap();
            let mut asked = false;
            let (kind, e) = y
                .take("2026.10.26", file, sums, signature, || {
                    asked = true;
                    match body.expect("not to be downloaded") {
                        Ok(b) => Ok(b.to_vec()),
                        Err(e) => Err(("network", e.to_owned())),
                    }
                })
                .unwrap_err();
            assert_eq!(kind, want, "{e}");
            assert_eq!(asked, body.is_some(), "{e}");
            assert_eq!(std::fs::read(&path).unwrap(), b"the one here", "{e}");
            let floor = std::fs::read_to_string(&floor).unwrap();
            assert_eq!(floor, kept.to_string(), "{e}");
            let s = y.state();
            assert!(s.path.is_none() && s.checked.is_none(), "{e}: {s:?}");
        }
    }

    /// The release is checked again a week after the last check, a day after one that
    /// failed, and at once when either time is ahead of the clock; never for the system's
    /// yt-dlp, nor before there is one.
    #[test]
    fn the_release_is_checked_weekly_and_a_day_after_a_failure() {
        const T: u64 = 2_000_000_000;
        const DAY: u64 = 24 * 3600;
        let with = |checked: Option<u64>, failed_at: Option<u64>| ToolState {
            path: Some("yt-dlp".into()),
            managed: true,
            checked,
            failed_at,
            ..Default::default()
        };
        for (checked, failed_at, want) in [
            (None, None, true),
            (Some(T), None, false),
            (Some(T - 7 * DAY + 1), None, false),
            (Some(T - 7 * DAY), None, true),
            (Some(T + 1), None, true),
            (None, Some(T - DAY + 1), false),
            (None, Some(T - DAY), true),
            (None, Some(T + 1), true),
            (Some(T - 8 * DAY), Some(T - 60), false),
            (Some(T - 60), Some(T - 8 * DAY), false),
        ] {
            let s = with(checked, failed_at);
            assert_eq!(due(&s, T), want, "{checked:?} {failed_at:?}");
        }
        let systems = ToolState {
            managed: false,
            ..with(None, None)
        };
        assert!(!due(&systems, T));
        let none = ToolState {
            path: None,
            ..with(None, None)
        };
        assert!(!due(&none, T));
    }

    /// yt-dlp's latest release fetched for real: its signature, checksum and program
    /// (network; `cargo nextest run -p idn-data --run-ignored only`).
    #[test]
    #[ignore = "network: fetches yt-dlp's latest release from GitHub"]
    fn the_latest_release_is_fetched_and_checked() {
        let dir = idn_common::testing::TempDir::new("ytdlp-live");
        let y = YtDlp::new(dir.to_path_buf(), None);
        y.update().unwrap();
        let st = y.state();
        assert!(st.path.as_ref().is_some_and(|p| p.exists()), "{st:?}");
        assert!(st.version.is_some(), "{st:?}");
    }

    #[test]
    fn checksums_are_read_by_file_name() {
        let sums = "\
0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0  yt-dlp
AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA  yt-dlp.exe
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *yt-dlp_linux
";
        assert_eq!(sum_for(sums, "yt-dlp.exe").unwrap(), "a".repeat(64));
        assert_eq!(sum_for(sums, "yt-dlp_linux").unwrap(), "b".repeat(64));
        assert!(sum_for(sums, "yt-dlp_macos").is_none());
        assert!(sum_for("short  yt-dlp_linux", "yt-dlp_linux").is_none());
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
