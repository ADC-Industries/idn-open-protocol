//! A machine's updates (G10, idn-site-manager.md §SM.9, idn-node.md §N.12). IDN makes no
//! releases of its own: the Site Manager delivers the signed releases of the application
//! that carries IDN on this machine (its carrier), and the carrier installs them. The
//! carrier is either
//!
//! - the program hosting this Node in its own process ([`set_host`], with
//!   [`on_host_release`] installing a release), or
//! - an application whose installer put the Node service here and registered itself
//!   ([`set_carrier`]: `idn-node update carrier PRODUCT --key HEX --run "COMMAND {package}"
//!   --installed-version V`, written to [`CARRIER_FILE`] by root / an administrator, before
//!   the service starts and again after each install): the Node runs that command,
//!   detached, with the package. The Node reads the file each time it needs the carrier.
//!
//! The Node reports its carrier as `managed_by` (the Site Manager offers a release only to
//! the machines its product carries), checks an offer's signature against the carrier's key
//! only, refuses any other product's, fetches its package in pieces, checks it
//! against the signed manifest, and hands it to the carrier: now, or at its next start.
//! Neither carrier: every offer is refused, with why.

use idn_common::sync::RwLockOk as _;
use idn_open_protocol::release::{self, Manifest};
use idn_open_protocol::update as up;
use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use up::{Progress, dir, from_files, stage};

/// A package's pieces, as fetched (the Site Manager's limit is 5 MB).
const PIECE: usize = 4 << 20;

/// The file in the Node's state that keeps the registered carrier (readable by the Node's
/// account only: its command runs as the Node).
pub const CARRIER_FILE: &str = "update-carrier.json";

/// The reason every offer is refused on a machine with no carrier.
pub const NO_CARRIER: &str =
    "no carrier registered: the application that installed IDN updates it";

fn bad(m: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("update: {m}"))
}

/// The report's `<update state=… version=… error=… progress=…/>`.
pub trait ProgressElement {
    /// As the report has it.
    fn element(&self) -> Element;
}

impl ProgressElement for Progress {
    fn element(&self) -> Element {
        Element::new("update")
            .with_attr("state", &self.state)
            .with_attr("version", &self.version)
            .with_attr("error", &self.error)
            .with_attr("progress", &self.progress.to_string())
    }
}

// ---- The carrier.

/// An application registered as this Node's carrier (`idn-node update carrier`): its
/// releases are offered here and installed with its command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carrier {
    /// Its releases' product ([`release::valid_product`]).
    pub product: String,
    /// The public key its releases are signed with (hex, 64 digits).
    pub key: String,
    /// The install command: a program and its arguments, `{package}` and `{version}` put
    /// in ([`up::command_from_template`]).
    pub run: String,
    /// The application's version as its installer says it (empty: none given); with IDN's
    /// build, how the next start tells whether an install went in.
    pub version: String,
}

impl Carrier {
    /// Checked as registered: the product's name, the key, the command (a program, and
    /// `{package}` named), a short printable version.
    pub fn check(&self) -> io::Result<()> {
        if !release::valid_product(&self.product) {
            return Err(idn_common::err::invalid_input(format!(
                "product {:?}: 1 to 40 of a-z, 0-9 and -",
                self.product
            )));
        }
        if release::parse_key(&self.key).is_none() {
            return Err(idn_common::err::invalid_input(
                "key: the release key's public half, 64 hex digits (idn-release pubkey)",
            ));
        }
        up::split_template(&self.run)?;
        if self.version.chars().count() > 64 || self.version.chars().any(char::is_control) {
            return Err(idn_common::err::invalid_input("version: at most 64 printable characters"));
        }
        Ok(())
    }

    fn to_json(&self) -> Value {
        json!({"product": self.product, "key": self.key.trim().to_ascii_lowercase(),
               "run": self.run, "version": self.version})
    }

    fn from_json(v: &Value) -> Option<Carrier> {
        let c = Carrier {
            product: v["product"].as_str()?.to_owned(),
            key: v["key"].as_str()?.to_owned(),
            run: v["run"].as_str()?.to_owned(),
            version: v["version"].as_str().unwrap_or("").to_owned(),
        };
        c.check().ok().map(|()| c)
    }
}

/// The carrier registered in `state`, read from [`CARRIER_FILE`] each time (none, or a
/// file that doesn't check out: `None`, the latter logged). A carrier other than the one
/// this process last read for `state` is said in the log (`update: carrier …`): the
/// registration is written by the installer, not through the Node.
pub fn carrier(state: &Path) -> Option<Carrier> {
    let v: Option<Value> = match idn_common::fsutil::load_json(&state.join(CARRIER_FILE)) {
        Ok(v) => v,
        Err(e) => {
            idn_open_protocol::log::log(&format!("update: the carrier: {e}"));
            None
        }
    };
    let c = v.as_ref().and_then(Carrier::from_json);
    if v.is_some() && c.is_none() {
        idn_open_protocol::log::log(&format!(
            "update: {} doesn't check out: no carrier",
            state.join(CARRIER_FILE).display()
        ));
    }
    note_carrier(state, c.as_ref());
    c
}

/// The carrier last read for each state folder, so a change is logged once.
static SEEN: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Option<Carrier>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn note_carrier(state: &Path, c: Option<&Carrier>) {
    use idn_common::sync::LockOk as _;
    let mut seen = SEEN.lock_ok();
    let was = seen.insert(state.to_owned(), c.cloned());
    match was {
        Some(w) if w.as_ref() == c => {}
        // The first read in this process: said only when there is one.
        None if c.is_none() => {}
        _ => idn_open_protocol::log::log(&match c {
            Some(c) => format!(
                "update: carrier {} {} (key {}…), installs with: {}",
                c.product,
                c.version,
                c.key.get(..16).unwrap_or(""),
                c.run
            ),
            None => "update: carrier removed: update offers are refused".into(),
        }),
    }
}

/// Registers `c` as the carrier of the Node at `state` (`None`: the carrier removed),
/// writing [`CARRIER_FILE`] readable and writable by this account only (the caller has
/// checked it is the state folder's owner, root or an administrator: the command runs as
/// the Node). An install under way is decided at once against the carrier as now
/// registered (its installer registering again with its new version says the install
/// went in).
pub fn set_carrier(state: &Path, c: Option<&Carrier>) -> io::Result<()> {
    let path = state.join(CARRIER_FILE);
    match c {
        Some(c) => {
            c.check()?;
            std::fs::create_dir_all(state)?;
            idn_common::fsutil::write_private(&path, c.to_json().to_string().as_bytes())?;
            if let Some(p) = up::finish_install(state, &mark(c)) {
                idn_open_protocol::log::log(&format!(
                    "update {}: {}{}",
                    p.version,
                    p.state,
                    if p.error.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", p.error)
                    }
                ));
            }
            Ok(())
        }
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// What the carrier says of itself, with IDN's build: changed by an install that went in.
fn mark(c: &Carrier) -> String {
    format!("{} | {}", c.version, idn_open_protocol::build_line())
}

// ---- A program hosting the Node.

/// The program hosting the Node, as its carrier: its product, its release key and its
/// version (how the next start tells whether an install went in).
#[derive(Debug, Clone)]
struct Host {
    product: String,
    key: Option<[u8; 32]>,
    version: String,
}

static HOST: std::sync::RwLock<Option<Host>> = std::sync::RwLock::new(None);

/// Says the Node is hosted by a program whose releases are of `product` (signed with
/// `key`, the only key taken for them; the host at `version`), installed by [`on_host_release`];
/// `None`: not hosted, or the host carries no releases. Set at every start. A product that
/// isn't a valid name is logged and taken as none.
pub(crate) fn set_host(product: Option<String>, key: Option<[u8; 32]>, version: Option<String>) {
    let h = product.and_then(|p| {
        if release::valid_product(&p) {
            Some(Host {
                product: p,
                key,
                version: version.unwrap_or_default(),
            })
        } else {
            idn_open_protocol::log::log(&format!(
                "update: the host's product {p:?} isn't a release product's name (a-z, 0-9, -): no carrier"
            ));
            None
        }
    });
    *HOST.write_ok() = h;
}

fn host() -> Option<Host> {
    HOST.read_ok().clone()
}

/// What the hosting program says of itself, with IDN's build: changed by an install that
/// went in.
fn host_mark(h: &Host) -> String {
    format!("host {} | {}", h.version, idn_open_protocol::build_line())
}

/// What installs the host's releases: the program hosting the Node, given the release's
/// manifest and its package for this system (downloaded and checked).
pub type HostInstaller =
    dyn Fn(&release::Manifest, &Path) -> io::Result<()> + Send + Sync + 'static;

static HOST_INSTALLER: std::sync::OnceLock<Box<HostInstaller>> = std::sync::OnceLock::new();

/// Sets what installs the host program's releases (once; later calls are ignored).
pub fn on_host_release(
    f: impl Fn(&release::Manifest, &Path) -> io::Result<()> + Send + Sync + 'static,
) {
    let _ = HOST_INSTALLER.set(Box::new(f));
}

// ---- Who carries the Node, as reported.

/// Where a machine's carrier comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedSource {
    /// The program hosting the Node in its process.
    Host,
    /// An application registered with `idn-node update carrier`.
    Carrier,
}

impl ManagedSource {
    /// As the report has it (`managed_by_source`).
    pub fn name(self) -> &'static str {
        match self {
            ManagedSource::Host => "host",
            ManagedSource::Carrier => "carrier",
        }
    }
}

/// The application carrying this machine's IDN Node: the Site Manager offers its releases
/// here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBy {
    /// Its releases' product.
    pub product: String,
    /// Where it comes from.
    pub source: ManagedSource,
}

/// The carrier of the Node at `state`: the hosting program first, else the one registered.
pub fn managed_by(state: &Path) -> Option<ManagedBy> {
    if let Some(h) = host() {
        return Some(ManagedBy {
            product: h.product,
            source: ManagedSource::Host,
        });
    }
    carrier(state).map(|c| ManagedBy {
        product: c.product,
        source: ManagedSource::Carrier,
    })
}

/// The report's `managed_by` and `managed_by_source` on `<update>` (none: no carrier).
pub fn with_managed(e: Element, m: Option<&ManagedBy>) -> Element {
    match m {
        Some(m) => e
            .with_attr("managed_by", &m.product)
            .with_attr("managed_by_source", m.source.name()),
        None => e,
    }
}

// ---- Offers.

/// The keys a release for the Node at `state` may be signed with: its carrier's only (a
/// carried machine installs its application's releases, signed by that application).
fn keys(state: &Path) -> Vec<[u8; 32]> {
    let mut k = Vec::new();
    if let Some(h) = host() {
        k.extend(h.key);
    } else if let Some(c) = carrier(state) {
        k.extend(release::parse_key(&c.key));
    }
    k
}

/// The signed release an offer carries (`{"manifest", "signature"}`, base64), checked for
/// the Node at `state`: a carrier there, the signature by the carrier's key, the
/// carrier's product, a way to install it, and a package for this system. `track`: the
/// machine's update track when it knows it (a beta release refused on the stable track).
pub fn check_proof(
    state: &Path,
    proof: &Value,
    track: Option<&str>,
) -> io::Result<(Manifest, release::Package)> {
    let Some(by) = managed_by(state) else {
        return Err(bad(NO_CARRIER));
    };
    let m = up::verify_proof(proof, &keys(state))?;
    if m.product != by.product {
        return Err(bad(format!(
            "a release of {}: this machine's IDN is carried by {}",
            m.product, by.product
        )));
    }
    if by.source == ManagedSource::Host && HOST_INSTALLER.get().is_none() {
        return Err(bad("the program hosting this Node installs no releases"));
    }
    if let Some(t) = track
        && !release::track_fits(&m.track, t)
    {
        return Err(bad(format!(
            "a {} release: this machine is on the {t} track (its update.track)",
            m.track
        )));
    }
    let p = m.package(&release::platform()).cloned().ok_or_else(|| {
        bad(format!(
            "the release has nothing for {}",
            release::platform()
        ))
    })?;
    Ok((m, p))
}

/// An offer of a release (not a rollback), checked ([`check_proof`]) and refused when its
/// version is the one installed now (the kept releases' last, or the carrier's
/// registered version): nothing to install.
pub fn check_new(
    state: &Path,
    proof: &Value,
    track: Option<&str>,
) -> io::Result<(Manifest, release::Package)> {
    let (m, p) = check_proof(state, proof, track)?;
    let registered = match host() {
        Some(h) => h.version,
        None => carrier(state).map(|c| c.version).unwrap_or_default(),
    };
    if up::installed_version(state).as_deref() == Some(m.version.as_str())
        || (!registered.is_empty() && registered == m.version)
    {
        return Err(bad(format!(
            "{} {} is the version installed here already",
            m.product, m.version
        )));
    }
    Ok((m, p))
}

/// The `<update>` the Site Manager sends over the trust connection, checked
/// ([`check_new`]).
pub fn check_offer(
    state: &Path,
    e: &Element,
    track: Option<&str>,
) -> io::Result<(Manifest, release::Package)> {
    check_new(state, &proof_of(e), track)
}

/// The signed release an offer carried (`manifest`, `signature`, base64).
pub fn proof_of(e: &Element) -> Value {
    json!({"manifest": e.attr("manifest").unwrap_or(""), "signature": e.attr("signature").unwrap_or("")})
}

/// Fetches the package from the Site Manager at `host` (its panel's `port`) in pieces,
/// `on_progress` told as it goes; checks it ([`up::fetch_package`]: tries, pauses, the
/// `.part` file).
pub fn fetch(
    state: &Path,
    host: &str,
    e: &Element,
    m: &Manifest,
    p: &release::Package,
    on_progress: &dyn Fn(u8),
) -> io::Result<PathBuf> {
    let (port, token) = (
        e.attr("port").unwrap_or("29202"),
        e.attr("token").unwrap_or(""),
    );
    let opts = up::FetchOptions {
        piece: PIECE,
        ..Default::default()
    };
    let piece = |offset: u64, len: usize| {
        let url = format!(
            "https://{host}:{port}/release/{}/{}/{}?offset={offset}&len={len}&token={token}",
            m.product,
            m.version,
            release::platform()
        );
        match idn_open_protocol::web::httpc::request(
            "GET",
            &url,
            &[],
            None,
            true,
            Duration::from_secs(60),
        )? {
            (200, b) => Ok(b),
            (s, b) => Err(bad(format!(
                "{s} from the Site Manager: {}",
                String::from_utf8_lossy(&b)
            ))),
        }
    };
    up::fetch_package(state, &m.product, &m.version, p, &opts, piece, on_progress)
}

// ---- Installing.

/// Hands `package` (of the release `m`, signed as `proof`) to the carrier now: the hosting
/// program's installer (in its process: `done` when it returns), or the registered
/// command, detached (`installing` until the next start, or the carrier registering
/// again, decides it; a command that exits non-zero fails it at once, and one not decided
/// within [`up::install_timeout`] fails then). `rollback`: an earlier release put back.
/// `service`: the Node runs as the system's service.
pub fn install(
    state: &Path,
    m: &Manifest,
    package: &Path,
    proof: &Value,
    service: bool,
    rollback: bool,
) -> io::Result<()> {
    if let Some(h) = host() {
        let f = HOST_INSTALLER
            .get()
            .ok_or_else(|| bad("the program hosting this Node installs no releases"))?;
        let at = up::begin_install(state, &m.version, package, proof, &host_mark(&h), rollback)?;
        return match f(m, &at) {
            Ok(()) => up::install_done(state, &m.version, rollback),
            Err(e) => {
                let _ = up::install_failed(state, &m.version, &e.to_string());
                Err(e)
            }
        };
    }
    let c = carrier(state).ok_or_else(|| bad(NO_CARRIER))?;
    let at = up::begin_install(state, &m.version, package, proof, &mark(&c), rollback)?;
    let since = up::installing_since(state).unwrap_or(0);
    let started = up::command_from_template(&c.run, &at, &m.version)
        .and_then(|(program, args)| up::spawn_detached(state, &program, &args, service));
    match started {
        Ok(mut child) => {
            idn_open_protocol::log::log(&format!(
                "update {}: {}'s install started",
                m.version, c.product
            ));
            // Its exit waited for (where the Node lives to see it: the install may stop the
            // service): non-zero fails the install it started at once.
            let (state, version) = (state.to_owned(), m.version.clone());
            let _ = std::thread::Builder::new()
                .name("idn-carrier-wait".into())
                .spawn(move || {
                    if let Ok(st) = child.wait()
                        && !st.success()
                        && up::command_failed(&state, &version, since, st.code())
                    {
                        idn_open_protocol::log::log(&format!(
                            "update {version}: the carrier's install command failed ({st})"
                        ));
                    }
                });
            Ok(())
        }
        Err(e) => {
            let why = format!("{}'s install command: {e}", c.product);
            let _ = up::install_failed(state, &m.version, &why);
            Err(bad(why))
        }
    }
}

/// Puts back the release installed before the current one (its package kept here,
/// checked again against its signed manifest): handed to the carrier as an install. The
/// caller holds the update lock ([`up::take_busy`]).
pub fn rollback(state: &Path, service: bool) -> io::Result<()> {
    let back = up::previous(state).ok_or_else(|| bad("no earlier release kept here"))?;
    let (m, p) = check_proof(state, &back.proof, None)?;
    release::check_package(&back.package, &p)?;
    install(state, &m, &back.package, &back.proof, service, true)
}

/// At the Node's start: an install the carrier started is decided (the carrier's
/// version, as its installer registered it in [`CARRIER_FILE`] before the service
/// started, or the hosting program's, and IDN's build changed: it went in), then an
/// update staged for this start is handed to the carrier (checked again, and its package
/// against the signed manifest: the carrier may have changed since).
pub fn at_start(state: &Path, service: bool) {
    let now = match host() {
        Some(h) => Some(host_mark(&h)),
        None => carrier(state).map(|c| mark(&c)),
    };
    if let Some(now) = now
        && let Some(p) = up::finish_install(state, &now)
    {
        idn_common::log::log_or_stderr(&format!(
            "idn-node: the update to {}: {}{}",
            p.version,
            p.state,
            if p.error.is_empty() {
                String::new()
            } else {
                format!(" ({})", p.error)
            }
        ));
    }
    let Some(s) = up::take_staged(state) else {
        return;
    };
    let r = check_proof(state, &s.proof, None).and_then(|(m, p)| {
        release::check_package(&s.package, &p)?;
        install(state, &m, &s.package, &s.proof, service, false)
    });
    if let Err(e) = r {
        let _ = up::install_failed(state, &s.version, &e.to_string());
        idn_common::log::log_or_stderr(&format!(
            "idn-node: the update staged for this start: {e}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(n: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("idn-node-carrier-{n}"))
    }

    fn carrier_of(product: &str, key: &[u8; 32]) -> Carrier {
        Carrier {
            product: product.into(),
            key: idn_common::hex::hex(key),
            run: "/opt/app/install {package}".into(),
            version: "1.0".into(),
        }
    }

    /// A signed release of `product` with a package for this system, as an offer carries it.
    fn offer(dir: &Path, key_file: &Path, product: &str, version: &str) -> Value {
        let pkg = dir.join(format!("pkg-{version}"));
        std::fs::write(&pkg, b"the application").unwrap();
        let out = dir.join(format!("{version}.idnrelease"));
        release::make(
            key_file,
            None,
            product,
            version,
            "",
            &[(release::platform(), pkg)],
            &out,
        )
        .unwrap();
        let r = release::Release::open(&out, &[release::key_file_info(key_file).unwrap().1])
            .unwrap();
        json!({"manifest": idn_common::text::base64(&r.manifest_bytes),
               "signature": idn_common::text::base64(&r.signature)})
    }

    #[test]
    fn a_carrier_is_checked_kept_and_reported() {
        let state = tmp("kept");
        assert_eq!(carrier(&state), None);
        assert_eq!(managed_by(&state), None);
        let c = carrier_of("example-player", &[7u8; 32]);
        set_carrier(&state, Some(&c)).unwrap();
        assert_eq!(carrier(&state), Some(c.clone()));
        let m = managed_by(&state).unwrap();
        assert_eq!(
            (m.product.as_str(), m.source),
            ("example-player", ManagedSource::Carrier)
        );
        let e = with_managed(Element::new("update"), Some(&m));
        assert_eq!(e.attr("managed_by"), Some("example-player"));
        assert_eq!(e.attr("managed_by_source"), Some("carrier"));
        assert!(with_managed(Element::new("update"), None).attr("managed_by").is_none());
        // Refused as registered: a bad product, key, command or version; the one kept
        // stays.
        for bad in [
            Carrier { product: "Example Player".into(), ..c.clone() },
            Carrier { key: "abcd".into(), ..c.clone() },
            Carrier { run: "/opt/app/install".into(), ..c.clone() },
            Carrier { run: "\"/opt/app {package}".into(), ..c.clone() },
            Carrier { version: "1\n2".into(), ..c.clone() },
        ] {
            let e = set_carrier(&state, Some(&bad)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert_eq!(carrier(&state), Some(c));
        // Cleared: none, twice over.
        set_carrier(&state, None).unwrap();
        set_carrier(&state, None).unwrap();
        assert_eq!(managed_by(&state), None);
    }

    #[test]
    fn offers_are_refused_without_a_carrier_or_for_another_product() {
        let dir = tmp("offers");
        let state = dir.join("state");
        let key = dir.join("carrier.key");
        let public = release::keygen(&key, None).unwrap();
        let proof = offer(&dir, &key, "example-player", "2.0.0");
        // No carrier: refused, with why.
        let e = check_proof(&state, &proof, None).unwrap_err();
        assert!(e.to_string().contains(NO_CARRIER), "{e}");
        // Another product's carrier: refused (its key would let the signature through).
        set_carrier(&state, Some(&carrier_of("other-app", &public))).unwrap();
        let e = check_proof(&state, &proof, None).unwrap_err();
        assert!(e.to_string().contains("carried by other-app"), "{e}");
        // The carrier's product, but its key isn't the one that signed: refused.
        set_carrier(&state, Some(&carrier_of("example-player", &[9u8; 32]))).unwrap();
        let e = check_proof(&state, &proof, None).unwrap_err();
        assert!(e.to_string().contains("isn't a trusted carrier key"), "{e}");
        // Its product and its key: taken, this system's package found.
        set_carrier(&state, Some(&carrier_of("example-player", &public))).unwrap();
        let (m, p) = check_proof(&state, &proof, None).unwrap();
        assert_eq!((m.product.as_str(), m.version.as_str()), ("example-player", "2.0.0"));
        assert_eq!(p.platform, release::platform());
    }

    /// A beta release refused on a machine on the stable track; an offer of the version
    /// the carrier says it has refused (nothing to install).
    #[test]
    fn offers_off_track_or_already_installed_are_refused() {
        let dir = tmp("track");
        let state = dir.join("state");
        let key = dir.join("carrier.key");
        let public = release::keygen(&key, None).unwrap();
        set_carrier(&state, Some(&carrier_of("example-player", &public))).unwrap();
        let beta = offer(&dir, &key, "example-player@beta", "2.1.0");
        let e = check_proof(&state, &beta, Some(release::STABLE)).unwrap_err();
        assert!(e.to_string().contains("stable track"), "{e}");
        check_proof(&state, &beta, Some(release::BETA)).unwrap();
        check_proof(&state, &beta, None).unwrap();
        // The carrier registered at 1.0: an offer of 1.0 refused, 2.0.0 taken.
        let same = offer(&dir, &key, "example-player", "1.0");
        let e = check_new(&state, &same, None).unwrap_err();
        assert!(e.to_string().contains("installed here already"), "{e}");
        check_new(&state, &offer(&dir, &key, "example-player", "2.0.0"), None).unwrap();
    }

    #[test]
    fn the_carriers_command_runs_and_the_next_registration_decides() {
        let dir = tmp("install");
        let state = dir.join("state");
        let key = dir.join("carrier.key");
        let public = release::keygen(&key, None).unwrap();
        let proof = offer(&dir, &key, "example-player", "2.0.0");
        // A command that can't start: failed, with why.
        let c = Carrier {
            run: "/nonexistent/idn-test-installer {package}".into(),
            ..carrier_of("example-player", &public)
        };
        set_carrier(&state, Some(&c)).unwrap();
        let (m, _) = check_proof(&state, &proof, None).unwrap();
        let pkg = dir.join("download.bin");
        std::fs::write(&pkg, b"x").unwrap();
        assert!(install(&state, &m, &pkg, &proof, false, false).is_err());
        let p = from_files(&state).unwrap();
        assert_eq!(p.state, "failed");
        assert!(p.error.contains("install command"), "{}", p.error);
        // One that starts (Unix: true, given the package): installing until the carrier
        // registers again with its new version.
        #[cfg(unix)]
        {
            let c = Carrier {
                run: "true {package} {version}".into(),
                ..c.clone()
            };
            set_carrier(&state, Some(&c)).unwrap();
            let pkg = dir.join("download2.bin");
            std::fs::write(&pkg, b"x").unwrap();
            install(&state, &m, &pkg, &proof, false, false).unwrap();
            assert_eq!(from_files(&state).unwrap().state, "installing");
            set_carrier(
                &state,
                Some(&Carrier {
                    version: "2.0".into(),
                    ..c
                }),
            )
            .unwrap();
            let p = from_files(&state).unwrap();
            assert_eq!((p.state.as_str(), p.version.as_str()), ("done", "2.0.0"));
        }
    }
}
