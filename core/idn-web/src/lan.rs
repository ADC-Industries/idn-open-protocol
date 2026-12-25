//! A program's panel on the network: HTTPS, a password or a site token, then the same
//! requests as on the machine itself (the switcher's and the mixer's, which were the
//! same code twice).
//!
//! The certificate: on a machine in a site, the machine's certificate for its HTTPS ports
//! signed by the site CA (idn-extensions.md §E.10.11), with the CA after it, so a client
//! pins the site CA; else (and for a client that can't take Ed25519, a browser) the
//! program's own self-signed one. Looked at on each connection: joining, leaving and
//! renewals apply without a restart.

use super::{Handler, PasswordGate, Request, Response, TokenCheck, Who};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{CipherSuite, SignatureScheme};
use std::io;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub use idn_open_protocol::access::{Membership, process_membership, use_membership};

/// The TLS configuration of a network port: the site's certificate for the machine while
/// `site` gives an enrolled membership holding one (§E.10.11), else the self-signed one
/// kept in `dir` for `name` ([`super::self_signed`]), whose fingerprint comes with it.
pub fn server_config(
    dir: &Path,
    name: &str,
    site: Membership,
) -> io::Result<(Arc<rustls::ServerConfig>, String)> {
    let (cert, key, fp) = super::panel_cert(dir, name)?;
    let provider = idn_open_protocol::secure::crypto_provider();
    let own_key = provider
        .key_provider
        .load_private_key(rustls::pki_types::PrivateKeyDer::Pkcs8(key.into()))
        .map_err(io::Error::other)?;
    let own = Arc::new(CertifiedKey::new(
        vec![rustls::pki_types::CertificateDer::from(cert)],
        own_key,
    ));
    let resolver = SiteOrOwn {
        own,
        site,
        provider: provider.clone(),
        made: Mutex::new(None),
    };
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    Ok((Arc::new(cfg), fp))
}

/// The certificate for each connection ([`server_config`]).
struct SiteOrOwn {
    own: Arc<CertifiedKey>,
    site: Membership,
    provider: Arc<rustls::crypto::CryptoProvider>,
    /// The site's chain as last made.
    made: Mutex<Option<Made>>,
}

/// A site chain made: for which membership (its address) and certificate.
type Made = (usize, Vec<u8>, Arc<CertifiedKey>);

impl std::fmt::Debug for SiteOrOwn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SiteOrOwn")
    }
}

impl SiteOrOwn {
    /// The site's chain for the machine, now: its certificate and the CA, with the device
    /// key (signed for by the IDN Node when it holds the key).
    fn site_chain(&self) -> Option<Arc<CertifiedKey>> {
        let e = (self.site)()?;
        let creds = e.creds()?;
        let lan = e.lan_cert()?;
        let id = Arc::as_ptr(&e) as usize;
        let mut made = self.made.lock_ok();
        if let Some((i, der, ck)) = &*made
            && *i == id
            && *der == lan.der
        {
            return Some(ck.clone());
        }
        let key = e.lan_signing_key(&self.provider).ok()?;
        let ck = Arc::new(CertifiedKey::new(
            vec![
                rustls::pki_types::CertificateDer::from(lan.der.clone()),
                rustls::pki_types::CertificateDer::from(creds.anchor.ca_der.clone()),
            ],
            key,
        ));
        *made = Some((id, lan.der.clone(), ck.clone()));
        Some(ck)
    }
}

impl ResolvesServerCert for SiteOrOwn {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // The site's key is Ed25519, and when the IDN Node holds it, it signs TLS 1.3
        // handshakes only: a client offering neither (a browser) gets the program's own.
        let ed25519 = hello
            .signature_schemes()
            .contains(&SignatureScheme::ED25519);
        let tls13 = hello.cipher_suites().iter().any(|c| {
            matches!(
                c,
                CipherSuite::TLS13_AES_128_GCM_SHA256
                    | CipherSuite::TLS13_AES_256_GCM_SHA384
                    | CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
            )
        });
        if ed25519
            && tls13
            && let Some(ck) = self.site_chain()
        {
            return Some(ck);
        }
        Some(self.own.clone())
    }
}

/// The password given as `--lan-password VALUE`: `-` reads it from standard input (never
/// on the command line itself: process listings show it).
pub fn password_arg(value: &str) -> Result<String, String> {
    if value != "-" {
        return Err("--lan-password takes - (read it from standard input)".into());
    }
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// A request from the network: the gate's own requests (login, logout), `then` once
/// logged in or with a valid site-signed token, given who sent it (idn-site-manager.md
/// §SM.3.5). `log` hears the gate's messages (logins and tokens refused).
pub fn front(
    gate: Option<&PasswordGate>,
    r: Request,
    log: &dyn Fn(&str),
    then: impl FnOnce(Request, Who) -> Response,
) -> Response {
    let Some(gate) = gate else {
        return Response::json_err("404 Not Found", "no such page");
    };
    if let Some(resp) = gate.handle(&r, log) {
        return resp;
    }
    match gate.who(&r) {
        Ok(who) => {
            // A WebSocket goes on only while its session (or token) does.
            let still = gate.still_allowed_for(&r, &who);
            then(r, who).while_allowed(still)
        }
        Err(resp) => {
            // "Not logged in" is a 401 too (since 2026-12-02): logged only for a token.
            if resp.status.starts_with("401") && TokenCheck::carried(&r).is_some() {
                log(&format!(
                    "token refused from {}: {}",
                    r.peer,
                    String::from_utf8_lossy(&resp.body)
                ));
            }
            resp
        }
    }
}

/// Bodies over 64 KiB a network port takes ([`start_when_large`]): up to `n` bytes for
/// paths starting with `prefix`, each `(prefix, n)` of `paths`, and only from a request
/// carrying a token `tokens` finds valid (its head checked before the body is read, as the
/// Site Manager's sessions are); anything else 64 KiB, or 401 unread.
#[derive(Clone)]
pub struct Large {
    /// `(prefix, most bytes)` for each path given more than 64 KiB.
    pub paths: &'static [(&'static str, usize)],
    /// The tokens that may send them.
    pub tokens: Arc<TokenCheck>,
}

impl Large {
    /// The server's gate: a valid token carried that may change things (the large bodies
    /// are uploads, which a read-only token is refused anyway: not held in memory first).
    fn gate(&self) -> super::Gate {
        let tokens = self.tokens.clone();
        Arc::new(move |r: &Request| matches!(tokens.who(r), Some(Ok(w)) if w.may_change().is_ok()))
    }
}

/// How often [`start_when`] and [`start_while`] look whether the port is wanted.
const START_LOOK: std::time::Duration = std::time::Duration::from_secs(3);
/// How soon [`start_while`] sees its `stop` between two looks.
const STOP_LOOK: std::time::Duration = std::time::Duration::from_millis(100);
/// After a failed start, the wait before the next: from the first, doubled each time up
/// to the most.
const START_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(3);
const START_RETRY_MOST: std::time::Duration = std::time::Duration::from_secs(60);

/// Starts the network port with [`start`] once `want` says so (a password set, or the
/// machine in a site so that tokens can be checked), looking every few seconds until
/// then; a start that failed (its port still held, say) is tried again, less often each
/// time; `say` hears where it is, or why not.
pub fn start_when(
    dir: &Path,
    name: &'static str,
    port: u16,
    stop: Arc<AtomicBool>,
    handler: Handler,
    want: impl Fn() -> bool + Send + 'static,
    say: impl Fn(&str) + Send + 'static,
) {
    start_when_large(dir, name, port, stop, handler, None, want, say)
}

/// [`start_when`], taking the larger bodies of `large` (an upload's pieces) from requests
/// carrying a valid token (the network's uploads to IDN
/// Data were held to 64 KiB).
#[allow(clippy::too_many_arguments)]
pub fn start_when_large(
    dir: &Path,
    name: &'static str,
    port: u16,
    stop: Arc<AtomicBool>,
    handler: Handler,
    large: Option<Large>,
    want: impl Fn() -> bool + Send + 'static,
    say: impl Fn(&str) + Send + 'static,
) {
    let dir = dir.to_owned();
    let _ = std::thread::Builder::new()
        .name("idn-lan-start".into())
        .spawn(move || {
            // (One failed start was the end: off the network until the program restarted.)
            let mut retry = Backoff::new(START_RETRY_FIRST, START_RETRY_MOST);
            let mut next = std::time::Instant::now();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if std::time::Instant::now() >= next && want() {
                    let started = start_for_large(
                        &dir,
                        name,
                        port,
                        stop.clone(),
                        handler.clone(),
                        process_membership(),
                        large.clone(),
                    );
                    match started {
                        Ok(fp) => {
                            say(&format!(
                                "on the network at https://<this machine>:{port}/ (in a site: the site's certificate; else this one, {fp})"
                            ));
                            return;
                        }
                        Err(e) => {
                            let wait = retry.next();
                            say(&format!(
                                "not on the network: {e} (trying again in {} s)",
                                wait.as_secs()
                            ));
                            next = std::time::Instant::now() + wait;
                        }
                    }
                }
                std::thread::sleep(START_LOOK);
            }
        });
}

/// As [`start_when`], but following `want` both ways: the port runs while it says so and
/// is stopped when it no longer does (a device taken off its site's network stops
/// listening on the one it is on), started again when it does again; a start that
/// failed is tried again, less often each time, and `say` hears each new reason once.
/// Looked at every few seconds, until `stop`.
pub fn start_while(
    dir: &Path,
    name: &'static str,
    port: u16,
    stop: Arc<AtomicBool>,
    handler: Handler,
    want: impl Fn() -> bool + Send + 'static,
    say: impl Fn(&str) + Send + 'static,
) {
    use std::sync::atomic::Ordering;
    let dir = dir.to_owned();
    let _ = std::thread::Builder::new()
        .name("idn-lan-follow".into())
        .spawn(move || {
            // The running port's own stop.
            let mut running: Option<Arc<AtomicBool>> = None;
            // Failed starts: when the next try is due, and why the last one failed.
            let mut retry = Backoff::new(START_RETRY_FIRST, START_RETRY_MOST);
            let mut next = Instant::now();
            let mut failed: Option<String> = None;
            while !stop.load(Ordering::Relaxed) {
                match (want(), &running) {
                    (true, None) if Instant::now() >= next => {
                        let mine = Arc::new(AtomicBool::new(false));
                        match start_for_large(
                            &dir,
                            name,
                            port,
                            mine.clone(),
                            handler.clone(),
                            process_membership(),
                            None,
                        ) {
                            Ok(fp) => {
                                say(&format!(
                                    "on the network at https://<this machine>:{port}/ (in a site: the site's certificate; else this one, {fp})"
                                ));
                                running = Some(mine);
                                retry.reset();
                                failed = None;
                            }
                            Err(e) => {
                                next = Instant::now() + retry.next();
                                let why = e.to_string();
                                if failed.as_ref() != Some(&why) {
                                    say(&format!(
                                        "not on the network: {why} (trying again until it works)"
                                    ));
                                    failed = Some(why);
                                }
                            }
                        }
                    }
                    (false, Some(r)) => {
                        r.store(true, Ordering::Relaxed);
                        running = None;
                        say("off the network (no longer wanted there)");
                    }
                    // Not wanted: wanted again, it is tried at once.
                    (false, None) => {
                        retry.reset();
                        next = Instant::now();
                        failed = None;
                    }
                    _ => {}
                }
                // In short sleeps: the port is let go soon after `stop`, not at the next
                // look.
                let looked = Instant::now();
                while !stop.load(Ordering::Relaxed) && looked.elapsed() < START_LOOK {
                    std::thread::sleep(STOP_LOOK);
                }
            }
            if let Some(r) = running {
                r.store(true, Ordering::Relaxed);
            }
        });
}

/// Serves `handler` on `port` over HTTPS until `stop`, with the site's certificate while
/// this program's IDN Node has the machine in a site ([`process_membership`]), else the
/// self-signed one kept in `dir` for `name` (made the first time): its fingerprint, to
/// print.
pub fn start(
    dir: &Path,
    name: &str,
    port: u16,
    stop: Arc<AtomicBool>,
    handler: Handler,
) -> io::Result<String> {
    start_for(dir, name, port, stop, handler, process_membership())
}

/// [`start`] with the site's certificate from `site` ([`server_config`]).
pub fn start_for(
    dir: &Path,
    name: &str,
    port: u16,
    stop: Arc<AtomicBool>,
    handler: Handler,
    site: Membership,
) -> io::Result<String> {
    start_for_large(dir, name, port, stop, handler, site, None)
}

/// [`start_for`], with `large`'s bodies from requests carrying a valid token ([`Large`]).
pub fn start_for_large(
    dir: &Path,
    name: &str,
    port: u16,
    stop: Arc<AtomicBool>,
    handler: Handler,
    site: Membership,
    large: Option<Large>,
) -> io::Result<String> {
    std::fs::create_dir_all(dir)?;
    let (tls, fp) = server_config(dir, name, site)?;
    let l = TcpListener::bind(("0.0.0.0", port))?;
    let server = match large {
        Some(large) => super::Server {
            tls: Some(tls),
            large: large.paths,
            gate: Some(large.gate()),
        },
        None => super::Server {
            tls: Some(tls),
            ..Default::default()
        },
    };
    server.start(l, handler, stop)?;
    Ok(fp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SiteKeys;
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};

    /// Stopped, the followed port is free again at once, not at the next look.
    #[test]
    fn a_followed_port_is_let_go_when_stopped() {
        let dir = idn_common::testing::TempDir::new("lan-follow-stop");
        let port = idn_common::testing::test_port();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        start_while(
            &dir,
            "data",
            port,
            stop.clone(),
            Arc::new(|_: Request| Response::json("{}")),
            || true,
            move |s| {
                let _ = tx.send(s.to_owned());
            },
        );
        let said = rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        assert!(said.starts_with("on the network"), "{said}");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(
            idn_common::testing::wait_until(std::time::Duration::from_millis(1500), || {
                TcpListener::bind(("0.0.0.0", port)).is_ok()
            }),
            "the port is still held"
        );
    }

    /// The larger bodies only from a request carrying a valid token.
    #[test]
    fn large_bodies_need_a_valid_token() {
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let (public, s2) = (key.public, site.clone());
        let large = Large {
            paths: &[("/api/v1/upload", 5 << 20)],
            tokens: TokenCheck::builder("data")
                .keys(move || {
                    Some(SiteKeys {
                        ca_public: public,
                        site: s2.clone(),
                        machine: "m1".into(),
                        options: Default::default(),
                    })
                })
                .build(),
        };
        let make_as = |engine: &str, scope: Scope| {
            let c = Claims::new(
                &site,
                "bob",
                "bob",
                engine,
                "*",
                scope,
                idn_common::epoch::secs(),
                600,
            )
            .unwrap();
            token::sign(&c, &key).unwrap()
        };
        let make = |engine: &str| make_as(engine, Scope::Control);
        let head = |auth: Option<String>| Request {
            method: "POST".into(),
            path: "/api/v1/upload".into(),
            query: String::new(),
            headers: auth
                .map(|t| ("authorization".to_owned(), format!("Bearer {t}")))
                .into_iter()
                .collect(),
            body: Vec::new(),
            peer: "10.0.0.8".parse().unwrap(),
            tls: true,
        };
        let gate = large.gate();
        assert!(gate(&head(Some(make("data")))));
        assert!(!gate(&head(None)));
        assert!(!gate(&head(Some(make("desk")))));
        assert!(!gate(&head(Some("nonsense".into()))));
        // A read-only token: refused before the body is read (uploads change things).
        assert!(!gate(&head(Some(make_as("data", Scope::Read)))));
    }

    /// A start that fails (the port still held by another) is tried again, and the port
    /// comes up once it is free. (Real time: the first retry comes after a few seconds.)
    #[test]
    fn a_failed_start_is_tried_again() {
        let d = idn_common::testing::TempDir::new("lan-start-again");
        let held = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Handler = Arc::new(|_r: Request| Response::json_err("404 Not Found", "no"));
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let say = move |s: &str| {
            let _ = tx.send(s.to_owned());
        };
        start_when(&d, "test", port, stop.clone(), handler, || true, say);
        let wait = std::time::Duration::from_secs(20);
        let first = rx.recv_timeout(wait).unwrap();
        assert!(first.starts_with("not on the network"), "{first}");
        drop(held);
        let mut said = Vec::new();
        let up = loop {
            match rx.recv_timeout(wait) {
                Ok(s) if s.starts_with("on the network") => break true,
                Ok(s) => said.push(s),
                Err(_) => break false,
            }
        };
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(up, "never on the network: {said:?}");
    }

    /// A port followed both ways whose start keeps failing says so once, not at every
    /// try, and comes up once the port is free. (Real time: tries 3 and 6 s apart.)
    #[test]
    fn a_followed_port_says_a_failure_once() {
        let d = idn_common::testing::TempDir::new("lan-follow-again");
        let held = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Handler = Arc::new(|_r: Request| Response::json_err("404 Not Found", "no"));
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let say = move |s: &str| {
            let _ = tx.send(s.to_owned());
        };
        start_while(&d, "test", port, stop.clone(), handler, || true, say);
        let first = rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        // Past the second try, which fails the same way.
        std::thread::sleep(START_LOOK + std::time::Duration::from_secs(2));
        let again = rx.try_recv();
        drop(held);
        let up = rx.recv_timeout(std::time::Duration::from_secs(40));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(first.starts_with("not on the network"), "{first}");
        assert!(again.is_err(), "said again: {again:?}");
        let up = up.unwrap();
        assert!(up.starts_with("on the network"), "{up}");
    }
}
