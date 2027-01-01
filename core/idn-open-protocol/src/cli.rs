//! Tiny command-line helper shared by the binaries: bad arguments print the usage and
//! exit with status 2 instead of panicking.

use std::ffi::OsString;
use std::str::FromStr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Where a tool's own arguments start (1: after the program; 2 in `idn send …`), and its
/// name when it runs inside `idn` (R.17).
static SKIP: AtomicUsize = AtomicUsize::new(1);
static TOOL: OnceLock<String> = OnceLock::new();

/// For a program holding several tools (`idn`, roadmap R.17): the tool about to run is
/// `name` (`idn-send`), its arguments start at `skip`.
pub fn set_tool(name: &str, skip: usize) {
    let _ = TOOL.set(name.to_owned());
    SKIP.store(skip, Ordering::Relaxed);
}

/// This tool's arguments (not the program's name, nor `idn`'s subcommand).
pub fn args_os() -> impl Iterator<Item = OsString> {
    std::env::args_os().skip(SKIP.load(Ordering::Relaxed))
}

/// [`args_os`] as text (an argument that isn't UTF-8 read lossily).
pub fn args() -> impl Iterator<Item = String> {
    args_os().map(|a| a.to_string_lossy().into_owned())
}

/// This tool's name: as set by [`set_tool`], else the program's.
pub fn tool_name() -> String {
    TOOL.get().cloned().unwrap_or_else(|| {
        std::env::args_os()
            .next()
            .and_then(|a| {
                std::path::Path::new(&a)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "idn".into())
    })
}

pub struct Args {
    // `args_os`: `args` panics on an argument that isn't UTF-8 (a Latin-1 path).
    it: Box<dyn Iterator<Item = OsString>>,
    usage: &'static str,
}

impl Args {
    pub fn new(usage: &'static str) -> Self {
        // `--version` as the first argument: the tool, the library version and the build
        // tag. Further on it is a command's own flag (`idn-release make --version 1.2`).
        if asks_version(args()) {
            println!(
                "{} {} - {}",
                tool_name(),
                crate::VERSION,
                crate::build_line()
            );
            std::process::exit(0);
        }
        Args {
            it: Box::new(args_os()),
            usage,
        }
    }

    fn next_string(&mut self) -> Option<String> {
        let a = self.it.next()?;
        Some(a.into_string().unwrap_or_else(|a| {
            self.fail(&format!(
                "argument {:?} is not valid UTF-8 (use a UTF-8 name)",
                a.to_string_lossy()
            ))
        }))
    }

    /// Prints `msg` and the usage, then exits with status 2.
    pub fn fail(&self, msg: &str) -> ! {
        idn_common::err_line!("{msg}\n{}", self.usage);
        idn_common::log::exit(2)
    }

    /// Prints the usage and exits with status 0 (for `--help`).
    pub fn help(&self) -> ! {
        println!("{}", self.usage);
        std::process::exit(0)
    }

    /// The value following `flag`, parsed.
    pub fn value<T: FromStr>(&mut self, flag: &str) -> T {
        match self.next_string() {
            Some(v) => v
                .parse()
                .unwrap_or_else(|_| self.fail(&format!("invalid value for {flag}: {v}"))),
            None => self.fail(&format!("missing value for {flag}")),
        }
    }
}

/// Whether a tool's arguments ask for its version: `--version` as the first one only.
fn asks_version(mut args: impl Iterator<Item = String>) -> bool {
    args.next().is_some_and(|a| a == "--version")
}

impl Iterator for Args {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        self.next_string()
    }
}

/// Encryption options shared by the tools (secure/1, §E.8): `--passphrase TEXT` (`-`: read
/// from standard input, `@FILE`: from a file; or the `IDN_PASSPHRASE` environment
/// variable: each keeps it out of process listings),
/// `--require-encryption`, `--sticky-file PATH`.
#[derive(Default)]
pub struct SecureArgs {
    pub passphrase: Option<String>,
    pub require: bool,
    pub sticky_file: Option<std::path::PathBuf>,
    /// Site trust (§E.10): this device's state directory; needs `--server`.
    pub trust_dir: Option<std::path::PathBuf>,
    /// Don't use the machine's IDN Node even when one runs.
    pub no_node: bool,
    /// Print the status lines (site trust, the IDN Node) to stderr, not stdout: for a
    /// tool whose stdout is data (`idn doctor --json`).
    pub status_to_stderr: bool,
    /// The tool sends sound or pictures: while the machine's IDN Node doesn't answer it
    /// waits for it ([`node_to_send`]), never sending unencrypted because the Node was
    /// late.
    pub sends: bool,
    /// A connection to the machine's IDN Node the tool has open already: used instead
    /// of connecting again.
    pub node: Option<std::sync::Arc<crate::node::Node>>,
}

/// A status line, on stdout or (`stderr`) stderr.
fn say(stderr: bool, msg: &str) {
    if stderr {
        idn_common::log::stderr_later(msg);
    } else {
        idn_common::log::stdout_while_read(msg);
    }
}

/// The machine's IDN Node for a program that sends sound or pictures with its encryption,
/// connected as `app`: asked again with growing waits until it answers, which is said once
/// on standard error. `None` only where the Node is turned off for the program
/// (`IDN_NODE=off`); with `--no-node` a program doesn't ask. (One started before the Node
/// sent unencrypted for as long as it ran.)
pub fn node_to_send(app: &str) -> Option<crate::node::Node> {
    let said = |why: &str| idn_common::err_line!("{}", waiting_for_node(app, why));
    node_to_send_with(app, said, || false)
}

/// What a program says while it waits for the IDN Node, which didn't answer because of
/// `why`.
pub fn waiting_for_node(app: &str, why: &str) -> String {
    format!(
        "{app}: waiting for the IDN Node, nothing is sent until it answers ({why}); --no-node: \
         without it, unencrypted"
    )
}

/// As [`node_to_send`], the reason of the first try that failed given to `said`, and the
/// wait over once `stop` says so: then `None` too.
pub fn node_to_send_with(
    app: &str,
    said: impl FnOnce(&str),
    stop: impl Fn() -> bool,
) -> Option<crate::node::Node> {
    if crate::node::endpoints().is_empty() {
        return None;
    }
    let waits = idn_common::backoff::Backoff::new(
        std::time::Duration::from_millis(500),
        std::time::Duration::from_secs(4),
    );
    ask_until(|| crate::node::Node::connect(app), waits, said, stop)
}

/// The machine's IDN Node for a program that goes on without it meanwhile: looked for on a
/// thread of its own with [`node_to_send`]'s waits, and handed over once it answers.
/// `None` where the Node is turned off for the program (`IDN_NODE=off`).
pub fn node_later(app: &str) -> Option<std::sync::mpsc::Receiver<crate::node::Node>> {
    if crate::node::endpoints().is_empty() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let name = app.to_owned();
    let looks = std::thread::Builder::new()
        .name("idn-node-later".into())
        .spawn(move || {
            if let Some(n) = node_to_send_with(&name, |_| {}, || false) {
                let _ = tx.send(n);
            }
        });
    if let Err(e) = looks {
        idn_common::err_line!("{app}: the IDN Node isn't looked for ({e})");
        return None;
    }
    Some(rx)
}

/// This program's name as it connects to the IDN Node with: its file's, without the ending.
fn program_name() -> String {
    // (`args_os`: `args` panics on a program name that isn't UTF-8.)
    std::env::args_os()
        .next()
        .map(|a| {
            let p = std::path::Path::new(&a);
            p.file_stem()
                .unwrap_or(p.as_os_str())
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "IDN tool".into())
}

/// `ask` until it gives something, with the waits of `waits` between; its first error to
/// `said`. `None` once `stop` says so.
fn ask_until<T>(
    mut ask: impl FnMut() -> std::io::Result<T>,
    mut waits: idn_common::backoff::Backoff,
    said: impl FnOnce(&str),
    stop: impl Fn() -> bool,
) -> Option<T> {
    /// How often `stop` is looked at during a wait.
    const LOOK: std::time::Duration = std::time::Duration::from_millis(100);
    let mut said = Some(said);
    loop {
        match ask() {
            Ok(got) => return Some(got),
            Err(e) => {
                if let Some(said) = said.take() {
                    said(&e.to_string());
                }
            }
        }
        let mut left = waits.next();
        while !left.is_zero() {
            if stop() {
                return None;
            }
            let nap = left.min(LOOK);
            std::thread::sleep(nap);
            left -= nap;
        }
    }
}

impl SecureArgs {
    pub const USAGE: &'static str = "[--passphrase TEXT|-|@FILE | env IDN_PASSPHRASE] [--require-encryption] [--sticky-file PATH] [--trust-dir DIR] [--no-node]";

    /// Handles `flag` if it is one of ours.
    pub fn take(&mut self, flag: &str, args: &mut Args) -> bool {
        match flag {
            "--passphrase" => {
                let v: String = args.value("--passphrase");
                self.passphrase = Some(
                    idn_common::secret::from_argument(&v)
                        .unwrap_or_else(|e| args.fail(&format!("--passphrase: {e}"))),
                );
            }
            "--require-encryption" => self.require = true,
            "--sticky-file" => {
                self.sticky_file = Some(args.value::<String>("--sticky-file").into())
            }
            "--trust-dir" => self.trust_dir = Some(args.value::<String>("--trust-dir").into()),
            "--no-node" => self.no_node = true,
            _ => return false,
        }
        true
    }

    /// As [`SecureArgs::config`], with site trust when `--trust-dir` is given: the device
    /// enrols with the authority on `server` under `name`, and its state changes (with the
    /// code to compare) are printed.
    pub fn config_with(
        &self,
        args: &Args,
        server: Option<&str>,
        name: &str,
        role: crate::trust::DeviceRole,
    ) -> Option<crate::secure::SecureConfig> {
        let Some(dir) = &self.trust_dir else {
            if self.passphrase().is_none()
                && !self.no_node
                && let Some(c) = self.node_config()
            {
                return Some(c);
            }
            return self.config(args);
        };
        let Some(server) = server else {
            args.fail("--trust-dir needs --server (the site authority)")
        };
        let e = crate::trust::Enrollment::start(crate::trust::EnrollmentConfig {
            discovery_server: server.to_owned(),
            state_dir: dir.clone(),
            name: name.to_owned(),
            role,
            passphrase: self.passphrase(),
        })
        .unwrap_or_else(|e| args.fail(&format!("site trust: {e}")));
        let stderr = self.status_to_stderr;
        say(
            stderr,
            &format!("site trust: device fingerprint {}", e.fingerprint()),
        );
        {
            let e = e.clone();
            std::thread::spawn(move || {
                loop {
                    if let Some(st) = e.recv(std::time::Duration::from_secs(3600)) {
                        match st {
                            crate::trust::TrustState::Pending { code } => say(
                                stderr,
                                &format!(
                                    "site trust: PENDING - approve on the authority if it shows code {}",
                                    crate::trust::show_code(&code)
                                ),
                            ),
                            other => say(stderr, &format!("site trust: {other:?}")),
                        }
                    }
                }
            });
        }
        let mut c = crate::secure::SecureConfig::with_site(e);
        c.require = self.require;
        if let Some(p) = &self.sticky_file {
            c.sticky = crate::secure::StickyStore::with_file(p.clone());
        }
        Some(c)
    }

    /// The machine's IDN Node, when one runs and no encryption options were given
    /// (spec/extensions/idn-node.md §N.5): its site identity and passphrase, said on the
    /// first line. Quiet when there is none, unless `IDN_NODE` names one; waited for by a
    /// tool that [`sends`](Self::sends).
    fn node_config(&self) -> Option<crate::secure::SecureConfig> {
        let stderr = self.status_to_stderr;
        let h = match &self.node {
            Some(h) => h.clone(),
            None => {
                let app = program_name();
                let asked = if self.sends {
                    Ok(node_to_send(&app)?)
                } else {
                    crate::node::Node::connect(&app)
                };
                match asked {
                    Ok(h) => std::sync::Arc::new(h),
                    Err(e) => {
                        if crate::switches::value("IDN_NODE")
                            .is_some_and(|v| !crate::switches::says_off(&v))
                        {
                            say(stderr, &format!("IDN Node: not used ({e})"));
                        }
                        return None;
                    }
                }
            }
        };
        let st = h.enrollment().state();
        say(
            stderr,
            &format!(
                "IDN Node: using {}'s site identity ({}){}",
                h.device_name(),
                match &st {
                    crate::trust::TrustState::Enrolled { .. } => "enrolled".to_owned(),
                    crate::trust::TrustState::NoAuthority => "no site".to_owned(),
                    other => format!("{other:?}"),
                },
                if h.secure_config().passphrase_key().is_some() {
                    ", passphrase set"
                } else {
                    ""
                }
            ),
        );
        if h.awaiting_approval() {
            say(
                stderr,
                "IDN Node: this program waits for approval: allow it on the Node (idn-node set program-allow=PATH); \
                 until then it can't encrypt or join the site's sessions",
            );
        }
        Some(self.of_node(&h))
    }

    /// `node`'s encryption settings, with these options over them.
    pub fn of_node(&self, node: &crate::node::Node) -> crate::secure::SecureConfig {
        let mut c = node.secure_config();
        c.require |= self.require;
        if let Some(p) = &self.sticky_file {
            c.sticky = crate::secure::StickyStore::with_file(p.clone());
        }
        c
    }

    /// The machine's IDN Node once it answers ([`node_later`]), for a tool that started
    /// without it: `config` is what [`config_with`](Self::config_with) gave it. `None` when
    /// it has its encryption, or was asked to do without the Node.
    pub fn node_later(
        &self,
        config: Option<&crate::secure::SecureConfig>,
    ) -> Option<std::sync::mpsc::Receiver<crate::node::Node>> {
        if config.is_some() || self.no_node || self.trust_dir.is_some() {
            return None;
        }
        node_later(&program_name())
    }

    fn passphrase(&self) -> Option<String> {
        self.passphrase
            .clone()
            .or_else(|| idn_common::switches::value("IDN_PASSPHRASE"))
            .filter(|p| !p.is_empty())
    }

    pub fn config(&self, args: &Args) -> Option<crate::secure::SecureConfig> {
        let pass = self.passphrase();
        let Some(pass) = pass else {
            if self.require {
                args.fail("--require-encryption needs a passphrase");
            }
            return None;
        };
        let mut c = crate::secure::SecureConfig::new(&pass)
            .unwrap_or_else(|e| args.fail(&format!("passphrase: {e}")));
        c.require = self.require;
        if let Some(p) = &self.sticky_file {
            c.sticky = crate::secure::StickyStore::with_file(p.clone());
        }
        Some(c)
    }
}

/// The site's options for a tool's `--site`: waits up to 3 s for the enrolment to be
/// connected and then, when a document from the last run is held, up to 2 s for the
/// authority's current one (it is pushed on connection); with none held, up to 10 s
/// for a first one. Gives whatever is held after that.
pub fn site_options(e: &crate::trust::Enrollment) -> std::sync::Arc<crate::trust::SiteOptions> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !matches!(
        e.state(),
        crate::trust::TrustState::Enrolled { connected: true }
    ) && std::time::Instant::now() < end
    {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let held = e.options();
    let wait = if held.version > 0 {
        std::time::Duration::from_secs(2)
    } else {
        std::time::Duration::from_secs(10)
    };
    e.wait_options(held.version, wait).unwrap_or(held)
}

/// A resolved view as one line, for a tool's output ("nothing set" when empty).
pub fn site_summary(view: &crate::trust::Resolved) -> String {
    if view.is_empty() {
        return "nothing set".into();
    }
    view.entries()
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `secs` from now, or about ten years from now for a larger value ("run forever"),
/// rather than an overflow panic.
pub fn deadline(secs: u64) -> std::time::Instant {
    let now = std::time::Instant::now();
    let far = std::time::Duration::from_secs(10 * 365 * 24 * 3600);
    now.checked_add(std::time::Duration::from_secs(secs).min(far))
        .unwrap_or(now)
}

#[cfg(test)]
mod version_flag_tests {
    use super::asks_version;

    fn of(a: &[&str]) -> bool {
        asks_version(a.iter().map(|s| s.to_string()))
    }

    /// `--version` first asks for the tool's version; later it is a command's own flag
    /// (`idn-node update carrier P … --installed-version`, `idn-release make --version`).
    #[test]
    fn version_only_as_the_first_argument() {
        assert!(of(&["--version"]));
        assert!(of(&["--version", "x"]));
        assert!(!of(&[]));
        assert!(!of(&["make", "--version", "1.2.0"]));
        assert!(!of(&["update", "carrier", "p", "--version", "1"]));
    }
}

#[cfg(test)]
mod node_wait_tests {
    use super::ask_until;
    use idn_common::backoff::Backoff;
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    fn waits() -> Backoff {
        Backoff::new(Duration::from_millis(1), Duration::from_millis(4))
    }

    /// Asked until it answers, the first reason said and no other; not at all once told to
    /// stop.
    #[test]
    fn a_sender_waits_for_its_node_and_says_so_once() {
        let (tries, told) = (Cell::new(0), RefCell::new(Vec::new()));
        let ask = || {
            tries.set(tries.get() + 1);
            match tries.get() {
                n @ 1..=3 => Err(std::io::Error::other(format!("not there {n}"))),
                n => Ok(n),
            }
        };
        let said = |why: &str| told.borrow_mut().push(why.to_owned());
        assert_eq!(ask_until(ask, waits(), said, || false), Some(4));
        assert_eq!(*told.borrow(), ["not there 1"]);

        let never = || Err::<(), _>(std::io::Error::other("not there"));
        assert_eq!(ask_until(never, waits(), |_| {}, || true), None);
    }
}
